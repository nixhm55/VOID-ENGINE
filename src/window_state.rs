//! Persistent desktop window size, position, and state (`window-state.json`).
//!
//! Writes atomically via temp file + `sync_all` + rename, debounced (~250 ms) on
//! resize/move events and flushed immediately on quit/close so even Force Quit
//! or crashes restore the exact last window geometry.

#![cfg(not(target_os = "android"))]

use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const MIN_WINDOW_WIDTH: f64 = 320.0;
const MIN_WINDOW_HEIGHT: f64 = 240.0;
const MAX_WINDOW_DIM: f64 = 16_384.0;
const DEBOUNCE_DURATION: Duration = Duration::from_millis(250);

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowState {
    pub(crate) x: Option<i32>,
    pub(crate) y: Option<i32>,
    pub(crate) width: Option<f64>,
    pub(crate) height: Option<f64>,
    #[serde(default)]
    pub(crate) maximized: bool,
    #[serde(default)]
    pub(crate) fullscreen: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DisplayRect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

fn sanitize_app_id(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "void-engine".to_string()
    } else {
        slug
    }
}

pub(crate) fn window_state_path(app_name: &str) -> PathBuf {
    let id = sanitize_app_id(app_name);
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join(id)
                .join("window-state.json");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = env::var_os("APPDATA").or_else(|| env::var_os("LOCALAPPDATA")) {
            return PathBuf::from(appdata).join(id).join("window-state.json");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join(id).join("window-state.json");
            }
        }
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join(id)
                .join("window-state.json");
        }
    }
    env::temp_dir().join(id).join("window-state.json")
}

impl WindowState {
    pub(crate) fn load_from(path: &Path) -> Option<Self> {
        let content = fs::read_to_string(path).ok()?;
        let parsed = serde_json::from_str::<WindowState>(&content).ok()?;
        Some(parsed.sanitized())
    }

    pub(crate) fn save_to(&self, path: &Path) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| "window-state path has no parent directory".to_string())?;
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        let json = serde_json::to_string_pretty(&self.sanitized())
            .map_err(|e| format!("Failed to serialize window state: {e}"))?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".window-state.json.tmp.{}.{seq}", std::process::id()));
        let write_res = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed to write {}: {err}", tmp.display()));
        }
        #[cfg(target_os = "windows")]
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Failed to commit {}: {e}", path.display())
        })
    }

    pub(crate) fn sanitized(&self) -> Self {
        let width = self
            .width
            .filter(|w| w.is_finite() && *w > 0.0)
            .map(|w| w.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_DIM));
        let height = self
            .height
            .filter(|h| h.is_finite() && *h > 0.0)
            .map(|h| h.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_DIM));
        Self {
            x: self.x,
            y: self.y,
            width,
            height,
            maximized: self.maximized,
            fullscreen: self.fullscreen,
        }
    }

    /// Clamps window dimensions and position safely to currently connected displays
    /// so the window never opens off-screen if an external monitor was unplugged.
    pub(crate) fn clamp_to_displays(&self, displays: &[DisplayRect]) -> Self {
        let mut out = self.sanitized();
        if displays.is_empty() {
            return out;
        }
        let primary = displays[0];
        let mut w = out.width.unwrap_or(1200.0).min(primary.width.max(320) as f64);
        let mut h = out.height.unwrap_or(780.0).min(primary.height.max(240) as f64);

        if let (Some(x), Some(y)) = (out.x, out.y) {
            // Check whether at least 64px of the window intersects any connected display.
            let win_r = x.saturating_add(w.round() as i32);
            let win_b = y.saturating_add(h.round() as i32);
            let visible = displays.iter().any(|d| {
                let d_r = d.x.saturating_add(d.width);
                let d_b = d.y.saturating_add(d.height);
                let overlap_w = win_r.min(d_r).saturating_sub(x.max(d.x));
                let overlap_h = win_b.min(d_b).saturating_sub(y.max(d.y));
                overlap_w >= 64 && overlap_h >= 64
            });
            if visible {
                // Keep exact coordinates if valid on any connected monitor.
                out.width = Some(out.width.unwrap_or(w));
                out.height = Some(out.height.unwrap_or(h));
                return out;
            }
            // Off-screen (e.g., monitor unplugged): clamp cleanly onto primary display.
            w = w.min(primary.width.max(320) as f64);
            h = h.min(primary.height.max(240) as f64);
            let max_x = primary.x.saturating_add((primary.width - w.round() as i32).max(0));
            let max_y = primary.y.saturating_add((primary.height - h.round() as i32).max(0));
            out.x = Some(x.clamp(primary.x, max_x));
            out.y = Some(y.clamp(primary.y, max_y));
            out.width = Some(w);
            out.height = Some(h);
        } else {
            out.width = Some(out.width.unwrap_or(w));
            out.height = Some(out.height.unwrap_or(h));
        }
        out
    }
}

pub(crate) struct WindowStateTracker {
    path: PathBuf,
    state: WindowState,
    dirty: bool,
    last_change: Instant,
}

impl WindowStateTracker {
    pub(crate) fn new(path: PathBuf, initial: WindowState) -> Self {
        Self {
            path,
            state: initial,
            dirty: false,
            last_change: Instant::now(),
        }
    }

    pub(crate) fn record_resize(
        &mut self,
        logical_width: f64,
        logical_height: f64,
        is_maximized: bool,
        is_fullscreen: bool,
    ) {
        self.state.maximized = is_maximized;
        self.state.fullscreen = is_fullscreen;
        if !is_maximized && !is_fullscreen {
            self.state.width = Some(logical_width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_DIM));
            self.state.height = Some(logical_height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_DIM));
        }
        self.mark_dirty();
    }

    pub(crate) fn record_move(&mut self, x: i32, y: i32, is_maximized: bool, is_fullscreen: bool) {
        self.state.maximized = is_maximized;
        self.state.fullscreen = is_fullscreen;
        if !is_maximized && !is_fullscreen {
            self.state.x = Some(x);
            self.state.y = Some(y);
        }
        self.mark_dirty();
    }

    pub(crate) fn record_fullscreen(&mut self, is_fullscreen: bool) {
        self.state.fullscreen = is_fullscreen;
        self.mark_dirty();
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.last_change = Instant::now();
    }

    pub(crate) fn flush_if_due(&mut self) {
        if self.dirty && self.last_change.elapsed() >= DEBOUNCE_DURATION {
            self.flush_now();
        }
    }

    pub(crate) fn flush_now(&mut self) {
        if !self.dirty {
            return;
        }
        if let Err(err) = self.state.save_to(&self.path) {
            eprintln!("[void] failed to save window state: {err}");
        }
        self.dirty = false;
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub(crate) fn next_flush_deadline(&self) -> Option<Instant> {
        self.dirty.then_some(self.last_change + DEBOUNCE_DURATION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_state_round_trips_atomically_and_leaves_no_temp_files() {
        let root = env::temp_dir().join(format!("void-winstate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let path = root.join("window-state.json");

        let state = WindowState {
            x: Some(180),
            y: Some(90),
            width: Some(1440.0),
            height: Some(920.0),
            maximized: false,
            fullscreen: false,
        };
        state.save_to(&path).expect("save window state");
        let loaded = WindowState::load_from(&path).expect("load window state");
        assert_eq!(loaded, state);

        let files: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, vec!["window-state.json".to_string()]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clamps_offscreen_window_to_primary_display_and_preserves_valid_secondary() {
        let displays = vec![
            DisplayRect { x: 0, y: 0, width: 1512, height: 982 },
            DisplayRect { x: 1512, y: 0, width: 2560, height: 1440 },
        ];

        // Valid secondary monitor placement stays untouched
        let on_secondary = WindowState {
            x: Some(1800),
            y: Some(120),
            width: Some(1280.0),
            height: Some(800.0),
            maximized: false,
            fullscreen: false,
        };
        assert_eq!(on_secondary.clamp_to_displays(&displays), on_secondary);

        // Unplugged monitor coordinate (e.g. x=3000 when only primary remains) clamps onto primary
        let only_primary = vec![displays[0]];
        let offscreen = WindowState {
            x: Some(3000),
            y: Some(1200),
            width: Some(1200.0),
            height: Some(800.0),
            maximized: false,
            fullscreen: false,
        };
        let clamped = offscreen.clamp_to_displays(&only_primary);
        assert_eq!(clamped.x, Some(312)); // 1512 - 1200
        assert_eq!(clamped.y, Some(182)); // 982 - 800
        assert_eq!(clamped.width, Some(1200.0));
        assert_eq!(clamped.height, Some(800.0));
    }

    #[test]
    fn sanitizes_invalid_dimensions_safely() {
        let bad = WindowState {
            x: Some(10),
            y: Some(20),
            width: Some(f64::NAN),
            height: Some(50.0),
            maximized: false,
            fullscreen: false,
        };
        let clean = bad.sanitized();
        assert_eq!(clean.width, None);
        assert_eq!(clean.height, Some(MIN_WINDOW_HEIGHT));
    }
}
