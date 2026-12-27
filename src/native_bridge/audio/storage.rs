use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
};

const MAX_LIBRARY_BYTES: usize = 64 * 1024 * 1024; // 64 MiB safety cap

static APP_ID: OnceLock<String> = OnceLock::new();
static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedAudioPrefs {
    pub(crate) atmos_engine: Option<String>,
    pub(crate) atmos_profile: Option<String>,
}

/// Sanitizes an app title or identifier into a safe filesystem directory slug
/// (e.g., `"VANTA Music"` -> `"vanta-music"`).
pub(crate) fn sanitize_app_id(raw: &str) -> String {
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

pub(crate) fn set_app_id(raw: &str) {
    let _ = APP_ID.set(sanitize_app_id(raw));
}

pub(crate) fn app_id() -> &'static str {
    APP_ID.get().map(String::as_str).unwrap_or("void-engine")
}

/// Persistent application data directory:
/// - macOS: `~/Library/Application Support/<app-id>`
/// - Windows: `%APPDATA%\<app-id>` (fallback `%LOCALAPPDATA%\<app-id>`)
/// - Linux: `$XDG_DATA_HOME/<app-id>` or `~/.local/share/<app-id>`
pub(crate) fn app_data_dir() -> PathBuf {
    app_data_dir_for(app_id())
}

pub(crate) fn app_data_dir_for(id: &str) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join(id);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = env::var_os("APPDATA").or_else(|| env::var_os("LOCALAPPDATA")) {
            return PathBuf::from(appdata).join(id);
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join(id);
            }
        }
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join(id);
        }
    }
    env::temp_dir().join(id)
}

/// Persistent application cache directory:
/// - macOS: `~/Library/Caches/<app-id>`
/// - Windows: `%LOCALAPPDATA%\<app-id>`
/// - Linux: `$XDG_CACHE_HOME/<app-id>` or `~/.cache/<app-id>`
pub(crate) fn app_cache_dir() -> PathBuf {
    app_cache_dir_for(app_id())
}

pub(crate) fn app_cache_dir_for(id: &str) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home).join("Library").join("Caches").join(id);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = env::var_os("LOCALAPPDATA").or_else(|| env::var_os("APPDATA")) {
            return PathBuf::from(local).join(id);
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = env::var_os("XDG_CACHE_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join(id);
            }
        }
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home).join(".cache").join(id);
        }
    }
    env::temp_dir().join(format!("{id}-cache"))
}

pub(crate) fn truehd_cache_dir() -> PathBuf {
    app_cache_dir().join("truehd-cache")
}

pub(crate) fn webview_data_dir() -> PathBuf {
    app_data_dir().join("webview-data")
}

fn library_file_path() -> PathBuf {
    app_data_dir().join("library.json")
}

fn audio_prefs_file_path() -> PathBuf {
    app_data_dir().join("audio-prefs.json")
}

pub(crate) fn bookmarks_file_path() -> PathBuf {
    app_data_dir().join("bookmarks.json")
}

/// Atomically writes `content` to `target` via temp file + fsync + rename so
/// crashes or abrupt quits never leave a truncated or corrupted JSON file.
pub(crate) fn atomic_write_string(target: &Path, content: &str) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "Target storage path has no parent directory.".to_string())?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create storage directory {}: {e}", parent.display()))?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data.json");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to write temp file {}: {err}", tmp_path.display()));
    }

    #[cfg(target_os = "windows")]
    {
        if target.exists() {
            let _ = fs::remove_file(target);
        }
    }

    fs::rename(&tmp_path, target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Failed to commit {}: {e}", target.display())
    })
}

pub(crate) fn save_library_to(target: &Path, json_str: &str) -> Result<(), String> {
    if json_str.len() > MAX_LIBRARY_BYTES {
        return Err("Library JSON exceeds the 64 MiB safety limit.".to_string());
    }
    atomic_write_string(target, json_str)
}

pub(crate) fn load_library_from(target: &Path) -> Option<String> {
    fs::read_to_string(target).ok()
}

pub(crate) fn save_library(json_str: &str) -> Result<(), String> {
    save_library_to(&library_file_path(), json_str)
}

pub(crate) fn load_library() -> Option<String> {
    load_library_from(&library_file_path())
}

pub(crate) fn save_audio_prefs_to(target: &Path, prefs: &PersistedAudioPrefs) -> Result<(), String> {
    let encoded = serde_json::to_string_pretty(prefs)
        .map_err(|e| format!("Failed to serialize audio prefs: {e}"))?;
    atomic_write_string(target, &encoded)
}

pub(crate) fn load_audio_prefs_from(target: &Path) -> PersistedAudioPrefs {
    fs::read_to_string(target)
        .ok()
        .and_then(|s| serde_json::from_str::<PersistedAudioPrefs>(&s).ok())
        .unwrap_or_default()
}

pub(crate) fn save_audio_prefs(atmos_engine: &str, atmos_profile: &str) {
    let prefs = PersistedAudioPrefs {
        atmos_engine: Some(atmos_engine.to_string()),
        atmos_profile: Some(atmos_profile.to_string()),
    };
    if let Err(err) = save_audio_prefs_to(&audio_prefs_file_path(), &prefs) {
        eprintln!("[void-audio] failed to save audio prefs: {err}");
    }
}

pub(crate) fn load_audio_prefs() -> PersistedAudioPrefs {
    load_audio_prefs_from(&audio_prefs_file_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_app_id_and_derives_stable_paths() {
        assert_eq!(sanitize_app_id("VANTA"), "vanta");
        assert_eq!(sanitize_app_id("  VANTA Music Player! "), "vanta-music-player");
        assert_eq!(sanitize_app_id("   "), "void-engine");

        let data = app_data_dir_for("vanta");
        let cache = app_cache_dir_for("vanta");
        assert!(data.ends_with("vanta"));
        assert!(cache.ends_with("vanta") || cache.ends_with("vanta-cache"));
    }

    #[test]
    fn atomic_save_and_load_library_round_trip_leaves_no_temp_files() {
        let root = env::temp_dir().join(format!("void-storage-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let lib_path = root.join("library.json");

        assert!(load_library_from(&lib_path).is_none());

        let payload_v1 = r#"{"tracks":[{"path":"/music/01.mka","title":"Come Together"}]}"#;
        save_library_to(&lib_path, payload_v1).expect("save v1");
        assert_eq!(load_library_from(&lib_path).as_deref(), Some(payload_v1));

        let payload_v2 = r#"{"tracks":[{"path":"/music/01.mka"},{"path":"/music/02.flac"}]}"#;
        save_library_to(&lib_path, payload_v2).expect("overwrite v2");
        assert_eq!(load_library_from(&lib_path).as_deref(), Some(payload_v2));

        // Ensure atomic rename left zero stray .tmp files behind
        let entries: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["library.json".to_string()]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn audio_prefs_persist_and_reload_cleanly() {
        let root = env::temp_dir().join(format!("void-prefs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let prefs_path = root.join("audio-prefs.json");

        assert_eq!(load_audio_prefs_from(&prefs_path), PersistedAudioPrefs::default());

        let saved = PersistedAudioPrefs {
            atmos_engine: Some("vanta".to_string()),
            atmos_profile: Some("cinema".to_string()),
        };
        save_audio_prefs_to(&prefs_path, &saved).expect("save prefs");
        assert_eq!(load_audio_prefs_from(&prefs_path), saved);

        let _ = fs::remove_dir_all(&root);
    }
}
