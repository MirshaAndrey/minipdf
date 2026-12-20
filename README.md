# MiniPDF

A minimalist, ultra-compact PDF viewer for **Windows 11** built with pure **Rust + Win32 GDI + `Windows.Data.Pdf`**.

Ships as a single standalone **~450 KB** executable — no installer, no browser runtimes (Electron / WebView2), and no external `.dll` dependencies.

---

## Features

- **Single portable `.exe` (~450 KB)** — powered by the built-in Windows 11 `Windows.Data.Pdf` engine with zero bundled third-party DLLs.
- **0% idle CPU usage** — the animation timer shuts down completely as soon as scrolling settles and the HUD fades out.
- **Low-footprint memory management**:
  - 24-bit `BGR` LRU page cache (`CreateDIBSection`, hard 8 MB cap);
  - viewport-clipped rendering (`SourceRect`) at high zoom levels;
  - automatic release of the off-screen window backbuffer and off-screen cached pages after 600 ms of idle time or on minimize;
  - lazy dynamic loading of `shell32.dll` (only on Drag & Drop) and `comdlg32.dll` (only on `Ctrl + O`).
- **Native Windows 11 feel**:
  - dark title bar (DWM) and distraction-free dark reading canvas without cluttered toolbars;
  - Per-Monitor V2 HiDPI awareness for crisp text at any display scale (100%–200%+);
  - smooth scrolling, cursor-anchored zooming, click-and-drag panning, custom overlay scrollbar, and auto-fading page/zoom HUD;
  - open PDFs via Drag & Drop, `Ctrl + O`, or command-line argument (`minipdf.exe file.pdf`).
- **Session persistence** — remembers the last opened page, scroll offset, zoom mode, rotation (up to 200 documents), and window bounds in `%LOCALAPPDATA%\minipdf\state.tsv` (falling back to `minipdf_state.tsv` next to the executable in portable mode).

---

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl + O` | Open a PDF file (or drag & drop a file onto the window) |
| `Mouse Wheel` / `↑` `↓` / `J` `K` | Smooth vertical scroll |
| `Shift + Wheel` | Horizontal scroll |
| `Space` / `PgDn` / `PgUp` | Scroll by screen (`Shift + Space` scrolls up) |
| `←` / `→` | Previous / next page |
| `Home` / `End` | First / last page |
| `Ctrl + Wheel` / `+` `-` | Zoom in / out (anchored to cursor) |
| `1` / `Ctrl + 1` | Fit to width (default) |
| `2` / `Ctrl + 2` | Fit entire page |
| `0` / `Ctrl + 0` | Actual size (100%) |
| `R` / `Shift + R` | Rotate 90° clockwise / counter-clockwise |
| `Left Click + Drag` | Pan document |
| `F11` | Borderless fullscreen mode |
| `H` / `F1` | Toggle keyboard shortcuts overlay |
| `Esc` | Exit fullscreen / close overlay |

---

## Architecture

The project has a single dependency in `Cargo.toml`: the official [`windows`](https://crates.io/crates/windows) crate.

```text
src/
├── main.rs        — Win32 window, message loop, input, DWM dark mode, lazy DLL loaders
├── pdf_engine.rs  — WinRT Windows.Data.Pdf wrapper on a dedicated MTA worker thread
├── renderer.rs    — Win32 GDI + CreateDIBSection renderer (double buffering, HUD, scrollbar)
├── cache.rs       — bounded 24-bit BGR LRU page cache with idle eviction
├── viewer.rs      — continuous page layout, smooth scroll physics, cursor-anchored zoom
└── state.rs       — zero-dependency TSV persistence for reading progress and window bounds
```

---

## Requirements & Usage

### Prebuilt binary
A ready-to-run standalone executable is included at [`dist/minipdf.exe`](dist/minipdf.exe) (~450 KB, Windows 10/11 x64, no external DLLs required).

### Requirements (building from source)
- **Windows 10 / Windows 11** (x64)
- **Rust** (`stable-x86_64-pc-windows-gnu` or `stable-x86_64-pc-windows-msvc`)

### Build from source
```powershell
git clone https://github.com/<username>/minipdf.git
cd minipdf
cargo build --release
```

The standalone executable will be generated at:
```text
target\release\minipdf.exe
```

### Command-line usage
```powershell
.\minipdf.exe "C:\path\to\document.pdf"
```
You can also associate `minipdf.exe` as the default `.pdf` handler via **Open with** in Windows 11.
