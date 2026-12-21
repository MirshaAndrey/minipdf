use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use windows::Win32::Graphics::Gdi::{
    CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};

/// Bounded LRU cache for rendered 24-bit BGR PDF page DIBSections (12 MB max).
pub const MAX_CACHE_BYTES: usize = 12 * 1024 * 1024;

/// If a full rendered page exceeds this pixel count (~7.5 MB in 24-bit BGR), use viewport clipping.
pub const MAX_FULL_PAGE_PIXELS: i64 = 2_500_000;

/// Owned top-down Win32 DIBSection (24-bit BGR for PDF pages, 32-bit BGRx for backbuffer).
/// Dropping it immediately releases OS virtual memory via `DeleteObject`.
pub struct DibBitmap {
    pub hbitmap: HBITMAP,
    pub bits: *mut u8,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
}

// Win32 HBITMAPs created via CreateDIBSection (not selected into any DC) are safe to transfer
// across threads to the UI thread that owns rendering.
unsafe impl Send for DibBitmap {}

impl DibBitmap {
    pub fn new_bgrx32(width: i32, height: i32) -> Option<Self> {
        Self::create(width, height, 32)
    }

    pub fn new_bgr24(width: i32, height: i32) -> Option<Self> {
        Self::create(width, height, 24)
    }

    fn create(width: i32, height: i32, bpp: u16) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let bytes_per_px = (bpp / 8) as i32;
        let raw_stride = width.checked_mul(bytes_per_px)?;
        let stride = (raw_stride + 3) & !3;

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
                biPlanes: 1,
                biBitCount: bpp,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = ptr::null_mut();
        let hbitmap =
            unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()? };
        if hbitmap.is_invalid() || bits.is_null() {
            if !hbitmap.is_invalid() {
                unsafe {
                    let _ = DeleteObject(hbitmap);
                }
            }
            return None;
        }

        Some(Self {
            hbitmap,
            bits: bits as *mut u8,
            width,
            height,
            stride,
        })
    }

    pub fn byte_size(&self) -> usize {
        (self.stride.max(0) as usize).saturating_mul(self.height.max(0) as usize)
    }
}

impl Drop for DibBitmap {
    fn drop(&mut self) {
        if !self.hbitmap.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.hbitmap);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PageCacheKey {
    pub page: usize,
    pub full_w: i32,
    pub full_h: i32,
    pub clip_x: i32,
    pub clip_y: i32,
    pub clip_w: i32,
    pub clip_h: i32,
    pub rotation: i32,
}

struct CacheEntry {
    bitmap: DibBitmap,
    bytes: usize,
    last_used: u64,
}

pub struct PageBitmapCache {
    entries: HashMap<PageCacheKey, CacheEntry>,
    total_bytes: usize,
    max_bytes: usize,
    clock: u64,
}

impl PageBitmapCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            max_bytes,
            clock: 0,
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    pub fn contains(&self, key: &PageCacheKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Evicts any cached pages outside `[start_page, end_page)` to keep idle RAM minimal.
    pub fn retain_page_range(&mut self, start_page: usize, end_page: usize) {
        let mut new_total = 0usize;
        self.entries.retain(|k, v| {
            let keep = k.page >= start_page && k.page < end_page;
            if keep {
                new_total += v.bytes;
            }
            keep
        });
        self.total_bytes = new_total;
    }

    pub fn get_hbitmap(&mut self, key: &PageCacheKey) -> Option<HBITMAP> {
        self.clock += 1;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used = self.clock;
            Some(entry.bitmap.hbitmap)
        } else {
            None
        }
    }

    /// Returns any full-page cached bitmap for the same `(page, rotation)` as a smooth
    /// visual placeholder while zooming so pages never flash white.
    pub fn get_fallback_full_page(&self, page: usize, rotation: i32) -> Option<(HBITMAP, i32, i32)> {
        let mut best: Option<(&CacheEntry, i32, i32)> = None;
        for (k, entry) in &self.entries {
            if k.page == page
                && k.rotation == rotation
                && k.clip_x == 0
                && k.clip_y == 0
                && k.clip_w == k.full_w
                && k.clip_h == k.full_h
            {
                if best.map_or(true, |(b, _, _)| entry.last_used > b.last_used) {
                    best = Some((entry, k.clip_w, k.clip_h));
                }
            }
        }
        best.map(|(e, w, h)| (e.bitmap.hbitmap, w, h))
    }

    pub fn insert(&mut self, key: PageCacheKey, bitmap: DibBitmap) -> HBITMAP {
        let bytes = bitmap.byte_size();
        let handle = bitmap.hbitmap;

        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }

        while self.total_bytes + bytes > self.max_bytes && !self.entries.is_empty() {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| *k);
            if let Some(k) = oldest_key {
                if let Some(removed) = self.entries.remove(&k) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                }
            } else {
                break;
            }
        }

        self.clock += 1;
        self.total_bytes += bytes;
        self.entries.insert(
            key,
            CacheEntry {
                bitmap,
                bytes,
                last_used: self.clock,
            },
        );
        handle
    }
}
