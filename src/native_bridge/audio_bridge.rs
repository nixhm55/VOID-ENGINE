use super::{
    audio::{
        bookmarks,
        dsp::EqBandSpec,
        metadata,
        native_atmos::{
            detect_native_atmos_support, sanitize_atmos_engine_preference, AtmosEnginePreference,
        },
        sidecar::{preload_truehd_background, AtmosRenderMode, CavernSupervisor},
        spatial_brir::AtmosSpatialProfile,
        storage,
        AudioEngine, EngineCommand,
    },
    UserEvent,
};
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf, sync::OnceLock};
use tao::event_loop::EventLoopProxy;

static ALLOWED_HOST: OnceLock<Option<String>> = OnceLock::new();

pub(crate) fn set_allowed_host(host: Option<String>) {
    let _ = ALLOWED_HOST.set(host.map(|h| h.to_ascii_lowercase()));
}

pub(crate) fn set_app_id(app_name: &str) {
    storage::set_app_id(app_name);
}

#[cfg(feature = "max")]
pub(crate) fn webview_data_dir() -> PathBuf {
    storage::webview_data_dir()
}

pub(crate) fn set_dolby_atmos_enabled(enabled: bool) {
    CavernSupervisor::set_enabled(enabled);
}

pub(crate) fn is_atmos_supported() -> bool {
    CavernSupervisor::is_supported()
}

pub(crate) fn is_native_atmos_supported() -> bool {
    detect_native_atmos_support()
}

pub(crate) fn shutdown() {
    AudioEngine::global().shutdown();
}

pub(crate) fn supported_audio_extensions() -> &'static [&'static str] {
    metadata::SUPPORTED_AUDIO_EXTENSIONS
}

pub(crate) fn restore_bookmarks() {
    bookmarks::restore_all_bookmarks();
}

pub(crate) fn expand_dropped_audio_paths(paths: &[std::path::PathBuf]) -> Vec<String> {
    let raw_strs: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    bookmarks::record_bookmarks_for_paths(&raw_strs);
    let expanded = metadata::collect_audio_paths(paths);
    bookmarks::record_bookmarks_for_paths(&expanded);
    expanded
}

fn verify_origin(origin: &str) -> Result<(), (String, &'static str)> {
    let Some(expected) = ALLOWED_HOST.get().and_then(|o| o.as_deref()) else {
        // Local void:// or localhost mode (no remote host pinned)
        return Ok(());
    };
    let parsed = origin
        .parse::<wry::http::Uri>()
        .map_err(|_| ("Invalid origin for native audio.".to_string(), "SecurityError"))?;
    let host = parsed
        .host()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if host == expected || host == "localhost" || host == "127.0.0.1" {
        Ok(())
    } else {
        Err((
            "Native audio access is restricted to the configured app origin.".to_string(),
            "SecurityError",
        ))
    }
}

pub(crate) fn handle(
    origin: &str,
    method: &str,
    args: &Value,
    proxy: &EventLoopProxy<UserEvent>,
) -> Result<Value, (String, &'static str)> {
    verify_origin(origin)?;
    let engine = AudioEngine::global();

    match method {
        "audio.play" => {
            let source = args
                .get("source")
                .or_else(|| args.get("url"))
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        "audio.play requires a non-empty 'source' URL or file path.".to_string(),
                        "TypeError",
                    )
                })?
                .to_string();

            let mut headers = HashMap::new();
            if let Some(obj) = args.get("headers").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(val) = v.as_str() {
                        headers.insert(k.clone(), val.to_string());
                    }
                }
            }
            let track_id = args
                .get("trackId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let start_sec = args
                .get("startSec")
                .or_else(|| args.get("positionSec"))
                .or_else(|| args.get("position"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(0.0);

            engine
                .send(EngineCommand::Play {
                    origin: origin.to_string(),
                    source,
                    track_id,
                    headers,
                    start_sec,
                    proxy: proxy.clone(),
                    track_generation: 0,
                })
                .map_err(|e| (e, "InvalidStateError"))?;

            Ok(json!({ "ok": true }))
        }
        "audio.pause" => {
            engine
                .send(EngineCommand::Pause)
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.resume" => {
            engine
                .send(EngineCommand::Resume)
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.stop" => {
            engine
                .send(EngineCommand::Stop)
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.seek" => {
            let sec = args
                .get("positionSec")
                .or_else(|| args.get("seconds"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or_else(|| {
                    (
                        "audio.seek requires a non-negative finite 'positionSec'.".to_string(),
                        "TypeError",
                    )
                })?;
            engine
                .send(EngineCommand::Seek(sec))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.setVolume" => {
            let vol = args
                .get("volume")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    (
                        "audio.setVolume requires a numeric 'volume' (0.0 to 1.0).".to_string(),
                        "TypeError",
                    )
                })?;
            engine
                .send(EngineCommand::SetVolume(vol as f32))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.setEq" => {
            let bands_val = args
                .get("bands")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let bands: Vec<EqBandSpec> = serde_json::from_value(bands_val).map_err(|e| {
                (
                    format!("Invalid EQ bands payload: {e}"),
                    "TypeError",
                )
            })?;
            engine
                .send(EngineCommand::SetEq(bands))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.setLoudnessNorm" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let target_lufs = args
                .get("targetLufs")
                .and_then(Value::as_f64)
                .unwrap_or(-14.0) as f32;
            engine
                .send(EngineCommand::SetLoudnessNorm {
                    enabled,
                    target_lufs,
                })
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.setLimiter" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            engine
                .send(EngineCommand::SetLimiter(enabled))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.setAtmosMode" => {
            if !is_atmos_supported() {
                return Err((
                    "Dolby Atmos is not enabled in this build (void.json dolby_atmos is false).".to_string(),
                    "NotSupportedError",
                ));
            }
            let mode_str = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("binaural");
            let mode = AtmosRenderMode::from_str(mode_str);
            engine
                .send(EngineCommand::SetAtmosMode(mode))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true, "mode": mode.as_str() }))
        }
        "audio.setAtmosEngine" => {
            let engine_str = args
                .get("engine")
                .and_then(Value::as_str)
                .unwrap_or("vanta");
            let requested = AtmosEnginePreference::from_str(engine_str);
            let native_supported = is_native_atmos_supported();
            let effective = sanitize_atmos_engine_preference(requested, native_supported);
            engine
                .send(EngineCommand::SetAtmosEngine(effective))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({
                "ok": true,
                "atmosEngine": effective.as_str(),
                "nativeAtmosSupported": native_supported,
            }))
        }
        "audio.setAtmosProfile" => {
            let profile_str = args
                .get("profile")
                .and_then(Value::as_str)
                .unwrap_or("studio");
            let profile = AtmosSpatialProfile::from_str(profile_str);
            engine
                .send(EngineCommand::SetAtmosProfile(profile))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({
                "ok": true,
                "atmosProfile": profile.as_str(),
            }))
        }
        "audio.setBitPerfect" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            engine
                .send(EngineCommand::SetBitPerfect(enabled))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.listOutputDevices" => {
            let devices = engine.list_output_devices();
            serde_json::to_value(devices)
                .map_err(|e| (format!("Failed to serialize devices: {e}"), "OperationError"))
        }
        "audio.selectOutputDevice" => {
            let device_id = args
                .get("deviceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "default")
                .map(ToOwned::to_owned);
            engine
                .send(EngineCommand::SelectOutputDevice(device_id))
                .map_err(|e| (e, "InvalidStateError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.probeMetadata" => {
            let source = args
                .get("source")
                .or_else(|| args.get("url"))
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        "audio.probeMetadata requires a 'source' URL or path.".to_string(),
                        "TypeError",
                    )
                })?;
            let mut headers = HashMap::new();
            if let Some(obj) = args.get("headers").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(val) = v.as_str() {
                        headers.insert(k.clone(), val.to_string());
                    }
                }
            }
            let meta = metadata::probe_metadata(source, headers)
                .map_err(|e| (format!("Metadata probe failed: {e}"), "OperationError"))?;
            serde_json::to_value(meta)
                .map_err(|e| (format!("Failed to serialize metadata: {e}"), "OperationError"))
        }
        "audio.pickFiles" => {
            let multiple = args
                .get("multiple")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let directories = args
                .get("directories")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (tx, rx) = std::sync::mpsc::channel();
            proxy
                .send_event(UserEvent::PickAudioFiles {
                    multiple,
                    directories,
                    response: tx,
                })
                .map_err(|_| (
                    "Could not open the native file picker.".to_string(),
                    "InvalidStateError",
                ))?;
            let raw_paths = match rx.recv_timeout(std::time::Duration::from_secs(300)) {
                Ok(paths) => paths,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Vec::new(),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err((
                        "Timed out waiting for the native file picker.".to_string(),
                        "AbortError",
                    ));
                }
            };
            let raw_strs: Vec<String> = raw_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            bookmarks::record_bookmarks_for_paths(&raw_strs);
            let expanded = metadata::collect_audio_paths(&raw_paths);
            bookmarks::record_bookmarks_for_paths(&expanded);
            Ok(Value::Array(
                expanded.into_iter().map(Value::String).collect(),
            ))
        }
        "audio.grantFolderAccess" => {
            let suggested_dir = args
                .get("suggestedDir")
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let (tx, rx) = std::sync::mpsc::channel();
            proxy
                .send_event(UserEvent::GrantAudioFolderAccess {
                    suggested_dir,
                    response: tx,
                })
                .map_err(|_| (
                    "Could not open the native folder access picker.".to_string(),
                    "InvalidStateError",
                ))?;
            match rx.recv_timeout(std::time::Duration::from_secs(300)) {
                Ok(Some(path)) => {
                    bookmarks::record_bookmark(std::path::Path::new(&path));
                    Ok(json!({ "granted": true, "path": path }))
                }
                Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    Ok(json!({ "granted": false, "path": null }))
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err((
                    "Timed out waiting for folder access selection.".to_string(),
                    "AbortError",
                )),
            }
        }
        "audio.preloadTrack" => {
            let source = args
                .get("source")
                .or_else(|| args.get("path"))
                .or_else(|| args.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !source.is_empty() && !source.starts_with("http://") && !source.starts_with("https://") {
                bookmarks::ensure_access_for_path(std::path::Path::new(source));
            }
            let queued = preload_truehd_background(source);
            Ok(json!({ "ok": true, "queued": queued }))
        }
        "audio.saveLibrary" => {
            let json_str = args
                .get("json")
                .or_else(|| args.get("data"))
                .and_then(Value::as_str)
                .ok_or_else(|| (
                    "audio.saveLibrary requires a JSON string argument.".to_string(),
                    "TypeError",
                ))?;
            storage::save_library(json_str).map_err(|e| (e, "OperationError"))?;
            Ok(json!({ "ok": true }))
        }
        "audio.loadLibrary" => {
            match storage::load_library() {
                Some(content) => Ok(Value::String(content)),
                None => Ok(Value::Null),
            }
        }
        "audio.getState" => {
            let snap = engine.snapshot();
            serde_json::to_value(snap)
                .map_err(|e| (format!("Failed to serialize engine state: {e}"), "OperationError"))
        }
        _ => Err((
            format!("Unknown audio IPC method: {method}"),
            "NotSupportedError",
        )),
    }
}
