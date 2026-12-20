use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoomMode {
    FitWidth,
    FitPage,
    Custom,
}

impl ZoomMode {
    fn as_str(self) -> &'static str {
        match self {
            ZoomMode::FitWidth => "fit_width",
            ZoomMode::FitPage => "fit_page",
            ZoomMode::Custom => "custom",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "fit_page" => ZoomMode::FitPage,
            "custom" => ZoomMode::Custom,
            _ => ZoomMode::FitWidth,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DocViewState {
    pub page: usize,
    pub page_offset_frac: f32,
    pub zoom_mode: ZoomMode,
    pub zoom: f32,
    pub rotation: i32,
    pub last_opened: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

pub struct AppStateStore {
    path: PathBuf,
    pub window: Option<WindowBounds>,
    docs: HashMap<String, DocViewState>,
    counter: u64,
}

const MAX_SAVED_DOCS: usize = 200;

impl AppStateStore {
    pub fn load() -> Self {
        let path = state_file_path();
        let mut store = Self {
            path,
            window: None,
            docs: HashMap::new(),
            counter: 1,
        };
        if let Ok(content) = fs::read_to_string(&store.path) {
            for line in content.lines() {
                let parts: Vec<&str> = line.split('\t').collect();
                if parts.is_empty() {
                    continue;
                }
                match parts[0] {
                    "WIN" if parts.len() >= 6 => {
                        if let (Ok(x), Ok(y), Ok(w), Ok(h), Ok(m)) = (
                            parts[1].parse::<i32>(),
                            parts[2].parse::<i32>(),
                            parts[3].parse::<i32>(),
                            parts[4].parse::<i32>(),
                            parts[5].parse::<u8>(),
                        ) {
                            if w >= 320 && h >= 240 {
                                store.window = Some(WindowBounds {
                                    x,
                                    y,
                                    width: w,
                                    height: h,
                                    maximized: m != 0,
                                });
                            }
                        }
                    }
                    "DOC" if parts.len() >= 8 => {
                        let key = unescape_field(parts[1]);
                        if let (Ok(page), Ok(frac), Ok(zoom), Ok(rot), Ok(ts)) = (
                            parts[2].parse::<usize>(),
                            parts[3].parse::<f32>(),
                            parts[5].parse::<f32>(),
                            parts[6].parse::<i32>(),
                            parts[7].parse::<u64>(),
                        ) {
                            store.counter = store.counter.max(ts + 1);
                            store.docs.insert(
                                key,
                                DocViewState {
                                    page,
                                    page_offset_frac: frac.clamp(0.0, 1.0),
                                    zoom_mode: ZoomMode::from_str(parts[4]),
                                    zoom: zoom.clamp(0.1, 8.0),
                                    rotation: rot & 3,
                                    last_opened: ts,
                                },
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        store
    }

    pub fn get_doc(&self, path: &Path) -> Option<DocViewState> {
        let key = normalize_key(path);
        self.docs.get(&key).cloned()
    }

    pub fn set_doc(&mut self, path: &Path, mut state: DocViewState) {
        self.counter += 1;
        state.last_opened = self.counter;
        let key = normalize_key(path);
        self.docs.insert(key, state);

        if self.docs.len() > MAX_SAVED_DOCS {
            let mut entries: Vec<(String, u64)> = self
                .docs
                .iter()
                .map(|(k, v)| (k.clone(), v.last_opened))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let remove_count = entries.len().saturating_sub(MAX_SAVED_DOCS);
            for (k, _) in entries.into_iter().take(remove_count) {
                self.docs.remove(&k);
            }
        }
    }

    pub fn save(&self) {
        let mut out = String::with_capacity(4096);
        if let Some(w) = self.window {
            out.push_str(&format!(
                "WIN\t{}\t{}\t{}\t{}\t{}\n",
                w.x,
                w.y,
                w.width,
                w.height,
                if w.maximized { 1 } else { 0 }
            ));
        }
        let mut entries: Vec<(&String, &DocViewState)> = self.docs.iter().collect();
        entries.sort_by_key(|(_, v)| std::cmp::Reverse(v.last_opened));
        for (key, v) in entries {
            out.push_str(&format!(
                "DOC\t{}\t{}\t{:.5}\t{}\t{:.4}\t{}\t{}\n",
                escape_field(key),
                v.page,
                v.page_offset_frac,
                v.zoom_mode.as_str(),
                v.zoom,
                v.rotation & 3,
                v.last_opened
            ));
        }
        if !write_atomic(&self.path, &out) {
            if let Some(fb) = fallback_state_path() {
                let _ = write_atomic(&fb, &out);
            }
        }
    }
}

fn write_atomic(path: &Path, content: &str) -> bool {
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let tmp = path.with_extension("tsv.tmp");
    if fs::write(&tmp, content).is_err() {
        return false;
    }
    fs::rename(&tmp, path).is_ok()
}

fn fallback_state_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("minipdf_state.tsv")))
}

fn state_file_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let primary = PathBuf::from(local).join("minipdf").join("state.tsv");
        if primary.exists() {
            return primary;
        }
        if let Some(fb) = fallback_state_path() {
            if fb.exists() {
                return fb;
            }
        }
        primary
    } else {
        fallback_state_path().unwrap_or_else(|| PathBuf::from("minipdf_state.tsv"))
    }
}

fn normalize_key(path: &Path) -> String {
    let s = path.to_string_lossy().to_lowercase();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn escape_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "")
}

fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}
