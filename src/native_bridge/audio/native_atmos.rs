#[cfg(all(feature = "max", target_os = "macos", target_arch = "aarch64"))]
use std::{
    ffi::{c_char, c_void, CString},
    sync::OnceLock,
};

#[cfg(all(feature = "max", target_os = "windows"))]
use std::ffi::c_void;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AtmosEnginePreference {
    Vanta,
    Native,
}

impl AtmosEnginePreference {
    pub(crate) fn from_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "native" | "apple" | "avfoundation" | "windows" | "spatial" => Self::Native,
            _ => Self::Vanta,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Vanta => "vanta",
            Self::Native => "native",
        }
    }
}

#[cfg(all(feature = "max", target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn void_macos_atmos_is_supported() -> bool;
    fn void_macos_atmos_create() -> *mut c_void;
    fn void_macos_atmos_destroy(handle: *mut c_void);
    fn void_macos_atmos_open(
        handle: *mut c_void,
        path_utf8: *const c_char,
        out_duration_sec: *mut f64,
    ) -> bool;
    fn void_macos_atmos_play(handle: *mut c_void);
    fn void_macos_atmos_pause(handle: *mut c_void);
    fn void_macos_atmos_stop(handle: *mut c_void);
    fn void_macos_atmos_seek(handle: *mut c_void, seconds: f64) -> bool;
    fn void_macos_atmos_set_volume(handle: *mut c_void, volume: f32);
    fn void_macos_atmos_position_sec(handle: *mut c_void) -> f64;
    fn void_macos_atmos_duration_sec(handle: *mut c_void) -> f64;
    fn void_macos_atmos_is_playing(handle: *mut c_void) -> bool;
    fn void_macos_atmos_has_ended(handle: *mut c_void) -> bool;

    fn void_macos_atmos_714_create(sample_rate: u32) -> *mut c_void;
    fn void_macos_atmos_714_destroy(handle: *mut c_void);
    fn void_macos_atmos_714_start(handle: *mut c_void);
    fn void_macos_atmos_714_pause(handle: *mut c_void);
    fn void_macos_atmos_714_flush(handle: *mut c_void);
    fn void_macos_atmos_714_set_volume(handle: *mut c_void, volume: f32);
    fn void_macos_atmos_714_is_ready_for_more(handle: *mut c_void) -> bool;
    fn void_macos_atmos_714_has_failed(handle: *mut c_void) -> bool;
    fn void_macos_atmos_714_enqueue(
        handle: *mut c_void,
        interleaved_12ch: *const f32,
        frame_count: u32,
    ) -> bool;
}

#[cfg(all(feature = "max", target_os = "windows"))]
unsafe extern "C" {
    fn void_windows_atmos_is_supported() -> bool;
    fn void_windows_atmos_714_create(sample_rate: u32) -> *mut c_void;
    fn void_windows_atmos_714_destroy(handle: *mut c_void);
    fn void_windows_atmos_714_start(handle: *mut c_void) -> bool;
    fn void_windows_atmos_714_pause(handle: *mut c_void);
    fn void_windows_atmos_714_flush(handle: *mut c_void);
    fn void_windows_atmos_714_set_volume(handle: *mut c_void, volume: f32);
    fn void_windows_atmos_714_is_ready_for_more(handle: *mut c_void) -> bool;
    fn void_windows_atmos_714_has_failed(handle: *mut c_void) -> bool;
    fn void_windows_atmos_714_enqueue(
        handle: *mut c_void,
        interleaved_12ch: *const f32,
        frame_count: u32,
    ) -> bool;
}

/// Real runtime hardware & OS capability check for native OS Spatial Audio / Dolby Atmos:
/// - macOS Apple Silicon (`aarch64` + `max`): macOS 12+ AVFoundation Spatial Audio.
/// - Windows (`max`): WASAPI `ISpatialAudioClient` with height channels active
///   (Dolby Atmos for Headphones, DTS Headphone:X, or Windows Sonic).
/// - Intel Macs (`x86_64`), Linux, Android, or `lite` builds: always `false`.
pub(crate) fn detect_native_atmos_support() -> bool {
    #[cfg(all(feature = "max", target_os = "macos", target_arch = "aarch64"))]
    {
        static CACHED: OnceLock<bool> = OnceLock::new();
        *CACHED.get_or_init(|| unsafe { void_macos_atmos_is_supported() })
    }
    #[cfg(all(feature = "max", target_os = "windows"))]
    {
        unsafe { void_windows_atmos_is_supported() }
    }
    #[cfg(not(any(
        all(feature = "max", target_os = "macos", target_arch = "aarch64"),
        all(feature = "max", target_os = "windows")
    )))]
    {
        false
    }
}

/// Returns `true` strictly for direct macOS `AVPlayer`-compatible Dolby Atmos
/// containers (`.m4a` / `.mp4` E-AC-3 JOC). Blu-ray TrueHD Atmos (`.mka`, `.mkv`,
/// `.thd`, `.mlp`) and raw `.ec3`/`.eac3` return `false` so they stream via
/// Cavern 12-channel `7.1.4` into `NativeAtmos714Sink` (when Native is enabled)
/// or VANTA Studio BRIR.
pub(crate) fn is_avfoundation_compatible_atmos(source: &str, is_truehd: bool) -> bool {
    if is_truehd {
        return false;
    }
    let ext = source
        .split(['?', '#'])
        .next()
        .and_then(|s| s.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()));
    matches!(ext.as_deref(), Some("m4a" | "mp4"))
}

/// Resolves the sanitized user preference given real hardware/OS capability.
pub(crate) fn sanitize_atmos_engine_preference(
    requested: AtmosEnginePreference,
    native_supported: bool,
) -> AtmosEnginePreference {
    if requested == AtmosEnginePreference::Native && native_supported {
        AtmosEnginePreference::Native
    } else {
        AtmosEnginePreference::Vanta
    }
}

/// Determines which Atmos engine should actively play a track.
/// When Native Spatial Audio is enabled and supported on macOS Apple Silicon or
/// Windows, ALL Atmos formats (including Blu-ray TrueHD `.mka`/`.mkv`/`.thd`/`.mlp`)
/// are eligible for Native playback (`.m4a`/`.mp4` via `AVPlayer` on macOS, and
/// TrueHD/Windows Atmos via 12-channel `7.1.4` `NativeAtmos714Sink`).
pub(crate) fn resolve_effective_atmos_engine(
    pref: AtmosEnginePreference,
    native_supported: bool,
    is_atmos: bool,
    _source: &str,
    _is_truehd: bool,
) -> Option<AtmosEnginePreference> {
    if !is_atmos {
        return None;
    }
    if pref == AtmosEnginePreference::Native && native_supported {
        Some(AtmosEnginePreference::Native)
    } else {
        Some(AtmosEnginePreference::Vanta)
    }
}

// ============================================================================
// Direct AVPlayer Native Atmos Player (macOS Apple Silicon .m4a/.mp4 E-AC-3 JOC)
// ============================================================================

#[cfg(all(feature = "max", target_os = "macos", target_arch = "aarch64"))]
pub(crate) struct NativeAtmosPlayer {
    handle: *mut c_void,
}

#[cfg(all(feature = "max", target_os = "macos", target_arch = "aarch64"))]
unsafe impl Send for NativeAtmosPlayer {}

#[cfg(all(feature = "max", target_os = "macos", target_arch = "aarch64"))]
impl NativeAtmosPlayer {
    pub(crate) fn new() -> Option<Self> {
        if !detect_native_atmos_support() {
            return None;
        }
        let handle = unsafe { void_macos_atmos_create() };
        if handle.is_null() {
            None
        } else {
            Some(Self { handle })
        }
    }

    pub(crate) fn open(&mut self, path: &str) -> Result<Option<f64>, String> {
        let c_path = CString::new(path).map_err(|_| "Invalid NUL byte in audio path".to_string())?;
        let mut duration = -1.0f64;
        let ok = unsafe { void_macos_atmos_open(self.handle, c_path.as_ptr(), &mut duration) };
        if !ok {
            return Err("AVFoundation could not open Dolby Atmos stream".to_string());
        }
        Ok((duration.is_finite() && duration > 0.0).then_some(duration))
    }

    pub(crate) fn play(&mut self) {
        unsafe { void_macos_atmos_play(self.handle) };
    }

    pub(crate) fn pause(&mut self) {
        unsafe { void_macos_atmos_pause(self.handle) };
    }

    pub(crate) fn stop(&mut self) {
        unsafe { void_macos_atmos_stop(self.handle) };
    }

    pub(crate) fn seek(&mut self, seconds: f64) -> bool {
        unsafe { void_macos_atmos_seek(self.handle, seconds.max(0.0)) }
    }

    pub(crate) fn set_volume(&mut self, volume: f32) {
        unsafe { void_macos_atmos_set_volume(self.handle, volume.clamp(0.0, 1.0)) };
    }

    pub(crate) fn position_sec(&self) -> f64 {
        unsafe { void_macos_atmos_position_sec(self.handle) }
    }

    #[allow(dead_code)]
    pub(crate) fn duration_sec(&self) -> Option<f64> {
        let d = unsafe { void_macos_atmos_duration_sec(self.handle) };
        (d.is_finite() && d > 0.0).then_some(d)
    }

    #[allow(dead_code)]
    pub(crate) fn is_playing(&self) -> bool {
        unsafe { void_macos_atmos_is_playing(self.handle) }
    }

    pub(crate) fn has_ended(&self) -> bool {
        unsafe { void_macos_atmos_has_ended(self.handle) }
    }
}

#[cfg(all(feature = "max", target_os = "macos", target_arch = "aarch64"))]
impl Drop for NativeAtmosPlayer {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { void_macos_atmos_destroy(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(not(all(feature = "max", target_os = "macos", target_arch = "aarch64")))]
pub(crate) struct NativeAtmosPlayer;

#[cfg(not(all(feature = "max", target_os = "macos", target_arch = "aarch64")))]
impl NativeAtmosPlayer {
    pub(crate) fn new() -> Option<Self> {
        None
    }

    pub(crate) fn open(&mut self, _path: &str) -> Result<Option<f64>, String> {
        Err("Native AVPlayer Dolby Atmos is not supported on this platform".to_string())
    }

    pub(crate) fn play(&mut self) {}
    pub(crate) fn pause(&mut self) {}
    pub(crate) fn stop(&mut self) {}
    pub(crate) fn seek(&mut self, _seconds: f64) -> bool {
        false
    }
    pub(crate) fn set_volume(&mut self, _volume: f32) {}
    pub(crate) fn position_sec(&self) -> f64 {
        0.0
    }
    #[allow(dead_code)]
    pub(crate) fn duration_sec(&self) -> Option<f64> {
        None
    }
    #[allow(dead_code)]
    pub(crate) fn is_playing(&self) -> bool {
        false
    }
    pub(crate) fn has_ended(&self) -> bool {
        false
    }
}

// ============================================================================
// Native 7.1.4 LPCM Spatial Sink
// - macOS Apple Silicon: AVSampleBufferAudioRenderer (kAudioChannelLayoutTag_Atmos_7_1_4)
// - Windows: WASAPI ISpatialAudioClient / ISpatialAudioObjectRenderStream
// - Intel Mac / Linux / Android / lite: safe no-op stub (returns None)
// ============================================================================

#[cfg(any(
    all(feature = "max", target_os = "macos", target_arch = "aarch64"),
    all(feature = "max", target_os = "windows")
))]
pub(crate) struct NativeAtmos714Sink {
    handle: *mut c_void,
    pub(crate) sample_rate: u32,
}

#[cfg(any(
    all(feature = "max", target_os = "macos", target_arch = "aarch64"),
    all(feature = "max", target_os = "windows")
))]
unsafe impl Send for NativeAtmos714Sink {}

#[cfg(any(
    all(feature = "max", target_os = "macos", target_arch = "aarch64"),
    all(feature = "max", target_os = "windows")
))]
impl NativeAtmos714Sink {
    pub(crate) fn new(sample_rate: u32) -> Option<Self> {
        if !detect_native_atmos_support() {
            return None;
        }
        #[cfg(target_os = "macos")]
        let handle = unsafe { void_macos_atmos_714_create(sample_rate) };
        #[cfg(target_os = "windows")]
        let handle = unsafe { void_windows_atmos_714_create(sample_rate) };

        if handle.is_null() {
            None
        } else {
            Some(Self {
                handle,
                sample_rate,
            })
        }
    }

    pub(crate) fn start(&mut self) {
        #[cfg(target_os = "macos")]
        unsafe {
            void_macos_atmos_714_start(self.handle)
        };
        #[cfg(target_os = "windows")]
        let _ = unsafe { void_windows_atmos_714_start(self.handle) };
    }

    pub(crate) fn pause(&mut self) {
        #[cfg(target_os = "macos")]
        unsafe {
            void_macos_atmos_714_pause(self.handle)
        };
        #[cfg(target_os = "windows")]
        unsafe {
            void_windows_atmos_714_pause(self.handle)
        };
    }

    pub(crate) fn flush(&mut self) {
        #[cfg(target_os = "macos")]
        unsafe {
            void_macos_atmos_714_flush(self.handle)
        };
        #[cfg(target_os = "windows")]
        unsafe {
            void_windows_atmos_714_flush(self.handle)
        };
    }

    pub(crate) fn set_volume(&mut self, volume: f32) {
        let v = volume.clamp(0.0, 1.0);
        #[cfg(target_os = "macos")]
        unsafe {
            void_macos_atmos_714_set_volume(self.handle, v)
        };
        #[cfg(target_os = "windows")]
        unsafe {
            void_windows_atmos_714_set_volume(self.handle, v)
        };
    }

    pub(crate) fn is_ready_for_more(&self) -> bool {
        #[cfg(target_os = "macos")]
        unsafe {
            void_macos_atmos_714_is_ready_for_more(self.handle)
        }
        #[cfg(target_os = "windows")]
        unsafe {
            void_windows_atmos_714_is_ready_for_more(self.handle)
        }
    }

    pub(crate) fn has_failed(&self) -> bool {
        #[cfg(target_os = "macos")]
        unsafe {
            void_macos_atmos_714_has_failed(self.handle)
        }
        #[cfg(target_os = "windows")]
        unsafe {
            void_windows_atmos_714_has_failed(self.handle)
        }
    }

    pub(crate) fn enqueue(&mut self, interleaved_12ch: &[f32]) -> bool {
        let frames = interleaved_12ch.len() / 12;
        if frames == 0 {
            return true;
        }
        #[cfg(target_os = "macos")]
        unsafe {
            void_macos_atmos_714_enqueue(self.handle, interleaved_12ch.as_ptr(), frames as u32)
        }
        #[cfg(target_os = "windows")]
        unsafe {
            void_windows_atmos_714_enqueue(self.handle, interleaved_12ch.as_ptr(), frames as u32)
        }
    }
}

#[cfg(any(
    all(feature = "max", target_os = "macos", target_arch = "aarch64"),
    all(feature = "max", target_os = "windows")
))]
impl Drop for NativeAtmos714Sink {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            #[cfg(target_os = "macos")]
            unsafe {
                void_macos_atmos_714_destroy(self.handle)
            };
            #[cfg(target_os = "windows")]
            unsafe {
                void_windows_atmos_714_destroy(self.handle)
            };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(not(any(
    all(feature = "max", target_os = "macos", target_arch = "aarch64"),
    all(feature = "max", target_os = "windows")
)))]
pub(crate) struct NativeAtmos714Sink {
    pub(crate) sample_rate: u32,
}

#[cfg(not(any(
    all(feature = "max", target_os = "macos", target_arch = "aarch64"),
    all(feature = "max", target_os = "windows")
)))]
impl NativeAtmos714Sink {
    pub(crate) fn new(_sample_rate: u32) -> Option<Self> {
        None
    }
    pub(crate) fn start(&mut self) {}
    pub(crate) fn pause(&mut self) {}
    pub(crate) fn flush(&mut self) {}
    pub(crate) fn set_volume(&mut self, _volume: f32) {}
    pub(crate) fn is_ready_for_more(&self) -> bool {
        false
    }
    pub(crate) fn has_failed(&self) -> bool {
        true
    }
    pub(crate) fn enqueue(&mut self, _interleaved_12ch: &[f32]) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_atmos_engine_preference_and_capability_gating() {
        assert_eq!(AtmosEnginePreference::from_str("native"), AtmosEnginePreference::Native);
        assert_eq!(AtmosEnginePreference::from_str("vanta"), AtmosEnginePreference::Vanta);
        assert_eq!(AtmosEnginePreference::from_str("invalid"), AtmosEnginePreference::Vanta);

        // When native support is false, requesting "native" safely stays "vanta"
        assert_eq!(
            sanitize_atmos_engine_preference(AtmosEnginePreference::Native, false),
            AtmosEnginePreference::Vanta
        );
        assert_eq!(
            sanitize_atmos_engine_preference(AtmosEnginePreference::Native, true),
            AtmosEnginePreference::Native
        );

        // On non-macOS-arm64/non-Windows or non-max builds, detect_native_atmos_support() is always false
        #[cfg(not(any(
            all(feature = "max", target_os = "macos", target_arch = "aarch64"),
            all(feature = "max", target_os = "windows")
        )))]
        assert!(!detect_native_atmos_support());
    }

    #[test]
    fn routes_all_atmos_to_native_when_supported_and_separates_avplayer_from_714() {
        // AVFoundation-compatible .m4a/.mp4 E-AC-3 JOC
        assert!(is_avfoundation_compatible_atmos("/Music/Track.m4a", false));
        assert!(is_avfoundation_compatible_atmos("/Music/Track.mp4", false));

        // Blu-ray TrueHD Atmos (.mka / .mkv / .thd / .mlp) and raw .ec3 are NOT direct AVPlayer,
        // but ARE eligible for Native 7.1.4 Spatial Audio when native_supported is true.
        for path in [
            "/Music/01 - Come Together.mka",
            "/Music/Concert.mkv",
            "/Music/Master.thd",
            "/Music/Master.mlp",
            "/Music/Stream.ec3",
        ] {
            assert!(!is_avfoundation_compatible_atmos(path, true));
            assert_eq!(
                resolve_effective_atmos_engine(
                    AtmosEnginePreference::Native,
                    true,
                    true,
                    path,
                    true
                ),
                Some(AtmosEnginePreference::Native),
                "Expected Native 7.1.4 eligibility for {path}"
            );
        }

        // Unsupported OS/hardware always falls back to Vanta even for .m4a Atmos
        assert_eq!(
            resolve_effective_atmos_engine(
                AtmosEnginePreference::Native,
                false,
                true,
                "/Music/Track.m4a",
                false
            ),
            Some(AtmosEnginePreference::Vanta)
        );

        // Non-Atmos tracks (FLAC, ALAC, DSD, WAV) NEVER use an Atmos engine
        assert_eq!(
            resolve_effective_atmos_engine(
                AtmosEnginePreference::Native,
                true,
                false,
                "/Music/Lossless.m4a",
                false
            ),
            None
        );
        assert_eq!(
            resolve_effective_atmos_engine(
                AtmosEnginePreference::Native,
                true,
                false,
                "/Music/DSD256.dsf",
                false
            ),
            None
        );
    }
}
