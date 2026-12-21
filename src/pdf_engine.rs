use std::collections::VecDeque;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use windows::core::{Interface, GUID, PCWSTR};
use windows::Data::Pdf::{PdfDocument as WinPdfDocument, PdfPageRenderOptions};
use windows::Foundation::Rect;
use windows::Storage::Streams::{
    Buffer, IRandomAccessStream, InMemoryRandomAccessStream, InputStreamOptions,
};
use windows::UI::Color;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::WinRT::{
    CreateRandomAccessStreamOnFile, IBufferByteAccess, RoInitialize, RoUninitialize,
    RO_INIT_MULTITHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::cache::{DibBitmap, PageCacheKey};

/// Posted to the main window whenever an async background render completes.
pub const WM_APP_PAGE_READY: u32 = WM_APP + 1;

/// `CLSID_WICBmpEncoder` == `BitmapEncoder::BmpEncoderId()`
const BMP_ENCODER_ID: GUID = GUID::from_u128(0x69be8bb4_d66d_47c8_865a_ed1589433782);

/// Windows.Data.Pdf returns page sizes in DIPs (96 DPI); convert to PDF points (72 DPI).
const DIP_TO_PT: f32 = 72.0 / 96.0;

pub struct RenderedPage {
    pub doc_id: u64,
    pub key: PageCacheKey,
    pub bitmap: Option<DibBitmap>,
}

enum WorkerCmd {
    Open {
        doc_id: u64,
        path: PathBuf,
        reply: Sender<Result<Vec<(f32, f32)>, String>>,
    },
    Render {
        doc_id: u64,
        generation: u64,
        key: PageCacheKey,
        high_priority: bool,
    },
    Close {
        doc_id: u64,
    },
    Shutdown,
}

/// Built-in Windows 11 `Windows.Data.Pdf` engine running on a dedicated MTA worker thread.
/// Page rendering is 100% asynchronous so scrolling on the UI thread never blocks.
pub struct PdfEngine {
    tx: Sender<WorkerCmd>,
    completed: Arc<Mutex<Vec<RenderedPage>>>,
    notify_hwnd: Arc<AtomicIsize>,
    next_doc_id: AtomicU64,
    active_doc_id: Arc<AtomicU64>,
    render_generation: Arc<AtomicU64>,
}

impl PdfEngine {
    pub fn new() -> Result<Arc<Self>, String> {
        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let completed = Arc::new(Mutex::new(Vec::new()));
        let notify_hwnd = Arc::new(AtomicIsize::new(0));
        let active_doc_id = Arc::new(AtomicU64::new(0));
        let render_generation = Arc::new(AtomicU64::new(1));

        let w_completed = Arc::clone(&completed);
        let w_hwnd = Arc::clone(&notify_hwnd);
        let w_active_doc = Arc::clone(&active_doc_id);
        let w_gen = Arc::clone(&render_generation);

        thread::Builder::new()
            .name("winrt-pdf".to_string())
            .spawn(move || worker_loop(rx, init_tx, w_completed, w_hwnd, w_active_doc, w_gen))
            .map_err(|e| format!("Не удалось запустить поток WinRT PDF: {e}"))?;

        init_rx
            .recv()
            .map_err(|_| "Поток WinRT PDF завершился до инициализации.".to_string())??;

        Ok(Arc::new(Self {
            tx,
            completed,
            notify_hwnd,
            next_doc_id: AtomicU64::new(1),
            active_doc_id,
            render_generation,
        }))
    }

    pub fn set_notify_hwnd(&self, hwnd: HWND) {
        self.notify_hwnd.store(hwnd.0 as isize, Ordering::Release);
    }

    /// Bumps render generation so stale queued renders (e.g. from fast zooming) are skipped.
    pub fn bump_generation(&self) -> u64 {
        self.render_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn current_generation(&self) -> u64 {
        self.render_generation.load(Ordering::Acquire)
    }

    pub fn drain_completed(&self) -> Vec<RenderedPage> {
        let mut guard = self.completed.lock().unwrap();
        std::mem::take(&mut *guard)
    }

    pub fn open_document(self: &Arc<Self>, path: &Path) -> Result<PdfDocument, String> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let doc_id = self.next_doc_id.fetch_add(1, Ordering::AcqRel);
        self.active_doc_id.store(doc_id, Ordering::Release);
        self.bump_generation();

        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCmd::Open {
                doc_id,
                path: canonical.clone(),
                reply: reply_tx,
            })
            .map_err(|_| "Движок PDF недоступен.".to_string())?;

        let page_sizes = reply_rx
            .recv()
            .map_err(|_| "Ошибка ответа движка PDF.".to_string())??;

        Ok(PdfDocument {
            engine: Arc::clone(self),
            doc_id,
            path: canonical,
            page_sizes,
        })
    }
}

impl Drop for PdfEngine {
    fn drop(&mut self) {
        self.notify_hwnd.store(0, Ordering::Release);
        let _ = self.tx.send(WorkerCmd::Shutdown);
    }
}

pub struct PdfDocument {
    engine: Arc<PdfEngine>,
    pub doc_id: u64,
    pub path: PathBuf,
    /// Native (width, height) in PDF points (1/72 inch) for each page.
    pub page_sizes: Vec<(f32, f32)>,
}

impl PdfDocument {
    pub fn page_count(&self) -> usize {
        self.page_sizes.len()
    }

    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "document.pdf".to_string())
    }

    /// Enqueues a non-blocking background render for `key`.
    pub fn request_render(&self, key: PageCacheKey, high_priority: bool) {
        let gen = self.engine.current_generation();
        let _ = self.engine.tx.send(WorkerCmd::Render {
            doc_id: self.doc_id,
            generation: gen,
            key,
            high_priority,
        });
    }
}

impl Drop for PdfDocument {
    fn drop(&mut self) {
        let _ = self.engine.tx.send(WorkerCmd::Close {
            doc_id: self.doc_id,
        });
    }
}

fn worker_loop(
    rx: Receiver<WorkerCmd>,
    init_tx: Sender<Result<(), String>>,
    completed: Arc<Mutex<Vec<RenderedPage>>>,
    notify_hwnd: Arc<AtomicIsize>,
    active_doc_id: Arc<AtomicU64>,
    render_generation: Arc<AtomicU64>,
) {
    let ro_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    if let Err(e) = ro_ok {
        let _ = init_tx.send(Err(format!("Ошибка инициализации WinRT: {e}")));
        return;
    }
    let _ = init_tx.send(Ok(()));

    let mut current_doc: Option<(u64, WinPdfDocument)> = None;
    let mut pending: VecDeque<(u64, u64, PageCacheKey)> = VecDeque::new();

    'outer: loop {
        // If we have no pending render jobs, block waiting for the next command.
        if pending.is_empty() {
            let Ok(cmd) = rx.recv() else {
                break;
            };
            if !handle_cmd(cmd, &mut current_doc, &mut pending) {
                break 'outer;
            }
        }

        // Drain any newly arrived commands so Open/Close/Shutdown or high-priority renders win.
        while let Ok(cmd) = rx.try_recv() {
            if !handle_cmd(cmd, &mut current_doc, &mut pending) {
                break 'outer;
            }
        }

        // Pop the next pending render job
        let Some((doc_id, gen, key)) = pending.pop_front() else {
            continue;
        };

        // Skip stale jobs immediately (e.g. user scrolled past or changed zoom)
        let cur_doc = active_doc_id.load(Ordering::Acquire);
        let cur_gen = render_generation.load(Ordering::Acquire);
        if doc_id != cur_doc || gen != cur_gen {
            push_completed(&completed, &notify_hwnd, RenderedPage {
                doc_id,
                key,
                bitmap: None,
            });
            continue;
        }

        let bitmap = if let Some((open_id, ref doc)) = current_doc {
            if open_id == doc_id {
                render_winrt_page_to_dib(doc, key)
            } else {
                None
            }
        } else {
            None
        };

        push_completed(
            &completed,
            &notify_hwnd,
            RenderedPage {
                doc_id,
                key,
                bitmap,
            },
        );
    }

    drop(current_doc);
    unsafe {
        RoUninitialize();
    }
}

fn handle_cmd(
    cmd: WorkerCmd,
    current_doc: &mut Option<(u64, WinPdfDocument)>,
    pending: &mut VecDeque<(u64, u64, PageCacheKey)>,
) -> bool {
    match cmd {
        WorkerCmd::Open {
            doc_id,
            path,
            reply,
        } => {
            pending.clear();
            *current_doc = None;
            match open_winrt_pdf(&path) {
                Ok((doc, sizes)) => {
                    *current_doc = Some((doc_id, doc));
                    let _ = reply.send(Ok(sizes));
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            }
            true
        }
        WorkerCmd::Render {
            doc_id,
            generation,
            key,
            high_priority,
        } => {
            if high_priority {
                pending.push_front((doc_id, generation, key));
            } else {
                pending.push_back((doc_id, generation, key));
            }
            // Keep queue bounded so rapid scrollbar scrubbing never piles up stale work.
            while pending.len() > 16 {
                pending.pop_back();
            }
            true
        }
        WorkerCmd::Close { doc_id } => {
            if current_doc.as_ref().map(|(id, _)| *id) == Some(doc_id) {
                *current_doc = None;
                pending.retain(|(id, _, _)| *id != doc_id);
            }
            true
        }
        WorkerCmd::Shutdown => false,
    }
}

fn push_completed(
    completed: &Arc<Mutex<Vec<RenderedPage>>>,
    notify_hwnd: &Arc<AtomicIsize>,
    item: RenderedPage,
) {
    {
        let mut guard = completed.lock().unwrap();
        guard.push(item);
    }
    let raw = notify_hwnd.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(raw as *mut std::ffi::c_void),
                WM_APP_PAGE_READY,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn to_wide_null(path: &Path) -> Vec<u16> {
    let s = path.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    Path::new(clean)
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn open_winrt_pdf(path: &Path) -> Result<(WinPdfDocument, Vec<(f32, f32)>), String> {
    let wide = to_wide_null(path);
    let stream: IRandomAccessStream = unsafe {
        CreateRandomAccessStreamOnFile(PCWSTR(wide.as_ptr()), 0)
            .map_err(|e| format!("Не удалось открыть файл:\n{}\n({e})", path.display()))?
    };

    let doc = WinPdfDocument::LoadFromStreamAsync(&stream)
        .map_err(|e| format!("Ошибка загрузки PDF: {e}"))?
        .get()
        .map_err(|e| {
            let code = e.code().0 as u32;
            match code {
                0x80070056 => "Документ защищён паролем.".to_string(),
                _ => format!("Не удалось разобрать PDF-документ (0x{code:08X})."),
            }
        })?;

    let count = doc
        .PageCount()
        .map_err(|e| format!("Ошибка чтения страниц: {e}"))?;
    if count == 0 {
        return Err("В документе нет страниц.".to_string());
    }

    let mut page_sizes = Vec::with_capacity(count as usize);
    for i in 0..count {
        let mut pt = (595.0f32, 842.0f32);
        if let Ok(page) = doc.GetPage(i) {
            if let Ok(sz) = page.Size() {
                if sz.Width > 1.0 && sz.Height > 1.0 {
                    pt = (sz.Width * DIP_TO_PT, sz.Height * DIP_TO_PT);
                }
            }
            let _ = page.Close();
        }
        page_sizes.push(pt);
    }

    Ok((doc, page_sizes))
}

fn render_winrt_page_to_dib(doc: &WinPdfDocument, key: PageCacheKey) -> Option<DibBitmap> {
    let dib = DibBitmap::new_bgr24(key.clip_w, key.clip_h)?;
    let page = doc.GetPage(key.page as u32).ok()?;
    let page_sz = match page.Size() {
        Ok(sz) => sz,
        Err(_) => {
            let _ = page.Close();
            return None;
        }
    };

    let rot = key.rotation & 3;
    let (unrot_full_w, unrot_full_h) = if (rot & 1) == 1 {
        (key.full_h, key.full_w)
    } else {
        (key.full_w, key.full_h)
    };

    let (ux0, uy0, uw, uh) = match rot {
        1 => (
            key.clip_y,
            key.full_w - key.clip_x - key.clip_w,
            key.clip_h,
            key.clip_w,
        ),
        2 => (
            key.full_w - key.clip_x - key.clip_w,
            key.full_h - key.clip_y - key.clip_h,
            key.clip_w,
            key.clip_h,
        ),
        3 => (
            key.full_h - key.clip_y - key.clip_h,
            key.clip_x,
            key.clip_h,
            key.clip_w,
        ),
        _ => (key.clip_x, key.clip_y, key.clip_w, key.clip_h),
    };

    let render_w = uw.max(1) as u32;
    let render_h = uh.max(1) as u32;

    let ok = (|| -> windows::core::Result<bool> {
        let opts = PdfPageRenderOptions::new()?;
        opts.SetBitmapEncoderId(BMP_ENCODER_ID)?;
        opts.SetBackgroundColor(Color {
            A: 255,
            R: 255,
            G: 255,
            B: 255,
        })?;
        opts.SetIsIgnoringHighContrast(true)?;
        opts.SetDestinationWidth(render_w)?;
        opts.SetDestinationHeight(render_h)?;

        if ux0 != 0 || uy0 != 0 || uw != unrot_full_w || uh != unrot_full_h {
            let sx = page_sz.Width / (unrot_full_w.max(1) as f32);
            let sy = page_sz.Height / (unrot_full_h.max(1) as f32);
            opts.SetSourceRect(Rect {
                X: (ux0 as f32) * sx,
                Y: (uy0 as f32) * sy,
                Width: (uw as f32) * sx,
                Height: (uh as f32) * sy,
            })?;
        }

        let stream = InMemoryRandomAccessStream::new()?;
        page.RenderWithOptionsToStreamAsync(&stream, &opts)?.get()?;

        let total_size = stream.Size()? as usize;
        if total_size < 54 || total_size > 128 * 1024 * 1024 {
            let _ = stream.Close();
            return Ok(false);
        }

        stream.Seek(0)?;
        let buf = Buffer::Create(total_size as u32)?;
        stream
            .ReadAsync(&buf, total_size as u32, InputStreamOptions::None)?
            .get()?;
        let _ = stream.Close();

        let access: IBufferByteAccess = buf.cast()?;
        let raw_ptr = unsafe { access.Buffer()? };
        let bmp_bytes = unsafe { std::slice::from_raw_parts(raw_ptr, total_size) };

        Ok(decode_bmp_into_bgr24(
            bmp_bytes,
            key.clip_w,
            key.clip_h,
            rot,
            dib.bits,
            dib.stride,
        ))
    })()
    .unwrap_or(false);

    let _ = page.Close();
    if ok {
        Some(dib)
    } else {
        None
    }
}

fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_i32_le(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn decode_bmp_into_bgr24(
    bmp: &[u8],
    dst_w: i32,
    dst_h: i32,
    rot: i32,
    dst_bits: *mut u8,
    dst_stride: i32,
) -> bool {
    if bmp.len() < 54 || bmp[0] != b'B' || bmp[1] != b'M' {
        return false;
    }
    let pixel_offset = read_u32_le(bmp, 10) as usize;
    let src_w = read_i32_le(bmp, 18);
    let raw_h = read_i32_le(bmp, 22);
    let bpp = read_u16_le(bmp, 28);
    if src_w <= 0 || raw_h == 0 || (bpp != 24 && bpp != 32) {
        return false;
    }

    let top_down = raw_h < 0;
    let src_h = raw_h.unsigned_abs() as i32;
    let bytes_per_px = (bpp / 8) as usize;
    let src_stride = (((src_w as usize) * bytes_per_px) + 3) & !3;
    let needed = pixel_offset.saturating_add(src_stride.saturating_mul(src_h as usize));
    if needed > bmp.len() {
        return false;
    }

    let src = &bmp[pixel_offset..];
    let dst = unsafe {
        std::slice::from_raw_parts_mut(dst_bits, (dst_stride as usize) * (dst_h as usize))
    };

    if rot == 0 {
        let copy_w = src_w.min(dst_w) as usize;
        let copy_h = src_h.min(dst_h) as usize;
        for y in 0..copy_h {
            let sy = if top_down { y } else { (src_h as usize) - 1 - y };
            let srow = &src[sy * src_stride..sy * src_stride + copy_w * bytes_per_px];
            let drow = &mut dst[y * (dst_stride as usize)..y * (dst_stride as usize) + copy_w * 3];
            if bytes_per_px == 3 {
                drow.copy_from_slice(srow);
            } else {
                for x in 0..copy_w {
                    let si = x * 4;
                    let di = x * 3;
                    drow[di] = srow[si];
                    drow[di + 1] = srow[si + 1];
                    drow[di + 2] = srow[si + 2];
                }
            }
        }
        return true;
    }

    for sy_logical in 0..src_h {
        let sy_buf = if top_down {
            sy_logical as usize
        } else {
            (src_h - 1 - sy_logical) as usize
        };
        let srow_off = sy_buf * src_stride;
        for sx in 0..src_w {
            let (dx, dy) = match rot {
                1 => (src_h - 1 - sy_logical, sx),
                2 => (src_w - 1 - sx, src_h - 1 - sy_logical),
                3 => (sy_logical, src_w - 1 - sx),
                _ => (sx, sy_logical),
            };
            if dx >= 0 && dx < dst_w && dy >= 0 && dy < dst_h {
                let si = srow_off + (sx as usize) * bytes_per_px;
                let di = (dy as usize) * (dst_stride as usize) + (dx as usize) * 3;
                dst[di] = src[si];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si + 2];
            }
        }
    }

    true
}
