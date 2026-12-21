#![windows_subsystem = "windows"]

mod cache;
mod pdf_engine;
mod renderer;
mod state;
mod viewer;

use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::time::Instant;

use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{BOOL, FreeLibrary, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, ScreenToClient,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_ADD, VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE,
    VK_F1, VK_F11, VK_HOME, VK_LEFT, VK_NEXT, VK_OEM_MINUS, VK_OEM_PLUS, VK_PRIOR, VK_RIGHT,
    VK_SHIFT, VK_SPACE, VK_SUBTRACT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, IsZoomed, KillTimer, LoadCursorW,
    MessageBoxW, PostQuitMessage, RegisterClassExW, SetCursor, SetTimer, SetWindowLongPtrW,
    SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, GWL_STYLE, HWND_TOP,
    IDC_ARROW, IDC_HAND, MB_ICONERROR, MB_OK, MSG, SIZE_MINIMIZED, SWP_FRAMECHANGED, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SW_MAXIMIZE, SW_SHOW, WINDOWPLACEMENT, WM_DESTROY,
    WM_DPICHANGED, WM_DROPFILES, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_PAINT, WM_SETCURSOR, WM_SIZE,
    WM_TIMER, WNDCLASSEXW, WS_EX_ACCEPTFILES, WS_OVERLAPPEDWINDOW,
};

use crate::pdf_engine::{PdfEngine, WM_APP_PAGE_READY};
use crate::renderer::Renderer;
use crate::state::{AppStateStore, WindowBounds, ZoomMode};
use crate::viewer::Viewer;

const TIMER_ANIM: usize = 1;
const TIMER_IDLE_TRIM: usize = 2;

struct App {
    hwnd: HWND,
    engine: Arc<PdfEngine>,
    renderer: Renderer,
    viewer: Viewer,
    store: AppStateStore,

    phys_w: u32,
    phys_h: u32,
    last_title: String,

    anim_timer_active: bool,
    last_tick: Instant,

    panning: bool,
    pan_last_x: f32,
    pan_last_y: f32,

    fullscreen: bool,
    saved_style: isize,
    saved_placement: WINDOWPLACEMENT,
}

impl App {
    fn new(hwnd: HWND, engine: Arc<PdfEngine>, store: AppStateStore) -> Self {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
        let dpi_scale = dpi / 96.0;
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let phys_w = (rc.right - rc.left).max(1) as u32;
        let phys_h = (rc.bottom - rc.top).max(1) as u32;

        let renderer = Renderer::new(dpi as u32);
        let viewer = Viewer::new(
            phys_w as f32 / dpi_scale,
            phys_h as f32 / dpi_scale,
            dpi_scale,
        );

        Self {
            hwnd,
            engine,
            renderer,
            viewer,
            store,
            phys_w,
            phys_h,
            last_title: String::new(),
            anim_timer_active: false,
            last_tick: Instant::now(),
            panning: false,
            pan_last_x: 0.0,
            pan_last_y: 0.0,
            fullscreen: false,
            saved_style: 0,
            saved_placement: WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            },
        }
    }

    fn save_current_doc_state(&mut self) {
        if let Some(doc) = &self.viewer.doc {
            if let Some(st) = self.viewer.capture_doc_state() {
                self.store.set_doc(&doc.path, st);
            }
        }
    }

    fn save_all_state(&mut self) {
        self.save_current_doc_state();
        if !self.fullscreen {
            let mut wp = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            unsafe {
                if GetWindowPlacement(self.hwnd, &mut wp).is_ok() {
                    let r = wp.rcNormalPosition;
                    self.store.window = Some(WindowBounds {
                        x: r.left,
                        y: r.top,
                        width: (r.right - r.left).max(400),
                        height: (r.bottom - r.top).max(300),
                        maximized: IsZoomed(self.hwnd).as_bool(),
                    });
                }
            }
        }
        self.store.save();
    }

    fn open_pdf(&mut self, path: &Path) {
        self.save_current_doc_state();
        match self.engine.open_document(path) {
            Ok(doc) => {
                let saved = self.store.get_doc(&doc.path);
                self.renderer.invalidate_cache();
                self.viewer.set_document(doc, saved);
                self.update_title();
                self.ensure_animation_timer();
                self.request_repaint();
            }
            Err(err) => {
                self.viewer.error_message = Some(err);
                self.request_repaint();
            }
        }
    }

    fn open_file_dialog(&mut self) {
        if let Some(path) = pick_pdf_file(self.hwnd) {
            self.open_pdf(&path);
        }
    }

    fn update_title(&mut self) {
        let title = self.viewer.window_title();
        if title != self.last_title {
            self.last_title = title.clone();
            let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr()));
            }
        }
    }

    fn request_repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn arm_idle_trim_timer(&self) {
        unsafe {
            SetTimer(self.hwnd, TIMER_IDLE_TRIM, 600, None);
        }
    }

    fn ensure_animation_timer(&mut self) {
        if self.viewer.needs_animation_tick() && !self.anim_timer_active {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_IDLE_TRIM);
                SetTimer(self.hwnd, TIMER_ANIM, 8, None);
            }
            self.anim_timer_active = true;
            self.last_tick = Instant::now();
        }
    }

    fn stop_animation_timer(&mut self) {
        if self.anim_timer_active {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_ANIM);
            }
            self.anim_timer_active = false;
        }
    }

    fn on_timer(&mut self, id: usize) {
        if id == TIMER_IDLE_TRIM {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_IDLE_TRIM);
            }
            if !self.anim_timer_active && !self.panning && !self.viewer.scrollbar_dragging {
                let (s, e) = self.viewer.visible_page_range();
                self.renderer.trim_idle(s, e);
            }
            return;
        }

        if id == TIMER_ANIM {
            let now = Instant::now();
            let dt = now.duration_since(self.last_tick).as_secs_f32();
            self.last_tick = now;

            if self.viewer.step_animation(dt) {
                self.update_title();
                self.request_repaint();
            }
            if !self.viewer.needs_animation_tick() {
                self.stop_animation_timer();
                self.arm_idle_trim_timer();
            }
        }
    }

    fn on_size(&mut self, size_type: usize, phys_w: u32, phys_h: u32) {
        if size_type == SIZE_MINIMIZED as usize || phys_w == 0 || phys_h == 0 {
            self.renderer.on_minimize();
            return;
        }
        self.phys_w = phys_w;
        self.phys_h = phys_h;
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32;
        let dpi_scale = dpi / 96.0;
        self.viewer.resize(
            phys_w as f32 / dpi_scale,
            phys_h as f32 / dpi_scale,
            dpi_scale,
        );
        self.update_title();
        self.engine.bump_generation();
        self.renderer.clear_in_flight();
        self.arm_idle_trim_timer();
        self.request_repaint();
    }

    fn on_dpi_changed(&mut self, new_dpi: u32, suggested: *const RECT) {
        let dpi = new_dpi.max(96) as f32;
        let dpi_scale = dpi / 96.0;
        unsafe {
            if !suggested.is_null() {
                let r = *suggested;
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOOWNERZORDER,
                );
            }
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            self.phys_w = (rc.right - rc.left).max(1) as u32;
            self.phys_h = (rc.bottom - rc.top).max(1) as u32;
        }
        self.viewer.resize(
            self.phys_w as f32 / dpi_scale,
            self.phys_h as f32 / dpi_scale,
            dpi_scale,
        );
        self.arm_idle_trim_timer();
        self.request_repaint();
    }

    fn toggle_fullscreen(&mut self) {
        unsafe {
            if !self.fullscreen {
                self.saved_style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                self.saved_placement.length = size_of::<WINDOWPLACEMENT>() as u32;
                let _ = GetWindowPlacement(self.hwnd, &mut self.saved_placement);

                let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(mon, &mut mi).as_bool() {
                    let r = mi.rcMonitor;
                    SetWindowLongPtrW(
                        self.hwnd,
                        GWL_STYLE,
                        self.saved_style & !(WS_OVERLAPPEDWINDOW.0 as isize),
                    );
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_TOP,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                    self.fullscreen = true;
                }
            } else {
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, self.saved_style);
                let _ = SetWindowPlacement(self.hwnd, &self.saved_placement);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE,
                );
                self.fullscreen = false;
            }
        }
    }

    fn on_key_down(&mut self, vk: u16) {
        let ctrl = is_key_down(VK_CONTROL.0);
        let shift = is_key_down(VK_SHIFT.0);

        if ctrl {
            match vk {
                0x4F => {
                    self.open_file_dialog();
                    return;
                }
                0x31 => {
                    self.viewer.set_zoom_mode(ZoomMode::FitWidth);
                    self.on_scale_or_rotation_changed();
                    return;
                }
                0x32 => {
                    self.viewer.set_zoom_mode(ZoomMode::FitPage);
                    self.on_scale_or_rotation_changed();
                    return;
                }
                0x30 => {
                    self.viewer.set_zoom_mode(ZoomMode::Custom);
                    self.on_scale_or_rotation_changed();
                    return;
                }
                x if x == VK_OEM_PLUS.0 || x == VK_ADD.0 => {
                    self.viewer
                        .zoom_at(1.15, self.viewer.viewport_w * 0.5, self.viewer.viewport_h * 0.4);
                    self.on_scale_or_rotation_changed();
                    return;
                }
                x if x == VK_OEM_MINUS.0 || x == VK_SUBTRACT.0 => {
                    self.viewer.zoom_at(
                        1.0 / 1.15,
                        self.viewer.viewport_w * 0.5,
                        self.viewer.viewport_h * 0.4,
                    );
                    self.on_scale_or_rotation_changed();
                    return;
                }
                _ => {}
            }
        }

        match vk {
            x if x == VK_ESCAPE.0 => {
                if self.viewer.show_help {
                    self.viewer.show_help = false;
                    self.request_repaint();
                } else if self.viewer.error_message.is_some() {
                    self.viewer.error_message = None;
                    self.request_repaint();
                } else if self.fullscreen {
                    self.toggle_fullscreen();
                }
            }
            x if x == VK_F11.0 => self.toggle_fullscreen(),
            x if x == VK_F1.0 || x == 0x48 => {
                self.viewer.show_help = !self.viewer.show_help;
                self.request_repaint();
            }
            x if x == VK_DOWN.0 || x == 0x4A => {
                self.viewer.scroll_by_smooth(0.0, 96.0);
                self.after_view_change();
            }
            x if x == VK_UP.0 || x == 0x4B => {
                self.viewer.scroll_by_smooth(0.0, -96.0);
                self.after_view_change();
            }
            x if x == VK_NEXT.0 => {
                let step = (self.viewer.viewport_h * 0.88).max(120.0);
                self.viewer.scroll_by_smooth(0.0, step);
                self.after_view_change();
            }
            x if x == VK_PRIOR.0 => {
                let step = (self.viewer.viewport_h * 0.88).max(120.0);
                self.viewer.scroll_by_smooth(0.0, -step);
                self.after_view_change();
            }
            x if x == VK_SPACE.0 => {
                let step = (self.viewer.viewport_h * 0.88).max(120.0);
                self.viewer
                    .scroll_by_smooth(0.0, if shift { -step } else { step });
                self.after_view_change();
            }
            x if x == VK_RIGHT.0 => {
                if self.viewer.max_scroll_x() > 1.0 && shift {
                    self.viewer.scroll_by_smooth(96.0, 0.0);
                } else {
                    self.viewer.goto_next_page();
                }
                self.after_view_change();
            }
            x if x == VK_LEFT.0 => {
                if self.viewer.max_scroll_x() > 1.0 && shift {
                    self.viewer.scroll_by_smooth(-96.0, 0.0);
                } else {
                    self.viewer.goto_prev_page();
                }
                self.after_view_change();
            }
            x if x == VK_HOME.0 => {
                self.viewer.goto_page(0);
                self.after_view_change();
            }
            x if x == VK_END.0 => {
                if let Some(doc) = &self.viewer.doc {
                    self.viewer.goto_page(doc.page_count().saturating_sub(1));
                    self.after_view_change();
                }
            }
            0x31 => {
                self.viewer.set_zoom_mode(ZoomMode::FitWidth);
                self.on_scale_or_rotation_changed();
            }
            0x32 => {
                self.viewer.set_zoom_mode(ZoomMode::FitPage);
                self.on_scale_or_rotation_changed();
            }
            0x30 => {
                self.viewer.set_zoom_mode(ZoomMode::Custom);
                self.on_scale_or_rotation_changed();
            }
            x if x == VK_OEM_PLUS.0 || x == VK_ADD.0 => {
                self.viewer
                    .zoom_at(1.15, self.viewer.viewport_w * 0.5, self.viewer.viewport_h * 0.4);
                self.on_scale_or_rotation_changed();
            }
            x if x == VK_OEM_MINUS.0 || x == VK_SUBTRACT.0 => {
                self.viewer.zoom_at(
                    1.0 / 1.15,
                    self.viewer.viewport_w * 0.5,
                    self.viewer.viewport_h * 0.4,
                );
                self.on_scale_or_rotation_changed();
            }
            0x52 => {
                self.viewer.rotate_by(if shift { -1 } else { 1 });
                self.on_scale_or_rotation_changed();
            }
            _ => {}
        }
    }

    fn on_page_ready(&mut self) {
        let items = self.engine.drain_completed();
        let active_id = self.viewer.doc.as_ref().map(|d| d.doc_id);
        if self.renderer.accept_completed(active_id, items) {
            self.request_repaint();
        }
    }

    fn on_scale_or_rotation_changed(&mut self) {
        self.engine.bump_generation();
        self.renderer.clear_in_flight();
        self.after_view_change();
    }

    fn after_view_change(&mut self) {
        self.update_title();
        self.ensure_animation_timer();
        self.request_repaint();
    }

    fn on_mouse_wheel(&mut self, wparam: WPARAM, lparam: LPARAM, horizontal: bool) {
        let delta = ((wparam.0 >> 16) as u16 as i16) as f32 / 120.0;
        if delta == 0.0 {
            return;
        }
        let ctrl = is_key_down(VK_CONTROL.0);
        let shift = is_key_down(VK_SHIFT.0);
        // Windows 11 precision touchpads send high-frequency fractional deltas (< 0.85):
        // apply them 1:1 immediately to avoid double-smoothing lag.
        let is_precision_touchpad = delta.abs() < 0.85;

        if ctrl && !horizontal {
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            unsafe {
                let _ = ScreenToClient(self.hwnd, &mut pt);
            }
            let sx = pt.x as f32 / self.viewer.dpi_scale;
            let sy = pt.y as f32 / self.viewer.dpi_scale;
            let factor = 1.14f32.powf(delta);
            self.viewer.zoom_at(factor, sx, sy);
            self.on_scale_or_rotation_changed();
        } else if horizontal || shift {
            let dx = if horizontal { delta * 120.0 } else { -delta * 120.0 };
            if is_precision_touchpad {
                self.viewer.pan_by_immediate(dx, 0.0);
            } else {
                self.viewer.scroll_by_smooth(dx, 0.0);
            }
            self.after_view_change();
        } else if is_precision_touchpad {
            self.viewer.pan_by_immediate(0.0, -delta * 110.0);
            self.after_view_change();
        } else {
            self.viewer.scroll_by_smooth(0.0, -delta * 135.0);
            self.after_view_change();
        }
    }

    fn on_lbutton_down(&mut self, lparam: LPARAM) {
        let (x, y) = client_dips(lparam, self.viewer.dpi_scale);

        if self.viewer.show_help {
            self.viewer.show_help = false;
            self.request_repaint();
            return;
        }
        if self.viewer.doc.is_none() {
            self.open_file_dialog();
            return;
        }

        if let Some((on_thumb, sb)) = self.viewer.hit_test_scrollbar(x, y) {
            self.viewer.scrollbar_dragging = true;
            if on_thumb {
                self.viewer.scrollbar_drag_offset = y - sb.thumb_y;
            } else {
                self.viewer.scrollbar_drag_offset = sb.thumb_h * 0.5;
                self.viewer.scroll_from_scrollbar_y(y);
            }
            unsafe {
                SetCapture(self.hwnd);
            }
            self.after_view_change();
            return;
        }

        self.panning = true;
        self.pan_last_x = x;
        self.pan_last_y = y;
        unsafe {
            SetCapture(self.hwnd);
        }
    }

    fn on_mouse_move(&mut self, lparam: LPARAM) {
        let (x, y) = client_dips(lparam, self.viewer.dpi_scale);

        if self.viewer.scrollbar_dragging {
            self.viewer.scroll_from_scrollbar_y(y);
            self.after_view_change();
            return;
        }

        if self.panning {
            let dx = self.pan_last_x - x;
            let dy = self.pan_last_y - y;
            self.pan_last_x = x;
            self.pan_last_y = y;
            self.viewer.pan_by_immediate(dx, dy);
            self.after_view_change();
            return;
        }

        let hovered = self.viewer.hit_test_scrollbar(x, y).is_some();
        if hovered != self.viewer.scrollbar_hovered {
            self.viewer.scrollbar_hovered = hovered;
            self.request_repaint();
        }
    }

    fn on_lbutton_up(&mut self) {
        if self.viewer.scrollbar_dragging {
            self.viewer.scrollbar_dragging = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            self.arm_idle_trim_timer();
            self.request_repaint();
        }
        if self.panning {
            self.panning = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            self.arm_idle_trim_timer();
        }
    }

    fn on_drop_files(&mut self, wparam: WPARAM) {
        if let Some(path) = extract_dropped_file_lazy(wparam.0 as *mut c_void) {
            self.open_pdf(&path);
        }
    }

    fn on_paint(&mut self) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = unsafe { BeginPaint(self.hwnd, &mut ps) };
        if !hdc.is_invalid() {
            self.renderer
                .paint(hdc, self.phys_w, self.phys_h, &self.viewer);
        }
        unsafe {
            let _ = EndPaint(self.hwnd, &ps);
        }
        if !self.anim_timer_active {
            self.arm_idle_trim_timer();
        }
    }
}

fn client_dips(lparam: LPARAM, dpi_scale: f32) -> (f32, f32) {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    (x / dpi_scale, y / dpi_scale)
}

fn is_key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

/// Lazily loads `shell32.dll` ONLY when a file is dropped (avoids 16+ MB of Shell/Storage DLLs at startup).
fn extract_dropped_file_lazy(hdrop: *mut c_void) -> Option<PathBuf> {
    type FnDragQueryFileW = unsafe extern "system" fn(*mut c_void, u32, *mut u16, u32) -> u32;
    type FnDragFinish = unsafe extern "system" fn(*mut c_void);

    unsafe {
        let hmod = LoadLibraryW(w!("shell32.dll")).ok()?;
        let q = GetProcAddress(hmod, s!("DragQueryFileW"));
        let f = GetProcAddress(hmod, s!("DragFinish"));
        let result = if let (Some(q_proc), Some(f_proc)) = (q, f) {
            let query: FnDragQueryFileW = std::mem::transmute(q_proc);
            let finish: FnDragFinish = std::mem::transmute(f_proc);
            let len = query(hdrop, 0, ptr::null_mut(), 0);
            let path = if len > 0 {
                let mut buf = vec![0u16; (len + 1) as usize];
                query(hdrop, 0, buf.as_mut_ptr(), len + 1);
                Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
            } else {
                None
            };
            finish(hdrop);
            path
        } else {
            None
        };
        let _ = FreeLibrary(hmod);
        result
    }
}

#[repr(C)]
struct OpenFileNameW {
    l_struct_size: u32,
    hwnd_owner: HWND,
    h_instance: *mut c_void,
    lpstr_filter: *const u16,
    lpstr_custom_filter: *mut u16,
    n_max_cust_filter: u32,
    n_filter_index: u32,
    lpstr_file: *mut u16,
    n_max_file: u32,
    lpstr_file_title: *mut u16,
    n_max_file_title: u32,
    lpstr_initial_dir: *const u16,
    lpstr_title: *const u16,
    flags: u32,
    n_file_offset: u16,
    n_file_extension: u16,
    lpstr_def_ext: *const u16,
    l_cust_data: isize,
    lpfn_hook: *mut c_void,
    lp_template_name: *const u16,
    pv_reserved: *mut c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

/// Lazily loads `comdlg32.dll` ONLY when the user presses `Ctrl+O` (zero COM/Shell overhead at startup).
fn pick_pdf_file(owner: HWND) -> Option<PathBuf> {
    type FnGetOpenFileNameW = unsafe extern "system" fn(*mut OpenFileNameW) -> BOOL;
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

    let filter: Vec<u16> = "PDF-документы (*.pdf)\0*.pdf\0Все файлы (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "Открыть PDF\0".encode_utf16().collect();
    let mut file_buf = vec![0u16; 32768];

    unsafe {
        let hmod = LoadLibraryW(w!("comdlg32.dll")).ok()?;
        let proc = GetProcAddress(hmod, s!("GetOpenFileNameW"));
        let res = if let Some(p) = proc {
            let get_open_file_name: FnGetOpenFileNameW = std::mem::transmute(p);
            let mut ofn = OpenFileNameW {
                l_struct_size: size_of::<OpenFileNameW>() as u32,
                hwnd_owner: owner,
                h_instance: ptr::null_mut(),
                lpstr_filter: filter.as_ptr(),
                lpstr_custom_filter: ptr::null_mut(),
                n_max_cust_filter: 0,
                n_filter_index: 1,
                lpstr_file: file_buf.as_mut_ptr(),
                n_max_file: file_buf.len() as u32,
                lpstr_file_title: ptr::null_mut(),
                n_max_file_title: 0,
                lpstr_initial_dir: ptr::null(),
                lpstr_title: title.as_ptr(),
                flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
                n_file_offset: 0,
                n_file_extension: 0,
                lpstr_def_ext: ptr::null(),
                l_cust_data: 0,
                lpfn_hook: ptr::null_mut(),
                lp_template_name: ptr::null(),
                pv_reserved: ptr::null_mut(),
                dw_reserved: 0,
                flags_ex: 0,
            };
            if get_open_file_name(&mut ofn).as_bool() {
                let end = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
                if end > 0 {
                    Some(PathBuf::from(String::from_utf16_lossy(&file_buf[..end])))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let _ = FreeLibrary(hmod);
        res
    }
}

fn apply_win11_theme(hwnd: HWND) {
    unsafe {
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const BOOL as *const c_void,
            size_of::<BOOL>() as u32,
        );
    }
}

fn show_error_box(msg: &str) {
    let text: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(text.as_ptr()),
            w!("MiniPDF — Ошибка"),
            MB_OK | MB_ICONERROR,
        );
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            app.on_paint();
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            app.on_size(wparam.0, w, h);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            app.on_dpi_changed(new_dpi, lparam.0 as *const RECT);
            LRESULT(0)
        }
        WM_TIMER => {
            app.on_timer(wparam.0);
            LRESULT(0)
        }
        WM_APP_PAGE_READY => {
            app.on_page_ready();
            LRESULT(0)
        }
        WM_KEYDOWN => {
            app.on_key_down(wparam.0 as u16);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            app.on_mouse_wheel(wparam, lparam, false);
            LRESULT(0)
        }
        WM_MOUSEHWHEEL => {
            app.on_mouse_wheel(wparam, lparam, true);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            app.on_lbutton_down(lparam);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            app.on_mouse_move(lparam);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            app.on_lbutton_up();
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == 1 {
                let cursor_id = if app.panning || app.viewer.doc.is_none() {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DROPFILES => {
            app.on_drop_files(wparam);
            LRESULT(0)
        }
        WM_DESTROY => {
            app.stop_animation_timer();
            let _ = KillTimer(hwnd, TIMER_IDLE_TRIM);
            app.save_all_state();
            app.renderer.release_all();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let engine = match PdfEngine::new() {
        Ok(e) => e,
        Err(e) => {
            show_error_box(&e);
            return;
        }
    };

    let store = AppStateStore::load();
    let (wx, wy, ww, wh, start_max) = match store.window {
        Some(b) => (b.x, b.y, b.width, b.height, b.maximized),
        None => (CW_USEDEFAULT, CW_USEDEFAULT, 1060, 820, false),
    };

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("MiniPdfWindowClass");

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = match CreateWindowExW(
            WS_EX_ACCEPTFILES,
            class_name,
            w!("MiniPDF"),
            WS_OVERLAPPEDWINDOW,
            wx,
            wy,
            ww,
            wh,
            HWND::default(),
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                show_error_box(&format!("Не удалось создать окно: {e}"));
                return;
            }
        };

        apply_win11_theme(hwnd);
        engine.set_notify_hwnd(hwnd);

        let mut app = Box::new(App::new(hwnd, engine, store));

        let mut wr = RECT::default();
        let _ = GetWindowRect(hwnd, &mut wr);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&mut *app as *mut App) as isize);

        if let Some(arg) = std::env::args_os().nth(1) {
            let path = PathBuf::from(arg);
            if path.exists() {
                app.open_pdf(&path);
            }
        }

        let _ = ShowWindow(hwnd, if start_max { SW_MAXIMIZE } else { SW_SHOW });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(app);
    }
}
