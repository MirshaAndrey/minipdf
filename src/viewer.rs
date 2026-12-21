use std::time::{Duration, Instant};

use crate::pdf_engine::PdfDocument;
use crate::state::{DocViewState, ZoomMode};

pub const PT_TO_DIP: f32 = 96.0 / 72.0;
pub const PAGE_GAP: f32 = 16.0;
pub const V_MARGIN: f32 = 20.0;
pub const H_MARGIN: f32 = 24.0;
pub const SCROLLBAR_GUTTER: f32 = 14.0;
pub const MIN_ZOOM: f32 = 0.15;
pub const MAX_ZOOM: f32 = 8.0;

#[derive(Clone, Copy, Debug)]
pub struct PageLayout {
    pub index: usize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct ScrollbarGeometry {
    pub track_x: f32,
    pub track_y: f32,
    pub track_w: f32,
    pub track_h: f32,
    pub thumb_y: f32,
    pub thumb_h: f32,
}

pub struct Viewer {
    pub doc: Option<PdfDocument>,
    pub pages: Vec<PageLayout>,
    pub total_height: f32,
    pub max_content_width: f32,

    pub viewport_w: f32,
    pub viewport_h: f32,
    pub dpi_scale: f32,

    pub zoom_mode: ZoomMode,
    pub zoom: f32,
    pub rotation: i32,

    pub scroll_x: f32,
    pub scroll_y: f32,
    pub target_scroll_x: f32,
    pub target_scroll_y: f32,

    pub show_help: bool,
    pub error_message: Option<String>,

    pub hud_last_active: Instant,
    pub last_rendered_hud_opacity: f32,
    pub scrollbar_hovered: bool,
    pub scrollbar_dragging: bool,
    pub scrollbar_drag_offset: f32,
}

impl Viewer {
    pub fn new(viewport_w: f32, viewport_h: f32, dpi_scale: f32) -> Self {
        Self {
            doc: None,
            pages: Vec::new(),
            total_height: 0.0,
            max_content_width: 0.0,
            viewport_w: viewport_w.max(1.0),
            viewport_h: viewport_h.max(1.0),
            dpi_scale: dpi_scale.max(1.0),
            zoom_mode: ZoomMode::FitWidth,
            zoom: 1.0,
            rotation: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            target_scroll_x: 0.0,
            target_scroll_y: 0.0,
            show_help: false,
            error_message: None,
            hud_last_active: Instant::now(),
            last_rendered_hud_opacity: 0.0,
            scrollbar_hovered: false,
            scrollbar_dragging: false,
            scrollbar_drag_offset: 0.0,
        }
    }

    pub fn touch_hud(&mut self) {
        self.hud_last_active = Instant::now();
        self.last_rendered_hud_opacity = 1.0;
    }

    /// Returns HUD opacity in `[0.0, 1.0]`.
    pub fn hud_opacity(&self) -> f32 {
        if self.doc.is_none() {
            return 0.0;
        }
        let elapsed = self.hud_last_active.elapsed().as_secs_f32();
        let hold = 2.0;
        let fade = 0.4;
        if elapsed <= hold {
            1.0
        } else if elapsed < hold + fade {
            1.0 - (elapsed - hold) / fade
        } else {
            0.0
        }
    }

    pub fn is_hud_animating(&self) -> bool {
        if self.doc.is_none() {
            return false;
        }
        self.hud_last_active.elapsed() < Duration::from_millis(2450)
    }

    pub fn is_scroll_animating(&self) -> bool {
        (self.target_scroll_y - self.scroll_y).abs() > 0.35
            || (self.target_scroll_x - self.scroll_x).abs() > 0.35
    }

    pub fn needs_animation_tick(&self) -> bool {
        self.is_scroll_animating() || self.is_hud_animating()
    }

    pub fn step_animation(&mut self, dt_secs: f32) -> bool {
        let mut changed = false;
        let dt = dt_secs.clamp(0.001, 0.05);
        let alpha = 1.0 - (-15.0 * dt).exp();

        let dy = self.target_scroll_y - self.scroll_y;
        if dy.abs() > 0.25 {
            self.scroll_y += dy * alpha;
            changed = true;
        } else if dy != 0.0 {
            self.scroll_y = self.target_scroll_y;
            changed = true;
        }

        let dx = self.target_scroll_x - self.scroll_x;
        if dx.abs() > 0.25 {
            self.scroll_x += dx * alpha;
            changed = true;
        } else if dx != 0.0 {
            self.scroll_x = self.target_scroll_x;
            changed = true;
        }

        let hud_op = self.hud_opacity();
        if (hud_op - self.last_rendered_hud_opacity).abs() > 0.005 {
            self.last_rendered_hud_opacity = hud_op;
            changed = true;
        }
        changed
    }

    pub fn set_document(&mut self, doc: PdfDocument, saved: Option<DocViewState>) {
        self.doc = Some(doc);
        self.error_message = None;
        self.show_help = false;

        if let Some(st) = saved {
            self.zoom_mode = st.zoom_mode;
            self.zoom = st.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
            self.rotation = st.rotation & 3;
            self.recompute_layout();
            let page_idx = st.page.min(self.pages.len().saturating_sub(1));
            if let Some(p) = self.pages.get(page_idx) {
                let y = p.y + st.page_offset_frac.clamp(0.0, 1.0) * p.height - V_MARGIN;
                self.set_scroll_immediate(0.0, y);
            }
        } else {
            self.zoom_mode = ZoomMode::FitWidth;
            self.zoom = 1.0;
            self.rotation = 0;
            self.recompute_layout();
            self.set_scroll_immediate(0.0, 0.0);
        }
        self.touch_hud();
    }

    pub fn capture_doc_state(&self) -> Option<DocViewState> {
        self.doc.as_ref()?;
        let page = self.current_page_index();
        let frac = if let Some(p) = self.pages.get(page) {
            if p.height > 1.0 {
                ((self.scroll_y + V_MARGIN - p.y) / p.height).clamp(0.0, 1.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        Some(DocViewState {
            page,
            page_offset_frac: frac,
            zoom_mode: self.zoom_mode,
            zoom: self.zoom,
            rotation: self.rotation & 3,
            last_opened: 0,
        })
    }

    pub fn resize(&mut self, viewport_w: f32, viewport_h: f32, dpi_scale: f32) {
        let anchor = self.capture_anchor(self.viewport_w * 0.5, self.viewport_h * 0.5);
        self.viewport_w = viewport_w.max(1.0);
        self.viewport_h = viewport_h.max(1.0);
        self.dpi_scale = dpi_scale.max(1.0);
        self.recompute_layout();
        if let Some(a) = anchor {
            self.restore_anchor(a, self.viewport_w * 0.5, self.viewport_h * 0.5);
        } else {
            self.clamp_scroll();
        }
    }

    fn rotated_page_pts(&self, w: f32, h: f32) -> (f32, f32) {
        if (self.rotation & 1) == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }

    pub fn recompute_layout(&mut self) {
        self.pages.clear();
        self.total_height = 0.0;
        self.max_content_width = 0.0;

        let Some(doc) = &self.doc else {
            return;
        };

        let mut max_w_pts = 1.0f32;
        for &(w, h) in &doc.page_sizes {
            let (rw, _) = self.rotated_page_pts(w, h);
            if rw > max_w_pts {
                max_w_pts = rw;
            }
        }

        let avail_w = (self.viewport_w - 2.0 * H_MARGIN - SCROLLBAR_GUTTER).max(120.0);
        let avail_h = (self.viewport_h - 2.0 * V_MARGIN).max(120.0);

        match self.zoom_mode {
            ZoomMode::FitWidth => {
                self.zoom = (avail_w / (max_w_pts * PT_TO_DIP)).clamp(MIN_ZOOM, MAX_ZOOM);
            }
            ZoomMode::FitPage => {
                let cur = self.current_page_index().min(doc.page_sizes.len() - 1);
                let (w, h) = doc.page_sizes[cur];
                let (rw, rh) = self.rotated_page_pts(w, h);
                let zx = avail_w / (rw * PT_TO_DIP);
                let zy = avail_h / (rh * PT_TO_DIP);
                self.zoom = zx.min(zy).clamp(MIN_ZOOM, MAX_ZOOM);
            }
            ZoomMode::Custom => {
                self.zoom = self.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
            }
        }

        let scale = self.zoom * PT_TO_DIP;
        let mut max_w_dip = 0.0f32;
        for &(w, h) in &doc.page_sizes {
            let (rw, _) = self.rotated_page_pts(w, h);
            let wd = rw * scale;
            if wd > max_w_dip {
                max_w_dip = wd;
            }
        }

        self.max_content_width = max_w_dip + 2.0 * H_MARGIN + SCROLLBAR_GUTTER;
        let canvas_w = self.max_content_width.max(self.viewport_w);

        let mut y = V_MARGIN;
        for (i, &(w, h)) in doc.page_sizes.iter().enumerate() {
            let (rw, rh) = self.rotated_page_pts(w, h);
            let pw = (rw * scale).max(1.0);
            let ph = (rh * scale).max(1.0);
            let x = ((canvas_w - SCROLLBAR_GUTTER - pw) * 0.5).max(H_MARGIN);
            self.pages.push(PageLayout {
                index: i,
                x,
                y,
                width: pw,
                height: ph,
            });
            y += ph + PAGE_GAP;
        }

        self.total_height = (y - PAGE_GAP + V_MARGIN).max(self.viewport_h);
        self.clamp_scroll();
    }

    pub fn max_scroll_x(&self) -> f32 {
        (self.max_content_width - self.viewport_w).max(0.0)
    }

    pub fn max_scroll_y(&self) -> f32 {
        (self.total_height - self.viewport_h).max(0.0)
    }

    pub fn clamp_scroll(&mut self) {
        let mx = self.max_scroll_x();
        let my = self.max_scroll_y();
        self.scroll_x = self.scroll_x.clamp(0.0, mx);
        self.scroll_y = self.scroll_y.clamp(0.0, my);
        self.target_scroll_x = self.target_scroll_x.clamp(0.0, mx);
        self.target_scroll_y = self.target_scroll_y.clamp(0.0, my);
    }

    pub fn set_scroll_immediate(&mut self, x: f32, y: f32) {
        self.scroll_x = x;
        self.scroll_y = y;
        self.target_scroll_x = x;
        self.target_scroll_y = y;
        self.clamp_scroll();
    }

    pub fn scroll_by_smooth(&mut self, dx: f32, dy: f32) {
        self.target_scroll_x = (self.target_scroll_x + dx).clamp(0.0, self.max_scroll_x());
        self.target_scroll_y = (self.target_scroll_y + dy).clamp(0.0, self.max_scroll_y());
        self.touch_hud();
    }

    pub fn pan_by_immediate(&mut self, dx: f32, dy: f32) {
        let nx = (self.scroll_x + dx).clamp(0.0, self.max_scroll_x());
        let ny = (self.scroll_y + dy).clamp(0.0, self.max_scroll_y());
        self.scroll_x = nx;
        self.scroll_y = ny;
        self.target_scroll_x = nx;
        self.target_scroll_y = ny;
        self.touch_hud();
    }

    /// Returns 0-based index of the page intersecting the vertical center of the viewport.
    pub fn current_page_index(&self) -> usize {
        if self.pages.is_empty() {
            return 0;
        }
        let mid_y = self.scroll_y + self.viewport_h * 0.4;
        // Binary search by page.y
        let idx = self.pages.partition_point(|p| p.y + p.height < mid_y);
        idx.min(self.pages.len() - 1)
    }

    pub fn goto_page(&mut self, page_index: usize) {
        if self.pages.is_empty() {
            return;
        }
        let idx = page_index.min(self.pages.len() - 1);
        let y = (self.pages[idx].y - V_MARGIN * 0.5).clamp(0.0, self.max_scroll_y());
        self.target_scroll_y = y;
        self.touch_hud();
    }

    pub fn goto_prev_page(&mut self) {
        let cur = self.current_page_index();
        self.goto_page(cur.saturating_sub(1));
    }

    pub fn goto_next_page(&mut self) {
        let cur = self.current_page_index();
        self.goto_page(cur + 1);
    }

    pub fn set_zoom_mode(&mut self, mode: ZoomMode) {
        let anchor = self.capture_anchor(self.viewport_w * 0.5, self.viewport_h * 0.4);
        self.zoom_mode = mode;
        if mode == ZoomMode::Custom {
            self.zoom = 1.0;
        }
        self.recompute_layout();
        if let Some(a) = anchor {
            self.restore_anchor(a, self.viewport_w * 0.5, self.viewport_h * 0.4);
        }
        self.touch_hud();
    }

    pub fn zoom_at(&mut self, factor: f32, screen_x: f32, screen_y: f32) {
        if self.doc.is_none() {
            return;
        }
        let anchor = self.capture_anchor(screen_x, screen_y);
        let new_zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.zoom_mode = ZoomMode::Custom;
        self.zoom = new_zoom;
        self.recompute_layout();
        if let Some(a) = anchor {
            self.restore_anchor(a, screen_x, screen_y);
        }
        self.touch_hud();
    }

    pub fn rotate_by(&mut self, delta_quarters: i32) {
        if self.doc.is_none() {
            return;
        }
        let page = self.current_page_index();
        self.rotation = (self.rotation + delta_quarters).rem_euclid(4);
        self.recompute_layout();
        if let Some(p) = self.pages.get(page) {
            self.set_scroll_immediate(0.0, p.y - V_MARGIN * 0.5);
        }
        self.touch_hud();
    }

    pub fn visible_page_range(&self) -> (usize, usize) {
        if self.pages.is_empty() {
            return (0, 0);
        }
        let top = self.scroll_y;
        let bottom = self.scroll_y + self.viewport_h;
        let start = self.pages.partition_point(|p| p.y + p.height < top);
        let mut end = start;
        while end < self.pages.len() && self.pages[end].y <= bottom {
            end += 1;
        }
        (start, end)
    }

    pub fn scrollbar_geometry(&self) -> Option<ScrollbarGeometry> {
        let max_y = self.max_scroll_y();
        if max_y <= 1.0 || self.viewport_h < 60.0 {
            return None;
        }
        let margin = 6.0;
        let track_h = (self.viewport_h - 2.0 * margin).max(20.0);
        let visible_ratio = (self.viewport_h / self.total_height).clamp(0.02, 1.0);
        let thumb_h = (track_h * visible_ratio).clamp(32.0, track_h);
        let frac = (self.scroll_y / max_y).clamp(0.0, 1.0);
        let thumb_y = margin + frac * (track_h - thumb_h);
        let width = if self.scrollbar_hovered || self.scrollbar_dragging {
            8.0
        } else {
            5.0
        };
        let track_x = self.viewport_w - width - 4.0;
        Some(ScrollbarGeometry {
            track_x,
            track_y: margin,
            track_w: width,
            track_h,
            thumb_y,
            thumb_h,
        })
    }

    pub fn hit_test_scrollbar(&self, x: f32, y: f32) -> Option<(bool, ScrollbarGeometry)> {
        let sb = self.scrollbar_geometry()?;
        if x >= self.viewport_w - 18.0 && x <= self.viewport_w {
            let on_thumb = y >= sb.thumb_y - 4.0 && y <= sb.thumb_y + sb.thumb_h + 4.0;
            Some((on_thumb, sb))
        } else {
            None
        }
    }

    pub fn scroll_from_scrollbar_y(&mut self, y: f32) {
        let Some(sb) = self.scrollbar_geometry() else {
            return;
        };
        let usable = (sb.track_h - sb.thumb_h).max(1.0);
        let thumb_top = (y - self.scrollbar_drag_offset - sb.track_y).clamp(0.0, usable);
        let frac = thumb_top / usable;
        let new_y = frac * self.max_scroll_y();
        self.set_scroll_immediate(self.scroll_x, new_y);
        self.touch_hud();
    }

    fn capture_anchor(&self, screen_x: f32, screen_y: f32) -> Option<(usize, f32, f32)> {
        if self.pages.is_empty() {
            return None;
        }
        let doc_x = self.scroll_x + screen_x;
        let doc_y = self.scroll_y + screen_y;
        let mut idx = self.pages.partition_point(|p| p.y + p.height < doc_y);
        if idx >= self.pages.len() {
            idx = self.pages.len() - 1;
        }
        let p = &self.pages[idx];
        let fx = (doc_x - p.x) / p.width.max(1.0);
        let fy = (doc_y - p.y) / p.height.max(1.0);
        Some((idx, fx, fy))
    }

    fn restore_anchor(&mut self, anchor: (usize, f32, f32), screen_x: f32, screen_y: f32) {
        let (idx, fx, fy) = anchor;
        if let Some(p) = self.pages.get(idx) {
            let doc_x = p.x + fx * p.width;
            let doc_y = p.y + fy * p.height;
            self.set_scroll_immediate(doc_x - screen_x, doc_y - screen_y);
        }
    }

    pub fn window_title(&self) -> String {
        if let Some(doc) = &self.doc {
            let page = self.current_page_index() + 1;
            let total = doc.page_count();
            let pct = (self.zoom * 100.0).round() as i32;
            format!("{} — {page}/{total} ({pct}%) — MiniPDF", doc.file_name())
        } else {
            "MiniPDF".to_string()
        }
    }
}
