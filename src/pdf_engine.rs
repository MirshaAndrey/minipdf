use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use windows::core::{GUID, Interface, PCWSTR};
use windows::Data::Pdf::{PdfDocument as WinPdfDocument, PdfPageRenderOptions};
use windows::Foundation::Rect;
use windows::Storage::Streams::{
    Buffer, IRandomAccessStream, InMemoryRandomAccessStream, InputStreamOptions,
};
use windows::UI::Color;
use windows::Win32::System::WinRT::{
    CreateRandomAccessStreamOnFile, IBufferByteAccess, RoInitialize, RoUninitialize,
    RO_INIT_MULTITHREADED,
};

/// `CLSID_WICBmpEncoder` == `BitmapEncoder::BmpEncoderId()`
const BMP_ENCODER_ID: GUID = GUID::from_u128(0x69be8bb4_d66d_47c8_865a_ed1589433782);

/// Windows.Data.Pdf returns page sizes in DIPs (96 DPI); convert to PDF points (72 DPI).
const DIP_TO_PT: f32 = 72.0 / 96.0;

enum WorkerCmd {
    Open {
        path: PathBuf,
        reply: Sender<Result<Vec<(f32, f32)>, String>>,
    },
    Render {
        page_index: usize,
        full_w: i32,
        full_h: i32,
        clip_x: i32,
        clip_y: i32,
        clip_w: i32,
        clip_h: i32,
        rotation: i32,
        dst_ptr: usize,
        dst_stride: i32,
        reply: Sender<bool>,
    },
    Close,
    Shutdown,
}

/// Built-in Windows 11 `Windows.Data.Pdf` engine running on a dedicated MTA thread
/// so WinRT async calls never block/deadlock the STA UI message loop.
pub struct PdfEngine {
    tx: Sender<WorkerCmd>,
}

impl PdfEngine {
    pub fn new() -> Result<Arc<Self>, String> {
        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();

        thread::Builder::new()
            .name("winrt-pdf".to_string())
            .spawn(move || worker_loop(rx, init_tx))
            .map_err(|e| format!("Не удалось запустить поток WinRT PDF: {e}"))?;

        init_rx
            .recv()
            .map_err(|_| "Поток WinRT PDF завершился до инициализации.".to_string())??;

        Ok(Arc::new(Self { tx }))
    }

    pub fn open_document(self: &Arc<Self>, path: &Path) -> Result<PdfDocument, String> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCmd::Open {
                path: canonical.clone(),
                reply: reply_tx,
            })
            .map_err(|_| "Движок PDF недоступен.".to_string())?;

        let page_sizes = reply_rx
            .recv()
            .map_err(|_| "Ошибка ответа движка PDF.".to_string())??;

        Ok(PdfDocument {
            engine: Arc::clone(self),
            path: canonical,
            page_sizes,
        })
    }
}

impl Drop for PdfEngine {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCmd::Shutdown);
    }
}

pub struct PdfDocument {
    engine: Arc<PdfEngine>,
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

    /// Renders a rectangular region of `page_index` directly into a top-down 24-bit BGR DIBSection.
    pub fn render_region_into_bgr24(
        &self,
        page_index: usize,
        full_w: i32,
        full_h: i32,
        clip_x: i32,
        clip_y: i32,
        clip_w: i32,
        clip_h: i32,
        rotation: i32,
        dst_bits: *mut u8,
        dst_stride: i32,
    ) -> bool {
        if page_index >= self.page_sizes.len() || clip_w <= 0 || clip_h <= 0 || dst_bits.is_null() {
            return false;
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .engine
            .tx
            .send(WorkerCmd::Render {
                page_index,
                full_w,
                full_h,
                clip_x,
                clip_y,
                clip_w,
                clip_h,
                rotation: rotation & 3,
                dst_ptr: dst_bits as usize,
                dst_stride,
                reply: reply_tx,
            })
            .is_err()
        {
            return false;
        }
        reply_rx.recv().unwrap_or(false)
    }
}

impl Drop for PdfDocument {
    fn drop(&mut self) {
        let _ = self.engine.tx.send(WorkerCmd::Close);
    }
}

fn worker_loop(rx: Receiver<WorkerCmd>, init_tx: Sender<Result<(), String>>) {
    let ro_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    if let Err(e) = ro_ok {
        let _ = init_tx.send(Err(format!("Ошибка инициализации WinRT: {e}")));
        return;
    }
    let _ = init_tx.send(Ok(()));

    let mut current_doc: Option<WinPdfDocument> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Open { path, reply } => {
                current_doc = None;
                match open_winrt_pdf(&path) {
                    Ok((doc, sizes)) => {
                        current_doc = Some(doc);
                        let _ = reply.send(Ok(sizes));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            WorkerCmd::Render {
                page_index,
                full_w,
                full_h,
                clip_x,
                clip_y,
                clip_w,
                clip_h,
                rotation,
                dst_ptr,
                dst_stride,
                reply,
            } => {
                let ok = if let Some(ref doc) = current_doc {
                    render_winrt_page(
                        doc,
                        page_index as u32,
                        full_w,
                        full_h,
                        clip_x,
                        clip_y,
                        clip_w,
                        clip_h,
                        rotation,
                        dst_ptr as *mut u8,
                        dst_stride,
                    )
                } else {
                    false
                };
                let _ = reply.send(ok);
            }
            WorkerCmd::Close => {
                current_doc = None;
            }
            WorkerCmd::Shutdown => {
                drop(current_doc);
                break;
            }
        }
    }

    unsafe {
        RoUninitialize();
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

    let count = doc.PageCount().map_err(|e| format!("Ошибка чтения страниц: {e}"))?;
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

#[allow(clippy::too_many_arguments)]
fn render_winrt_page(
    doc: &WinPdfDocument,
    page_index: u32,
    full_w: i32,
    full_h: i32,
    clip_x: i32,
    clip_y: i32,
    clip_w: i32,
    clip_h: i32,
    rotation: i32,
    dst_bits: *mut u8,
    dst_stride: i32,
) -> bool {
    let Ok(page) = doc.GetPage(page_index) else {
        return false;
    };
    let Ok(page_sz) = page.Size() else {
        let _ = page.Close();
        return false;
    };

    // Map rotated clip rectangle back to unrotated page DIP coordinates
    let rot = rotation & 3;
    let (unrot_full_w, unrot_full_h) = if (rot & 1) == 1 {
        (full_h, full_w)
    } else {
        (full_w, full_h)
    };

    let (ux0, uy0, uw, uh) = match rot {
        1 => (clip_y, full_w - clip_x - clip_w, clip_h, clip_w),
        2 => (full_w - clip_x - clip_w, full_h - clip_y - clip_h, clip_w, clip_h),
        3 => (full_h - clip_y - clip_h, clip_x, clip_h, clip_w),
        _ => (clip_x, clip_y, clip_w, clip_h),
    };

    let render_w = uw.max(1) as u32;
    let render_h = uh.max(1) as u32;

    let res = (|| -> windows::core::Result<bool> {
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

        // If clipped (high zoom), set SourceRect in page DIP units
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

        let ok = decode_bmp_into_bgr24(bmp_bytes, clip_w, clip_h, rot, dst_bits, dst_stride);
        Ok(ok)
    })();

    let _ = page.Close();
    res.unwrap_or(false)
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

/// Decodes an uncompressed 24-bit or 32-bit BMP directly into a top-down 24-bit BGR DIBSection,
/// applying 0°/90°/180°/270° clockwise rotation in a single pass.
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

    // Rotated 90° / 180° / 270° clockwise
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
