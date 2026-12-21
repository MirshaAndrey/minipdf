use std::collections::HashSet;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateFontW, DeleteDC, DeleteObject, DrawTextW, SelectObject,
    SetBkMode, SetStretchBltMode, SetTextColor, StretchBlt, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, COLORONCOLOR, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, HDC,
    HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, SRCCOPY, TRANSPARENT,
};

use crate::cache::{
    DibBitmap, PageBitmapCache, PageCacheKey, MAX_CACHE_BYTES, MAX_FULL_PAGE_PIXELS,
};
use crate::pdf_engine::{PdfDocument, RenderedPage};
use crate::viewer::{PageLayout, Viewer};

pub struct Renderer {
    back_dc: HDC,
    src_dc: HDC,
    back_bmp: Option<DibBitmap>,
    back_old_obj: HGDIOBJ,

    font_dpi: u32,
    title_font: HFONT,
    body_font: HFONT,
    small_font: HFONT,
    hud_font: HFONT,
    help_font: HFONT,

    pub cache: PageBitmapCache,
    in_flight: HashSet<PageCacheKey>,
}

impl Renderer {
    pub fn new(dpi: u32) -> Self {
        let back_dc = unsafe { CreateCompatibleDC(None) };
        let src_dc = unsafe { CreateCompatibleDC(None) };
        unsafe {
            SetStretchBltMode(back_dc, COLORONCOLOR);
        }

        let mut r = Self {
            back_dc,
            src_dc,
            back_bmp: None,
            back_old_obj: HGDIOBJ::default(),
            font_dpi: 0,
            title_font: HFONT::default(),
            body_font: HFONT::default(),
            small_font: HFONT::default(),
            hud_font: HFONT::default(),
            help_font: HFONT::default(),
            cache: PageBitmapCache::new(MAX_CACHE_BYTES),
            in_flight: HashSet::new(),
        };
        r.ensure_fonts(dpi.max(96));
        r
    }

    pub fn invalidate_cache(&mut self) {
        self.cache.clear();
        self.in_flight.clear();
    }

    pub fn clear_in_flight(&mut self) {
        self.in_flight.clear();
    }

    /// Accepts completed background renders from the worker thread.
    /// Returns true if at least one bitmap was added for the active document.
    pub fn accept_completed(&mut self, active_doc_id: Option<u64>, items: Vec<RenderedPage>) -> bool {
        let mut any_new = false;
        for item in items {
            self.in_flight.remove(&item.key);
            if Some(item.doc_id) == active_doc_id {
                if let Some(bmp) = item.bitmap {
                    self.cache.insert(item.key, bmp);
                    any_new = true;
                }
            }
        }
        any_new
    }

    /// Releases backbuffer and distant off-screen pages during idle while keeping ±1 adjacent
    /// pages warm so scrolling to the next page is always instant.
    pub fn trim_idle(&mut self, vis_start: usize, vis_end: usize) {
        self.release_backbuffer();
        self.cache
            .retain_page_range(vis_start.saturating_sub(1), vis_end.saturating_add(1));
    }

    /// Releases backbuffer and page cache when minimized to cut RAM to absolute minimum.
    pub fn on_minimize(&mut self) {
        self.release_backbuffer();
        self.cache.clear();
        self.in_flight.clear();
    }

    pub fn release_all(&mut self) {
        self.release_backbuffer();
        self.cache.clear();
        self.in_flight.clear();
        self.destroy_fonts();
    }

    fn release_backbuffer(&mut self) {
        if self.back_bmp.is_some() {
            unsafe {
                if !self.back_old_obj.is_invalid() {
                    SelectObject(self.back_dc, self.back_old_obj);
                    self.back_old_obj = HGDIOBJ::default();
                }
            }
            self.back_bmp = None;
        }
    }

    fn ensure_backbuffer(&mut self, phys_w: i32, phys_h: i32) -> bool {
        if phys_w <= 0 || phys_h <= 0 {
            return false;
        }
        if let Some(ref b) = self.back_bmp {
            if b.width == phys_w && b.height == phys_h {
                return true;
            }
        }
        self.release_backbuffer();
        let Some(bmp) = DibBitmap::new_bgrx32(phys_w, phys_h) else {
            return false;
        };
        unsafe {
            self.back_old_obj = SelectObject(self.back_dc, bmp.hbitmap);
            SetStretchBltMode(self.back_dc, COLORONCOLOR);
        }
        self.back_bmp = Some(bmp);
        true
    }

    fn destroy_fonts(&mut self) {
        unsafe {
            for f in [
                &mut self.title_font,
                &mut self.body_font,
                &mut self.small_font,
                &mut self.hud_font,
                &mut self.help_font,
            ] {
                if !f.is_invalid() {
                    let _ = DeleteObject(*f);
                    *f = HFONT::default();
                }
            }
        }
        self.font_dpi = 0;
    }

    fn ensure_fonts(&mut self, dpi: u32) {
        if self.font_dpi == dpi && !self.title_font.is_invalid() {
            return;
        }
        self.destroy_fonts();
        let scale = dpi as f32 / 96.0;
        self.title_font = create_ui_font((28.0 * scale).round() as i32, FW_SEMIBOLD.0 as i32);
        self.body_font = create_ui_font((16.0 * scale).round() as i32, FW_NORMAL.0 as i32);
        self.small_font = create_ui_font((13.5 * scale).round() as i32, FW_NORMAL.0 as i32);
        self.hud_font = create_ui_font((14.0 * scale).round() as i32, FW_SEMIBOLD.0 as i32);
        self.help_font = create_ui_font((15.0 * scale).round() as i32, FW_NORMAL.0 as i32);
        self.font_dpi = dpi;
    }

    pub fn paint(&mut self, window_dc: HDC, phys_w: u32, phys_h: u32, viewer: &Viewer) {
        let w = phys_w as i32;
        let h = phys_h as i32;
        if !self.ensure_backbuffer(w, h) {
            return;
        }
        let dpi = (viewer.dpi_scale * 96.0).round() as u32;
        self.ensure_fonts(dpi.max(96));

        // 1. Clear dark Windows 11 neutral canvas (#1A1B1E)
        if let Some(ref mut bb) = self.back_bmp {
            clear_bg(bb, 0x1A, 0x1B, 0x1E);
        }

        if let Some(doc) = &viewer.doc {
            let (start, end) = viewer.visible_page_range();
            for page_idx in start..end {
                let layout = viewer.pages[page_idx];
                self.draw_page(viewer, doc, layout);
            }

            // Background prefetch of ±1 adjacent page so scrolling across page breaks never stalls.
            if end < viewer.pages.len() {
                self.prefetch_page(viewer, doc, viewer.pages[end]);
            }
            if start > 0 {
                self.prefetch_page(viewer, doc, viewer.pages[start - 1]);
            }

            // Minimalist overlay scrollbar
            if let Some(sb) = viewer.scrollbar_geometry() {
                let alpha = if viewer.scrollbar_dragging {
                    0.58
                } else if viewer.scrollbar_hovered {
                    0.44
                } else {
                    0.22
                };
                let s = viewer.dpi_scale;
                let x = (sb.track_x * s).round() as i32;
                let y = (sb.thumb_y * s).round() as i32;
                let rw = (sb.track_w * s).round().max(3.0) as i32;
                let rh = (sb.thumb_h * s).round().max(12.0) as i32;
                let rad = rw / 2;
                if let Some(ref mut bb) = self.back_bmp {
                    fill_rounded_rect_alpha(bb, x, y, rw, rh, rad, (235, 240, 250), alpha);
                }
            }

            // Auto-fading bottom-right HUD pill
            let hud_alpha = viewer.hud_opacity();
            if hud_alpha > 0.01 {
                let page_num = viewer.current_page_index() + 1;
                let total = doc.page_count();
                let pct = (viewer.zoom * 100.0).round() as i32;
                let text = if viewer.rotation != 0 {
                    format!("{page_num} / {total}  ·  {pct}%  ·  {}°", viewer.rotation * 90)
                } else {
                    format!("{page_num} / {total}  ·  {pct}%")
                };
                self.draw_hud_pill(w, h, viewer.dpi_scale, &text, hud_alpha);
            }
        } else {
            self.draw_welcome(w, h, viewer.dpi_scale);
        }

        if let Some(err) = &viewer.error_message {
            self.draw_error_banner(w, viewer.dpi_scale, err);
        }

        if viewer.show_help {
            self.draw_help_overlay(w, h, viewer.dpi_scale);
        }

        // Single flicker-free blit from offscreen DIBSection to window DC.
        unsafe {
            let _ = BitBlt(window_dc, 0, 0, w, h, self.back_dc, 0, 0, SRCCOPY);
        }
    }

    fn prefetch_page(&mut self, viewer: &Viewer, doc: &PdfDocument, layout: PageLayout) {
        let s = viewer.dpi_scale;
        let full_w = (layout.width * s).round().max(1.0) as i32;
        let full_h = (layout.height * s).round().max(1.0) as i32;
        if (full_w as i64) * (full_h as i64) > MAX_FULL_PAGE_PIXELS {
            return;
        }
        let key = PageCacheKey {
            page: layout.index,
            full_w,
            full_h,
            clip_x: 0,
            clip_y: 0,
            clip_w: full_w,
            clip_h: full_h,
            rotation: viewer.rotation & 3,
        };
        if !self.cache.contains(&key) && self.in_flight.insert(key) {
            doc.request_render(key, false);
        }
    }

    fn draw_page(&mut self, viewer: &Viewer, doc: &PdfDocument, layout: PageLayout) {
        let s = viewer.dpi_scale;
        let sx = ((layout.x - viewer.scroll_x) * s).round() as i32;
        let sy = ((layout.y - viewer.scroll_y) * s).round() as i32;
        let full_w = (layout.width * s).round().max(1.0) as i32;
        let full_h = (layout.height * s).round().max(1.0) as i32;

        // Fast drop shadow: ONLY draw the 2 thin exposed edge strips (200x faster than blending full page!)
        if let Some(ref mut bb) = self.back_bmp {
            let off_x = (3.0 * s).round().max(2.0) as i32;
            let off_y = (5.0 * s).round().max(3.0) as i32;
            // Right edge shadow strip
            fill_rect_solid(bb, sx + full_w, sy + off_y, off_x, full_h, (14, 15, 17));
            // Bottom edge shadow strip
            fill_rect_solid(bb, sx + off_x, sy + full_h, (full_w - off_x).max(0), off_y, (14, 15, 17));
        }

        // Decide full page vs bounded viewport slice at deep zoom
        let (clip_x, clip_y, clip_w, clip_h) =
            if (full_w as i64) * (full_h as i64) <= MAX_FULL_PAGE_PIXELS {
                (0, 0, full_w, full_h)
            } else {
                let vw = (viewer.viewport_w * s).ceil() as i32;
                let vh = (viewer.viewport_h * s).ceil() as i32;
                let vis_l = -sx;
                let vis_t = -sy;
                let vis_r = vw - sx;
                let vis_b = vh - sy;

                let tile = 384;
                let cx = ((vis_l - tile) / tile * tile).clamp(0, full_w);
                let cy = ((vis_t - tile) / tile * tile).clamp(0, full_h);
                let cr = (((vis_r + tile * 2 - 1) / tile) * tile).clamp(cx, full_w);
                let cb = (((vis_b + tile * 2 - 1) / tile) * tile).clamp(cy, full_h);
                (cx, cy, (cr - cx).max(1), (cb - cy).max(1))
            };

        let key = PageCacheKey {
            page: layout.index,
            full_w,
            full_h,
            clip_x,
            clip_y,
            clip_w,
            clip_h,
            rotation: viewer.rotation & 3,
        };

        let is_full_cover = clip_x == 0 && clip_y == 0 && clip_w == full_w && clip_h == full_h;

        if let Some(bmp) = self.cache.get_hbitmap(&key) {
            if !is_full_cover {
                if let Some(ref mut bb) = self.back_bmp {
                    fill_rect_solid(bb, sx, sy, full_w, full_h, (255, 255, 255));
                }
            }
            unsafe {
                let old = SelectObject(self.src_dc, bmp);
                let _ = BitBlt(
                    self.back_dc,
                    sx + clip_x,
                    sy + clip_y,
                    clip_w,
                    clip_h,
                    self.src_dc,
                    0,
                    0,
                    SRCCOPY,
                );
                SelectObject(self.src_dc, old);
            }
        } else {
            // Non-blocking async render: show fallback scaled page if available (e.g. while zooming),
            // otherwise crisp white paper while worker finishes in background.
            if let Some((fb_bmp, fb_w, fb_h)) = self
                .cache
                .get_fallback_full_page(layout.index, viewer.rotation & 3)
            {
                unsafe {
                    let old = SelectObject(self.src_dc, fb_bmp);
                    let _ = StretchBlt(
                        self.back_dc,
                        sx,
                        sy,
                        full_w,
                        full_h,
                        self.src_dc,
                        0,
                        0,
                        fb_w,
                        fb_h,
                        SRCCOPY,
                    );
                    SelectObject(self.src_dc, old);
                }
            } else if let Some(ref mut bb) = self.back_bmp {
                fill_rect_solid(bb, sx, sy, full_w, full_h, (255, 255, 255));
            }

            if self.in_flight.insert(key) {
                doc.request_render(key, true);
            }
        }

        // Subtle 1px border around page (fast solid dark border on 4 edge lines)
        if let Some(ref mut bb) = self.back_bmp {
            stroke_rect_solid(bb, sx, sy, full_w, full_h, (18, 19, 22));
        }
    }

    fn draw_hud_pill(&mut self, vw: i32, vh: i32, s: f32, text: &str, alpha: f32) {
        let pill_w =
            ((text.chars().count() as f32 * 7.8 + 30.0).clamp(112.0, 240.0) * s).round() as i32;
        let pill_h = (30.0 * s).round() as i32;
        let x = vw - pill_w - (22.0 * s).round() as i32;
        let y = vh - pill_h - (18.0 * s).round() as i32;
        let rad = pill_h / 2;

        if let Some(ref mut bb) = self.back_bmp {
            fill_rounded_rect_alpha(bb, x, y, pill_w, pill_h, rad, (20, 22, 26), 0.86 * alpha);
            stroke_rounded_rect_alpha(bb, x, y, pill_w, pill_h, rad, (255, 255, 255), 0.14 * alpha);
        }

        let c = (20.0 + (244.0 - 20.0) * alpha).round() as u8;
        draw_gdi_text(
            self.back_dc,
            self.hud_font,
            text,
            RECT {
                left: x,
                top: y,
                right: x + pill_w,
                bottom: y + pill_h,
            },
            rgb(c, c, c.saturating_add(4)),
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }

    fn draw_welcome(&mut self, vw: i32, vh: i32, s: f32) {
        let card_w = (460.0 * s)
            .min((vw as f32) - 40.0 * s)
            .max(260.0 * s)
            .round() as i32;
        let card_h = (200.0 * s).round() as i32;
        let x = (vw - card_w) / 2;
        let y = (vh - card_h) / 2;
        let rad = (14.0 * s).round() as i32;

        if let Some(ref mut bb) = self.back_bmp {
            fill_rounded_rect_alpha(bb, x, y, card_w, card_h, rad, (37, 39, 44), 0.96);
            stroke_rounded_rect_alpha(bb, x, y, card_w, card_h, rad, (255, 255, 255), 0.10);
        }

        let pad = (20.0 * s).round() as i32;
        draw_gdi_text(
            self.back_dc,
            self.title_font,
            "MiniPDF",
            RECT {
                left: x + pad,
                top: y + (26.0 * s).round() as i32,
                right: x + card_w - pad,
                bottom: y + (68.0 * s).round() as i32,
            },
            rgb(242, 245, 252),
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        draw_gdi_text(
            self.back_dc,
            self.body_font,
            "Перетащите PDF-файл сюда или нажмите Ctrl + O",
            RECT {
                left: x + pad,
                top: y + (78.0 * s).round() as i32,
                right: x + card_w - pad,
                bottom: y + (114.0 * s).round() as i32,
            },
            rgb(194, 201, 217),
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        draw_gdi_text(
            self.back_dc,
            self.small_font,
            "Ctrl + Колесо — масштаб  ·  1 / 2 / 0 — режим  ·  F11 — весь экран  ·  H — справка",
            RECT {
                left: x + pad,
                top: y + (132.0 * s).round() as i32,
                right: x + card_w - pad,
                bottom: y + card_h - (18.0 * s).round() as i32,
            },
            rgb(140, 148, 166),
            DT_CENTER | DT_WORDBREAK | DT_NOPREFIX,
        );
    }

    fn draw_error_banner(&mut self, vw: i32, s: f32, msg: &str) {
        let bw = (520.0 * s)
            .min((vw as f32) - 32.0 * s)
            .max(240.0 * s)
            .round() as i32;
        let bh = (52.0 * s).round() as i32;
        let x = (vw - bw) / 2;
        let y = (18.0 * s).round() as i32;
        let rad = (10.0 * s).round() as i32;

        if let Some(ref mut bb) = self.back_bmp {
            fill_rounded_rect_alpha(bb, x, y, bw, bh, rad, (115, 31, 36), 0.94);
            stroke_rounded_rect_alpha(bb, x, y, bw, bh, rad, (255, 115, 115), 0.45);
        }

        draw_gdi_text(
            self.back_dc,
            self.small_font,
            msg,
            RECT {
                left: x + (12.0 * s).round() as i32,
                top: y + (6.0 * s).round() as i32,
                right: x + bw - (12.0 * s).round() as i32,
                bottom: y + bh - (6.0 * s).round() as i32,
            },
            rgb(255, 240, 240),
            DT_CENTER | DT_VCENTER | DT_WORDBREAK | DT_NOPREFIX,
        );
    }

    fn draw_help_overlay(&mut self, vw: i32, vh: i32, s: f32) {
        let card_w = (430.0 * s).min((vw as f32) - 32.0 * s).round() as i32;
        let card_h = (340.0 * s).min((vh as f32) - 32.0 * s).round() as i32;
        let x = (vw - card_w) / 2;
        let y = (vh - card_h) / 2;
        let rad = (14.0 * s).round() as i32;

        if let Some(ref mut bb) = self.back_bmp {
            fill_rect_alpha(bb, 0, 0, vw, vh, (0, 0, 0), 0.45);
            fill_rounded_rect_alpha(bb, x, y, card_w, card_h, rad, (33, 35, 40), 0.97);
            stroke_rounded_rect_alpha(bb, x, y, card_w, card_h, rad, (255, 255, 255), 0.14);
        }

        let help_text = concat!(
            "Горячие клавиши MiniPDF\n\n",
            "Ctrl + O  —  Открыть PDF\n",
            "Колесо / ↑ ↓ / J K  —  Плавная прокрутка\n",
            "Space / PgDn / PgUp  —  Листать экранами\n",
            "← / →  —  Предыдущая / следующая стр.\n",
            "Home / End  —  Первая / последняя стр.\n",
            "Ctrl + Колесо / + -  —  Масштаб к курсору\n",
            "1 / 2 / 0  —  По ширине / По странице / 100%\n",
            "R / Shift + R  —  Повернуть на 90°\n",
            "ЛКМ + перетаскивание  —  Панорамирование\n",
            "F11  —  Полноэкранный режим\n",
            "H / F1 / Esc  —  Скрыть справку"
        );

        draw_gdi_text(
            self.back_dc,
            self.help_font,
            help_text,
            RECT {
                left: x + (26.0 * s).round() as i32,
                top: y + (22.0 * s).round() as i32,
                right: x + card_w - (22.0 * s).round() as i32,
                bottom: y + card_h - (18.0 * s).round() as i32,
            },
            rgb(235, 240, 250),
            DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
        );
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.release_all();
        unsafe {
            if !self.back_dc.is_invalid() {
                let _ = DeleteDC(self.back_dc);
            }
            if !self.src_dc.is_invalid() {
                let _ = DeleteDC(self.src_dc);
            }
        }
    }
}

fn create_ui_font(height_px: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height_px.max(10),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Segoe UI"),
        )
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn draw_gdi_text(
    dc: HDC,
    font: HFONT,
    text: &str,
    mut rect: RECT,
    color: COLORREF,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old_font = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        DrawTextW(dc, &mut wide, &mut rect, flags);
        SelectObject(dc, old_font);
    }
}

// ---------- Fast zero-dependency 32-bit BGRx software compositing helpers ----------

fn clear_bg(bb: &mut DibBitmap, r: u8, g: u8, b: u8) {
    let px = u32::from_le_bytes([b, g, r, 0xFF]);
    let count = (bb.width as usize) * (bb.height as usize);
    let slice = unsafe { std::slice::from_raw_parts_mut(bb.bits as *mut u32, count) };
    slice.fill(px);
}

fn fill_rect_solid(bb: &mut DibBitmap, x: i32, y: i32, w: i32, h: i32, color: (u8, u8, u8)) {
    let x0 = x.clamp(0, bb.width);
    let y0 = y.clamp(0, bb.height);
    let x1 = (x + w).clamp(0, bb.width);
    let y1 = (y + h).clamp(0, bb.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let px = u32::from_le_bytes([color.2, color.1, color.0, 0xFF]);
    let bw = bb.width as usize;
    let slice = unsafe {
        std::slice::from_raw_parts_mut(bb.bits as *mut u32, bw * (bb.height as usize))
    };
    for row in y0..y1 {
        let start = (row as usize) * bw + (x0 as usize);
        let end = (row as usize) * bw + (x1 as usize);
        slice[start..end].fill(px);
    }
}

fn stroke_rect_solid(bb: &mut DibBitmap, x: i32, y: i32, w: i32, h: i32, color: (u8, u8, u8)) {
    if w <= 1 || h <= 1 {
        return;
    }
    fill_rect_solid(bb, x, y, w, 1, color);
    fill_rect_solid(bb, x, y + h - 1, w, 1, color);
    fill_rect_solid(bb, x, y + 1, 1, h - 2, color);
    fill_rect_solid(bb, x + w - 1, y + 1, 1, h - 2, color);
}

#[inline]
fn blend_px(dst: &mut u32, r: u32, g: u32, b: u32, a: u32) {
    let inv = 256 - a;
    let d = *dst;
    let db = d & 0xFF;
    let dg = (d >> 8) & 0xFF;
    let dr = (d >> 16) & 0xFF;
    let ob = (b * a + db * inv) >> 8;
    let og = (g * a + dg * inv) >> 8;
    let or = (r * a + dr * inv) >> 8;
    *dst = ob | (og << 8) | (or << 16) | 0xFF000000;
}

fn fill_rect_alpha(
    bb: &mut DibBitmap,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: (u8, u8, u8),
    alpha: f32,
) {
    let a = (alpha.clamp(0.0, 1.0) * 256.0).round() as u32;
    if a == 0 {
        return;
    }
    let x0 = x.clamp(0, bb.width);
    let y0 = y.clamp(0, bb.height);
    let x1 = (x + w).clamp(0, bb.width);
    let y1 = (y + h).clamp(0, bb.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let (r, g, b) = (color.0 as u32, color.1 as u32, color.2 as u32);
    let bw = bb.width as usize;
    let slice = unsafe {
        std::slice::from_raw_parts_mut(bb.bits as *mut u32, bw * (bb.height as usize))
    };
    for row in y0..y1 {
        let base = (row as usize) * bw;
        for col in x0..x1 {
            blend_px(&mut slice[base + col as usize], r, g, b, a);
        }
    }
}

#[inline]
fn corner_dist(px: i32, py: i32, x: i32, y: i32, w: i32, h: i32, r: i32) -> f32 {
    let lx = if px < x + r {
        (x + r - px) as f32
    } else if px >= x + w - r {
        (px - (x + w - r - 1)) as f32
    } else {
        0.0
    };
    let ly = if py < y + r {
        (y + r - py) as f32
    } else if py >= y + h - r {
        (py - (y + h - r - 1)) as f32
    } else {
        0.0
    };
    (lx * lx + ly * ly).sqrt()
}

fn fill_rounded_rect_alpha(
    bb: &mut DibBitmap,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    color: (u8, u8, u8),
    alpha: f32,
) {
    let r = radius.clamp(0, (w / 2).min(h / 2));
    if r == 0 {
        fill_rect_alpha(bb, x, y, w, h, color, alpha);
        return;
    }
    let x0 = x.clamp(0, bb.width);
    let y0 = y.clamp(0, bb.height);
    let x1 = (x + w).clamp(0, bb.width);
    let y1 = (y + h).clamp(0, bb.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let (cr, cg, cb) = (color.0 as u32, color.1 as u32, color.2 as u32);
    let base_a = alpha.clamp(0.0, 1.0);
    let base_a_int = (base_a * 256.0).round() as u32;
    let rf = r as f32;
    let bw = bb.width as usize;
    let slice = unsafe {
        std::slice::from_raw_parts_mut(bb.bits as *mut u32, bw * (bb.height as usize))
    };

    for row in y0..y1 {
        let base = (row as usize) * bw;
        let in_mid_y = row >= y + r && row < y + h - r;
        if in_mid_y {
            for col in x0..x1 {
                blend_px(&mut slice[base + col as usize], cr, cg, cb, base_a_int);
            }
        } else {
            for col in x0..x1 {
                if col >= x + r && col < x + w - r {
                    blend_px(&mut slice[base + col as usize], cr, cg, cb, base_a_int);
                } else {
                    let d = corner_dist(col, row, x, y, w, h, r);
                    let cov = (rf + 0.5 - d).clamp(0.0, 1.0);
                    let a = (base_a * cov * 256.0).round() as u32;
                    if a > 0 {
                        blend_px(&mut slice[base + col as usize], cr, cg, cb, a);
                    }
                }
            }
        }
    }
}

fn stroke_rounded_rect_alpha(
    bb: &mut DibBitmap,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    color: (u8, u8, u8),
    alpha: f32,
) {
    let r = radius.clamp(0, (w / 2).min(h / 2));
    let x0 = x.clamp(0, bb.width);
    let y0 = y.clamp(0, bb.height);
    let x1 = (x + w).clamp(0, bb.width);
    let y1 = (y + h).clamp(0, bb.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let (cr, cg, cb) = (color.0 as u32, color.1 as u32, color.2 as u32);
    let base_a = alpha.clamp(0.0, 1.0);
    let rf = r as f32;
    let bw = bb.width as usize;
    let slice = unsafe {
        std::slice::from_raw_parts_mut(bb.bits as *mut u32, bw * (bb.height as usize))
    };

    for row in y0..y1 {
        let base = (row as usize) * bw;
        let is_edge_y = row == y || row == y + h - 1;
        let in_corner_y = row < y + r || row >= y + h - r;
        if !in_corner_y {
            if x >= x0 && x < x1 {
                let a = (base_a * 256.0).round() as u32;
                blend_px(&mut slice[base + x as usize], cr, cg, cb, a);
            }
            let rx = x + w - 1;
            if rx >= x0 && rx < x1 {
                let a = (base_a * 256.0).round() as u32;
                blend_px(&mut slice[base + rx as usize], cr, cg, cb, a);
            }
            continue;
        }
        for col in x0..x1 {
            let is_corner = col < x + r || col >= x + w - r;
            let cov = if is_corner {
                let d = corner_dist(col, row, x, y, w, h, r);
                (1.0 - (d - (rf - 0.5)).abs()).clamp(0.0, 1.0)
            } else if is_edge_y {
                1.0
            } else {
                0.0
            };
            let a = (base_a * cov * 256.0).round() as u32;
            if a > 0 {
                blend_px(&mut slice[base + col as usize], cr, cg, cb, a);
            }
        }
    }
}
