pub(crate) mod bookmarks;
pub(crate) mod decoder;
pub(crate) mod dsd;
pub(crate) mod dsp;
pub(crate) mod metadata;
pub(crate) mod native_atmos;
pub(crate) mod output;
pub(crate) mod sidecar;
pub(crate) mod spatial_brir;
pub(crate) mod storage;
pub(crate) mod stream;

use self::{
    decoder::{detect_atmos, ActiveDecoder, AtmosContainerKind, DecodedTrackInfo},
    dsp::{DspChain, EqBandSpec, StereoResampler},
    native_atmos::{
        detect_native_atmos_support, is_avfoundation_compatible_atmos,
        resolve_effective_atmos_engine, sanitize_atmos_engine_preference, AtmosEnginePreference,
        NativeAtmos714Sink, NativeAtmosPlayer,
    },
    output::{AudioOutput, OutputDeviceInfo},
    sidecar::{AtmosRenderMode, CavernSupervisor},
    spatial_brir::AtmosSpatialProfile,
    stream::{
        is_remote_source, normalize_local_source, AudioStream, BufferMetrics, StreamSpec,
        DEFAULT_STREAM_CACHE_BYTES,
    },
};
use crate::native_bridge::UserEvent;
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tao::event_loop::EventLoopProxy;

/// Throttled telemetry cadence: ~6.7 Hz (every 150 ms) while playing, 0 Hz when paused.
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(150);
/// Interval to check for macOS/OS default output device hot-swaps while playing.
const DEVICE_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const DECODE_CHUNK_FRAMES: usize = 2048;

fn load_initial_atmos_prefs() -> (AtmosEnginePreference, AtmosSpatialProfile) {
    let native_supported = detect_native_atmos_support();
    let persisted = storage::load_audio_prefs();
    let engine = persisted
        .atmos_engine
        .as_deref()
        .map(|raw| sanitize_atmos_engine_preference(AtmosEnginePreference::from_str(raw), native_supported))
        .unwrap_or(if native_supported {
            AtmosEnginePreference::Native
        } else {
            AtmosEnginePreference::Vanta
        });
    let profile = persisted
        .atmos_profile
        .as_deref()
        .map(AtmosSpatialProfile::from_str)
        .unwrap_or(AtmosSpatialProfile::Studio);
    (engine, profile)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngineSnapshot {
    pub(crate) state: &'static str,
    pub(crate) loading: bool,
    pub(crate) source: Option<String>,
    pub(crate) track_path: Option<String>,
    pub(crate) track_id: Option<String>,
    pub(crate) track_generation: u64,
    pub(crate) position: f64,
    pub(crate) position_sec: f64,
    pub(crate) duration: Option<f64>,
    pub(crate) duration_sec: Option<f64>,
    pub(crate) buffered_bytes: u64,
    pub(crate) total_bytes: u64,
    pub(crate) played_frames: u64,
    pub(crate) volume: f32,
    pub(crate) bit_perfect: bool,
    pub(crate) exclusive_mode: bool,
    pub(crate) atmos_mode: &'static str,
    pub(crate) atmos_engine: &'static str,
    pub(crate) atmos_profile: &'static str,
    pub(crate) active_atmos_engine: Option<&'static str>,
    pub(crate) output_device: Option<String>,
    pub(crate) output_device_type: Option<String>,
    pub(crate) output_max_sample_rate: Option<u32>,
    pub(crate) codec_badge: Option<String>,
    pub(crate) sample_rate: Option<u32>,
    pub(crate) output_sample_rate: Option<u32>,
    pub(crate) bit_depth: Option<u16>,
    pub(crate) channels: Option<u16>,
    pub(crate) is_dop: bool,
    pub(crate) is_atmos: bool,
    pub(crate) atmos_supported: bool,
    pub(crate) native_atmos_supported: bool,
    pub(crate) atmos_object_count: u16,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        let native_supported = detect_native_atmos_support();
        let (atmos_engine, atmos_profile) = load_initial_atmos_prefs();
        Self {
            state: "idle",
            loading: false,
            source: None,
            track_path: None,
            track_id: None,
            track_generation: 0,
            position: 0.0,
            position_sec: 0.0,
            duration: None,
            duration_sec: None,
            buffered_bytes: 0,
            total_bytes: 0,
            played_frames: 0,
            volume: 1.0,
            bit_perfect: false,
            exclusive_mode: false,
            atmos_mode: "binaural",
            atmos_engine: atmos_engine.as_str(),
            atmos_profile: atmos_profile.as_str(),
            active_atmos_engine: None,
            output_device: None,
            output_device_type: None,
            output_max_sample_rate: None,
            codec_badge: None,
            sample_rate: None,
            output_sample_rate: None,
            bit_depth: None,
            channels: None,
            is_dop: false,
            is_atmos: false,
            atmos_supported: CavernSupervisor::is_supported(),
            native_atmos_supported: native_supported,
            atmos_object_count: 0,
        }
    }
}

pub(crate) enum EngineCommand {
    Play {
        origin: String,
        source: String,
        track_id: Option<String>,
        headers: HashMap<String, String>,
        start_sec: f64,
        proxy: EventLoopProxy<UserEvent>,
        track_generation: u64,
    },
    Pause,
    Resume,
    Stop,
    Seek(f64),
    SetVolume(f32),
    SetEq(Vec<EqBandSpec>),
    SetLoudnessNorm {
        enabled: bool,
        target_lufs: f32,
    },
    SetLimiter(bool),
    SetAtmosMode(AtmosRenderMode),
    SetAtmosEngine(AtmosEnginePreference),
    SetAtmosProfile(AtmosSpatialProfile),
    SetBitPerfect(bool),
    SelectOutputDevice(Option<String>),
    Shutdown,
}

pub(crate) struct AudioEngine {
    tx: Mutex<Option<Sender<EngineCommand>>>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
    latest_track_gen: Arc<AtomicU64>,
}

static ENGINE: OnceLock<AudioEngine> = OnceLock::new();

impl AudioEngine {
    pub(crate) fn global() -> &'static Self {
        ENGINE.get_or_init(|| Self {
            tx: Mutex::new(None),
            snapshot: Arc::new(Mutex::new(EngineSnapshot::default())),
            latest_track_gen: Arc::new(AtomicU64::new(0)),
        })
    }

    pub(crate) fn send(&self, mut cmd: EngineCommand) -> Result<(), String> {
        match &mut cmd {
            EngineCommand::Play { track_generation, .. } => {
                *track_generation = self.latest_track_gen.fetch_add(1, Ordering::SeqCst) + 1;
            }
            EngineCommand::Stop => {
                self.latest_track_gen.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }

        let mut guard = self
            .tx
            .lock()
            .map_err(|_| "Audio engine lock poisoned".to_string())?;
        if guard.is_none() {
            if matches!(cmd, EngineCommand::Shutdown) {
                return Ok(());
            }
            let (tx, rx) = mpsc::channel();
            let snapshot = Arc::clone(&self.snapshot);
            let latest_track_gen = Arc::clone(&self.latest_track_gen);
            std::thread::Builder::new()
                .name("void-audio-decode".into())
                .spawn(move || run_worker(rx, snapshot, latest_track_gen))
                .map_err(|e| format!("Failed to spawn audio worker: {e}"))?;
            *guard = Some(tx);
        }
        if let Some(sender) = guard.as_ref() {
            sender
                .send(cmd)
                .map_err(|_| "Audio worker stopped unexpectedly".to_string())?;
        }
        Ok(())
    }

    pub(crate) fn snapshot(&self) -> EngineSnapshot {
        let mut snap = self
            .snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        snap.atmos_supported = CavernSupervisor::is_supported();
        snap.native_atmos_supported = detect_native_atmos_support();
        snap
    }

    pub(crate) fn list_output_devices(&self) -> Vec<OutputDeviceInfo> {
        AudioOutput::list_devices()
    }

    pub(crate) fn shutdown(&self) {
        if let Ok(mut guard) = self.tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(EngineCommand::Shutdown);
            }
        }
        CavernSupervisor::global().shutdown();
    }
}

struct WorkerState {
    decoder: Option<ActiveDecoder>,
    native_atmos: Option<NativeAtmosPlayer>,
    native_atmos_714: Option<NativeAtmos714Sink>,
    track_info: Option<DecodedTrackInfo>,
    source: Option<String>,
    track_id: Option<String>,
    last_headers: HashMap<String, String>,
    last_atmos_kind: Option<AtmosContainerKind>,
    output: Option<AudioOutput>,
    dsp: DspChain,
    resampler: StereoResampler,
    metrics: Arc<BufferMetrics>,
    playing: bool,
    loading: bool,
    eof_reached: bool,
    volume: f32,
    bit_perfect: bool,
    atmos_mode: AtmosRenderMode,
    atmos_engine_pref: AtmosEnginePreference,
    atmos_profile: AtmosSpatialProfile,
    active_atmos_engine: Option<AtmosEnginePreference>,
    selected_device: Option<String>,
    origin: Option<String>,
    proxy: Option<EventLoopProxy<UserEvent>>,
    last_telemetry: Instant,
    last_device_check: Instant,
    seek_generation: u64,
    track_generation: u64,
    latest_track_gen: Arc<AtomicU64>,
    decode_buf: Vec<f32>,
    decode_buf_714: Vec<f32>,
    resample_buf: Vec<f32>,
}

#[inline]
fn is_stale_track_generation(latest: &AtomicU64, gen: u64) -> bool {
    gen != 0 && latest.load(Ordering::SeqCst) != gen
}

fn reset_snapshot_for_track_loading(
    snapshot: &Arc<Mutex<EngineSnapshot>>,
    source: &str,
    track_id: Option<&str>,
    track_generation: u64,
    start_sec: f64,
) {
    if let Ok(mut snap) = snapshot.lock() {
        snap.state = "loading";
        snap.loading = true;
        snap.source = Some(source.to_string());
        snap.track_path = Some(source.to_string());
        snap.track_id = track_id.map(ToOwned::to_owned);
        snap.track_generation = track_generation;
        snap.position = start_sec;
        snap.position_sec = start_sec;
        snap.duration = None;
        snap.duration_sec = None;
        snap.played_frames = 0;
        snap.buffered_bytes = 0;
        snap.total_bytes = 0;
    }
}

fn current_position_sec(st: &WorkerState) -> f64 {
    if let Some(na) = st.native_atmos.as_ref() {
        let pos = na.position_sec().max(0.0);
        return if let Some(dur) = st.track_info.as_ref().and_then(|i| i.duration_sec) {
            pos.min(dur)
        } else {
            pos
        };
    }
    if st.native_atmos_714.is_some() {
        let pos = st.decoder.as_ref().map(|d| d.position_sec()).unwrap_or(0.0).max(0.0);
        return if let Some(dur) = st.track_info.as_ref().and_then(|i| i.duration_sec) {
            pos.min(dur)
        } else {
            pos
        };
    }
    let decoded = st.decoder.as_ref().map(|d| d.position_sec()).unwrap_or(0.0);
    let buffered = st
        .output
        .as_ref()
        .map(|o| o.occupied_frames() as f64 / o.sample_rate.max(1) as f64)
        .unwrap_or(0.0);
    let pos = (decoded - buffered).max(0.0);
    if let Some(dur) = st.track_info.as_ref().and_then(|i| i.duration_sec) {
        pos.min(dur)
    } else {
        pos
    }
}

/// Enforces strict mutual exclusion across all 3 playback sinks:
/// 1. macOS direct `AVPlayer` (`native_atmos`)
/// 2. macOS/Windows Native 7.1.4 LPCM Spatial Sink (`native_atmos_714`)
/// 3. CoreAudio/WASAPI/ALSA `cpal` stereo output (`output`)
fn stop_active_playback(st: &mut WorkerState) {
    if let Some(mut na) = st.native_atmos.take() {
        na.stop();
    }
    st.native_atmos_714 = None;
    // Smooth 14 ms cosine fade-out -> 2 silent DMA buffers -> ringbuf clear BEFORE
    // dropping CoreAudio/WASAPI/ALSA so rapid track switches never click or buzz.
    if let Some(out) = &st.output {
        out.fade_out_and_flush();
    }
    if let Some(prev) = st.decoder.take() {
        prev.stop_if_atmos();
    }
    // Drop any previous output before opening a new stream so CoreAudio
    // Hog Mode is released cleanly prior to hardware sample-rate switching.
    st.output = None;
    st.resampler.reset();
    st.dsp.reset_states();
    st.active_atmos_engine = None;
    st.playing = false;
    st.loading = false;
    st.eof_reached = false;
}

/// Seamlessly transitions an active 7.1.4 Native Spatial Audio stream to VANTA
/// Studio BRIR on `AudioOutput` with zero error if the OS spatial sink fails mid-track.
fn fallback_714_to_vanta(
    st: &mut WorkerState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
) {
    st.native_atmos_714 = None;
    let Some(info) = st.track_info.as_ref() else {
        st.playing = false;
        return;
    };
    match AudioOutput::open(
        st.selected_device.as_deref(),
        info.output_sample_rate,
        st.bit_perfect,
    ) {
        Ok(out) => {
            st.resampler
                .configure(info.output_sample_rate, out.sample_rate);
            st.dsp.set_sample_rate(out.sample_rate);
            st.dsp.set_track_lufs(info.default_track_lufs);
            st.dsp.set_bypass(st.bit_perfect || info.is_dop);
            st.dsp.reset_states();
            st.dsp.trigger_fade_in();
            out.set_playing(st.playing);
            st.active_atmos_engine = Some(AtmosEnginePreference::Vanta);
            if let Ok(mut snap) = snapshot.lock() {
                snap.output_sample_rate = Some(out.sample_rate);
                snap.output_max_sample_rate = Some(out.max_sample_rate);
                snap.output_device = Some(out.device_name.clone());
                snap.output_device_type = Some(out.device_type.clone());
                snap.exclusive_mode = out.is_exclusive_active();
                snap.active_atmos_engine = Some(AtmosEnginePreference::Vanta.as_str());
            }
            st.output = Some(out);
            let label = if st.playing { "playing" } else { "paused" };
            sync_snapshot(st, snapshot, label);
            emit_state_change(st, label);
        }
        Err(err) => {
            st.playing = false;
            sync_snapshot(st, snapshot, "error");
            emit_state_change(st, "error");
            emit_event(st, "error", serde_json::json!({ "message": err }));
        }
    }
}

fn try_open_native_atmos(
    st: &mut WorkerState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
    source: &str,
    start_sec: f64,
    should_play: bool,
) -> bool {
    if st.atmos_engine_pref != AtmosEnginePreference::Native
        || !detect_native_atmos_support()
        || !is_avfoundation_compatible_atmos(source, false)
        || is_remote_source(source)
    {
        return false;
    }

    let probe_spec = StreamSpec {
        source: source.to_string(),
        headers: HashMap::new(),
        cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
    };
    let Ok(mut stream) = AudioStream::open(&probe_spec, None) else {
        return false;
    };
    let lower = source.to_ascii_lowercase();
    let Ok(Some(AtmosContainerKind::Eac3)) = detect_atmos(&mut stream, &lower) else {
        // Non-Atmos MP4/M4A (ALAC/AAC) or TrueHD Atmos must NOT use direct AVPlayer.
        return false;
    };

    let Ok(normalized) = normalize_local_source(source) else {
        return false;
    };
    let normalized_str = normalized.to_string_lossy();
    let Some(mut player) = NativeAtmosPlayer::new() else {
        return false;
    };
    let Ok(duration_sec) = player.open(&normalized_str) else {
        // Silent automatic fallback to Cavern 7.1.4 (Native 7.1.4 or VANTA Studio BRIR)
        return false;
    };

    if is_stale_track_generation(&st.latest_track_gen, st.track_generation) {
        player.stop();
        st.loading = false;
        return true;
    }

    player.set_volume(st.volume);
    if start_sec > 0.0 {
        let _ = player.seek(start_sec);
    }
    if should_play {
        player.play();
    }

    let default_dev = AudioOutput::list_devices()
        .into_iter()
        .find(|d| d.is_default);
    let output_device = default_dev
        .as_ref()
        .map(|d| d.name.clone())
        .or_else(AudioOutput::current_default_device_name);
    let output_device_type = default_dev.as_ref().map(|d| d.device_type.clone());
    let output_max_sample_rate = default_dev.as_ref().map(|d| d.max_sample_rate);

    let info = DecodedTrackInfo {
        codec_badge: "DOLBY ATMOS".to_string(),
        sample_rate: 48_000,
        output_sample_rate: 48_000,
        bit_depth: 24,
        channels: 2,
        duration_sec,
        is_dop: false,
        is_atmos: true,
        atmos_object_count: 16,
        default_track_lufs: -24.0,
    };

    let clamped_pos = if let Some(dur) = duration_sec {
        start_sec.clamp(0.0, dur)
    } else {
        start_sec.max(0.0)
    };

    if let Ok(mut snap) = snapshot.lock() {
        snap.loading = false;
        snap.source = st.source.clone();
        snap.track_path = st.source.clone();
        snap.track_id = st.track_id.clone();
        snap.track_generation = st.track_generation;
        snap.duration = duration_sec;
        snap.duration_sec = duration_sec;
        snap.codec_badge = Some(info.codec_badge.clone());
        snap.sample_rate = Some(info.sample_rate);
        snap.output_sample_rate = Some(info.output_sample_rate);
        snap.output_max_sample_rate = output_max_sample_rate;
        snap.output_device = output_device;
        snap.output_device_type = output_device_type;
        snap.exclusive_mode = false;
        snap.bit_depth = Some(info.bit_depth);
        snap.channels = Some(info.channels);
        snap.is_dop = false;
        snap.is_atmos = true;
        snap.atmos_object_count = info.atmos_object_count;
        snap.atmos_engine = st.atmos_engine_pref.as_str();
        snap.atmos_profile = st.atmos_profile.as_str();
        snap.active_atmos_engine = Some(AtmosEnginePreference::Native.as_str());
        snap.native_atmos_supported = true;
        snap.played_frames = 0;
        snap.position = clamped_pos;
        snap.position_sec = clamped_pos;
    }

    st.native_atmos = Some(player);
    st.track_info = Some(info);
    st.last_atmos_kind = Some(AtmosContainerKind::Eac3);
    st.active_atmos_engine = Some(AtmosEnginePreference::Native);
    st.loading = false;
    st.playing = should_play;
    st.last_telemetry = Instant::now();
    let state_label = if should_play { "playing" } else { "paused" };
    sync_snapshot(st, snapshot, state_label);
    emit_state_change(st, state_label);
    emit_progress(st, snapshot, state_label);
    true
}

fn open_track(
    st: &mut WorkerState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
    source: String,
    track_id: Option<String>,
    headers: HashMap<String, String>,
    start_sec: f64,
    should_play: bool,
    track_generation: u64,
) {
    // If a newer Play/Stop already superseded this request while it sat in the channel,
    // cancel immediately without tearing down or starting stale decoding.
    if is_stale_track_generation(&st.latest_track_gen, track_generation) {
        return;
    }

    stop_active_playback(st);
    st.source = Some(source.clone());
    st.track_id = track_id.or_else(|| Some(source.clone()));
    st.track_generation = track_generation;
    st.track_info = None;
    st.loading = true;
    st.last_headers = headers.clone();
    st.last_atmos_kind = None;
    st.metrics = Arc::new(BufferMetrics::default());

    // Immediately reset UI position to start_sec (0.0 on track switch) and emit `loading`
    // BEFORE any blocking demux / TrueHD DAMF decode runs.
    reset_snapshot_for_track_loading(
        snapshot,
        &source,
        st.track_id.as_deref(),
        track_generation,
        start_sec,
    );
    emit_state_change_at(st, "loading", start_sec);

    if try_open_native_atmos(st, snapshot, &source, start_sec, should_play) {
        return;
    }

    if is_stale_track_generation(&st.latest_track_gen, track_generation) {
        st.loading = false;
        return;
    }

    let supported_rates = AudioOutput::supported_rates(st.selected_device.as_deref());
    let spec = StreamSpec {
        source: source.clone(),
        headers,
        cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
    };
    let want_native_714 =
        st.atmos_engine_pref == AtmosEnginePreference::Native && detect_native_atmos_support();

    match ActiveDecoder::open(
        &spec,
        Some(Arc::clone(&st.metrics)),
        st.bit_perfect,
        &supported_rates,
        st.atmos_mode,
        st.atmos_profile,
        want_native_714,
    ) {
        Ok((mut dec, info)) => {
            // Discard decoded stream cleanly if the user already clicked another track
            // while TrueHD/Symphonia was opening.
            if is_stale_track_generation(&st.latest_track_gen, track_generation) {
                dec.stop_if_atmos();
                st.loading = false;
                return;
            }

            if start_sec > 0.0 {
                let _ = dec.seek_sec(start_sec);
            }

            let atmos_kind = if info.is_atmos {
                let is_truehd = info.codec_badge.contains("TRUEHD")
                    || info.codec_badge.contains("LOSSLESS")
                    || info.codec_badge.contains("HI-RES")
                    || !is_avfoundation_compatible_atmos(&source, false);
                Some(if is_truehd {
                    AtmosContainerKind::TrueHd
                } else {
                    AtmosContainerKind::Eac3
                })
            } else {
                None
            };

            // Path B: Native OS 7.1.4 Spatial Audio Sink
            // - macOS Apple Silicon: AVSampleBufferAudioRenderer (TrueHD .mka/.mkv/.thd/.mlp, .ec3)
            // - Windows: WASAPI ISpatialAudioClient (ALL Atmos formats)
            if info.is_atmos && dec.is_atmos_714() && want_native_714 {
                if let Some(mut sink) = NativeAtmos714Sink::new(info.output_sample_rate) {
                    sink.set_volume(st.volume);
                    if should_play {
                        sink.start();
                    }

                    let default_dev = AudioOutput::list_devices()
                        .into_iter()
                        .find(|d| d.is_default);
                    let output_device = default_dev
                        .as_ref()
                        .map(|d| d.name.clone())
                        .or_else(AudioOutput::current_default_device_name);
                    let output_device_type = default_dev.as_ref().map(|d| d.device_type.clone());
                    let output_max_sample_rate = default_dev.as_ref().map(|d| d.max_sample_rate);

                    st.last_atmos_kind = atmos_kind;
                    st.active_atmos_engine = Some(AtmosEnginePreference::Native);
                    st.loading = false;

                    if let Ok(mut snap) = snapshot.lock() {
                        snap.loading = false;
                        snap.source = st.source.clone();
                        snap.track_path = st.source.clone();
                        snap.track_id = st.track_id.clone();
                        snap.track_generation = st.track_generation;
                        snap.duration = info.duration_sec;
                        snap.duration_sec = info.duration_sec;
                        snap.codec_badge = Some(info.codec_badge.clone());
                        snap.sample_rate = Some(info.sample_rate);
                        snap.output_sample_rate = Some(sink.sample_rate);
                        snap.output_max_sample_rate = output_max_sample_rate;
                        snap.output_device = output_device;
                        snap.output_device_type = output_device_type;
                        snap.exclusive_mode = false;
                        snap.bit_depth = Some(info.bit_depth);
                        snap.channels = Some(12);
                        snap.is_dop = false;
                        snap.is_atmos = true;
                        snap.atmos_object_count = info.atmos_object_count;
                        snap.atmos_engine = st.atmos_engine_pref.as_str();
                        snap.atmos_profile = st.atmos_profile.as_str();
                        snap.active_atmos_engine = Some(AtmosEnginePreference::Native.as_str());
                        snap.native_atmos_supported = true;
                        snap.played_frames = 0;
                        snap.position = start_sec;
                        snap.position_sec = start_sec;
                    }

                    st.native_atmos_714 = Some(sink);
                    st.decoder = Some(dec);
                    st.track_info = Some(info);
                    st.playing = should_play;
                    st.last_telemetry = Instant::now();
                    let state_label = if should_play { "playing" } else { "paused" };
                    sync_snapshot(st, snapshot, state_label);
                    emit_state_change(st, state_label);
                    emit_progress(st, snapshot, state_label);
                    return;
                }
            }

            // Path C: Standard cpal Output (Lossless, DSD, and VANTA Studio BRIR 3D Atmos)
            match AudioOutput::open(
                st.selected_device.as_deref(),
                info.output_sample_rate,
                st.bit_perfect,
            ) {
                Ok(out) => {
                    if is_stale_track_generation(&st.latest_track_gen, track_generation) {
                        out.fade_out_and_flush();
                        dec.stop_if_atmos();
                        st.loading = false;
                        return;
                    }

                    st.resampler
                        .configure(info.output_sample_rate, out.sample_rate);
                    st.dsp.set_sample_rate(out.sample_rate);
                    st.dsp.set_track_lufs(info.default_track_lufs);
                    st.dsp.set_bypass(st.bit_perfect || info.is_dop);
                    st.dsp.reset_states();
                    st.dsp.trigger_fade_in();
                    out.set_playing(should_play);

                    let active_engine = if info.is_atmos {
                        Some(AtmosEnginePreference::Vanta)
                    } else {
                        None
                    };
                    st.last_atmos_kind = atmos_kind;
                    st.active_atmos_engine = active_engine;
                    st.loading = false;

                    if let Ok(mut snap) = snapshot.lock() {
                        snap.loading = false;
                        snap.source = st.source.clone();
                        snap.track_path = st.source.clone();
                        snap.track_id = st.track_id.clone();
                        snap.track_generation = st.track_generation;
                        snap.duration = info.duration_sec;
                        snap.duration_sec = info.duration_sec;
                        snap.codec_badge = Some(info.codec_badge.clone());
                        snap.sample_rate = Some(info.sample_rate);
                        snap.output_sample_rate = Some(out.sample_rate);
                        snap.output_max_sample_rate = Some(out.max_sample_rate);
                        snap.output_device = Some(out.device_name.clone());
                        snap.output_device_type = Some(out.device_type.clone());
                        snap.exclusive_mode = out.is_exclusive_active();
                        snap.bit_depth = Some(info.bit_depth);
                        snap.channels = Some(info.channels);
                        snap.is_dop = info.is_dop;
                        snap.is_atmos = info.is_atmos;
                        snap.atmos_object_count = info.atmos_object_count;
                        snap.atmos_engine = st.atmos_engine_pref.as_str();
                        snap.atmos_profile = st.atmos_profile.as_str();
                        snap.active_atmos_engine =
                            active_engine.map(AtmosEnginePreference::as_str);
                        snap.played_frames = 0;
                        snap.position = start_sec;
                        snap.position_sec = start_sec;
                    }

                    st.output = Some(out);
                    st.decoder = Some(dec);
                    st.track_info = Some(info);
                    st.playing = should_play;
                    st.last_telemetry = Instant::now();
                    let state_label = if should_play { "playing" } else { "paused" };
                    sync_snapshot(st, snapshot, state_label);
                    emit_state_change(st, state_label);
                    emit_progress(st, snapshot, state_label);
                }
                Err(err) => {
                    dec.stop_if_atmos();
                    st.loading = false;
                    if is_stale_track_generation(&st.latest_track_gen, track_generation) {
                        return;
                    }
                    sync_snapshot(st, snapshot, "error");
                    emit_state_change(st, "error");
                    emit_event(st, "error", serde_json::json!({ "message": err }));
                }
            }
        }
        Err(err) => {
            st.loading = false;
            if is_stale_track_generation(&st.latest_track_gen, track_generation) {
                return;
            }
            sync_snapshot(st, snapshot, "error");
            emit_state_change(st, "error");
            emit_event(
                st,
                "error",
                serde_json::json!({ "message": err.to_string() }),
            );
        }
    }
}

fn run_worker(
    rx: Receiver<EngineCommand>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
    latest_track_gen: Arc<AtomicU64>,
) {
    let (initial_atmos_engine, initial_atmos_profile) = load_initial_atmos_prefs();

    let mut st = WorkerState {
        decoder: None,
        native_atmos: None,
        native_atmos_714: None,
        track_info: None,
        source: None,
        track_id: None,
        last_headers: HashMap::new(),
        last_atmos_kind: None,
        output: None,
        dsp: DspChain::new(48_000),
        resampler: StereoResampler::new(48_000, 48_000),
        metrics: Arc::new(BufferMetrics::default()),
        playing: false,
        loading: false,
        eof_reached: false,
        volume: 1.0,
        bit_perfect: false,
        atmos_mode: AtmosRenderMode::Binaural,
        atmos_engine_pref: initial_atmos_engine,
        atmos_profile: initial_atmos_profile,
        active_atmos_engine: None,
        selected_device: None,
        origin: None,
        proxy: None,
        last_telemetry: Instant::now(),
        last_device_check: Instant::now(),
        seek_generation: 0,
        track_generation: 0,
        latest_track_gen,
        decode_buf: vec![0.0f32; DECODE_CHUNK_FRAMES * 2],
        decode_buf_714: vec![0.0f32; DECODE_CHUNK_FRAMES * 12],
        resample_buf: Vec::with_capacity(DECODE_CHUNK_FRAMES * 4),
    };

    loop {
        // Stay awake while actively playing (including while draining the tail after EOF).
        // When paused or idle, block on the command channel -> 0% CPU usage.
        let cmd_opt = if st.playing
            && (st.decoder.is_some()
                || st.native_atmos.is_some()
                || st.native_atmos_714.is_some())
        {
            match rx.try_recv() {
                Ok(cmd) => Some(cmd),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        };

        if let Some(cmd) = cmd_opt {
            if !handle_command(cmd, &mut st, &snapshot) {
                break;
            }
            continue;
        }

        if let Some(na) = st.native_atmos.as_mut() {
            if na.has_ended() {
                st.playing = false;
                st.eof_reached = true;
                na.pause();
                sync_snapshot(&st, &snapshot, "ended");
                emit_state_change(&st, "ended");
                emit_event(
                    &st,
                    "trackEnd",
                    serde_json::json!({
                        "trackId": st.track_id.as_deref().or(st.source.as_deref()),
                        "source": st.source.as_deref(),
                    }),
                );
            } else {
                std::thread::sleep(Duration::from_millis(25));
            }
        } else if st.native_atmos_714.is_some() {
            let sink_failed = st
                .native_atmos_714
                .as_ref()
                .is_some_and(|s| s.has_failed());
            if sink_failed {
                fallback_714_to_vanta(&mut st, &snapshot);
                continue;
            }

            let ready = !st.eof_reached
                && st
                    .native_atmos_714
                    .as_ref()
                    .is_some_and(|s| s.is_ready_for_more());

            if ready {
                if let Some(dec) = st.decoder.as_mut() {
                    match dec.decode_frames_714(&mut st.decode_buf_714) {
                        Ok(0) => {
                            st.eof_reached = true;
                        }
                        Ok(frames) => {
                            let ok = st
                                .native_atmos_714
                                .as_mut()
                                .is_some_and(|s| s.enqueue(&st.decode_buf_714[..frames * 12]));
                            if !ok
                                && st
                                    .native_atmos_714
                                    .as_ref()
                                    .is_some_and(|s| s.has_failed())
                            {
                                fallback_714_to_vanta(&mut st, &snapshot);
                                continue;
                            }
                        }
                        Err(err) => {
                            st.playing = false;
                            if let Some(s) = st.native_atmos_714.as_mut() {
                                s.pause();
                            }
                            sync_snapshot(&st, &snapshot, "error");
                            emit_state_change(&st, "error");
                            emit_event(
                                &st,
                                "error",
                                serde_json::json!({ "message": err.to_string() }),
                            );
                        }
                    }
                }
            } else if st.eof_reached {
                st.playing = false;
                if let Some(s) = st.native_atmos_714.as_mut() {
                    s.pause();
                }
                if let Some(dec) = &st.decoder {
                    dec.stop_if_atmos();
                }
                sync_snapshot(&st, &snapshot, "ended");
                emit_state_change(&st, "ended");
                emit_event(
                    &st,
                    "trackEnd",
                    serde_json::json!({
                        "trackId": st.track_id.as_deref().or(st.source.as_deref()),
                        "source": st.source.as_deref(),
                    }),
                );
            } else {
                std::thread::sleep(Duration::from_millis(8));
            }
        } else {
            // Decode / DSP plane: keep the lock-free SPSC ring buffer comfortably fed.
            let need_decode = !st.eof_reached
                && st
                    .output
                    .as_ref()
                    .is_some_and(|out| out.vacant_floats() >= DECODE_CHUNK_FRAMES * 2);

            if need_decode {
                if let Some(dec) = st.decoder.as_mut() {
                    match dec.decode_frames(&mut st.decode_buf) {
                        Ok(0) => {
                            st.eof_reached = true;
                        }
                        Ok(frames) => {
                            let raw_floats = frames * 2;
                            let out_floats = if st.resampler.is_active() {
                                let resampled_frames = st
                                    .resampler
                                    .process(&st.decode_buf[..raw_floats], &mut st.resample_buf);
                                let f = resampled_frames * 2;
                                if f > 0 {
                                    st.dsp.process_interleaved_stereo(&mut st.resample_buf[..f]);
                                }
                                f
                            } else {
                                st.dsp
                                    .process_interleaved_stereo(&mut st.decode_buf[..raw_floats]);
                                raw_floats
                            };
                            if out_floats > 0 {
                                let gen_before = st.seek_generation;
                                let mut offset = 0;
                                while offset < out_floats
                                    && st.playing
                                    && st.seek_generation == gen_before
                                {
                                    let pushed = if let Some(out) = st.output.as_mut() {
                                        let slice = if st.resampler.is_active() {
                                            &st.resample_buf[offset..out_floats]
                                        } else {
                                            &st.decode_buf[offset..out_floats]
                                        };
                                        out.push_stereo(slice)
                                    } else {
                                        break;
                                    };
                                    offset += pushed;
                                    if offset < out_floats {
                                        // Poll commands while waiting for ringbuf space so
                                        // Pause/Seek/Stop respond immediately without waiting.
                                        if let Ok(cmd) = rx.try_recv() {
                                            if !handle_command(cmd, &mut st, &snapshot) {
                                                return;
                                            }
                                            // If Seek/Play/Stop ran, discard remaining pre-seek samples.
                                            if st.seek_generation != gen_before {
                                                break;
                                            }
                                        }
                                        std::thread::sleep(Duration::from_millis(4));
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            st.playing = false;
                            if let Some(out) = &st.output {
                                out.set_playing(false);
                            }
                            sync_snapshot(&st, &snapshot, "error");
                            emit_state_change(&st, "error");
                            emit_event(
                                &st,
                                "error",
                                serde_json::json!({ "message": err.to_string() }),
                            );
                        }
                    }
                }
            } else if st.eof_reached {
                // Wait until the ring buffer drains before emitting trackEnd.
                let remaining = st.output.as_ref().map(|o| o.occupied_frames()).unwrap_or(0);
                if remaining == 0 {
                    st.playing = false;
                    if let Some(out) = &st.output {
                        out.set_playing(false);
                    }
                    if let Some(dec) = &st.decoder {
                        dec.stop_if_atmos();
                    }
                    sync_snapshot(&st, &snapshot, "ended");
                    emit_state_change(&st, "ended");
                    emit_event(
                        &st,
                        "trackEnd",
                        serde_json::json!({
                            "trackId": st.track_id.as_deref().or(st.source.as_deref()),
                            "source": st.source.as_deref(),
                        }),
                    );
                } else {
                    std::thread::sleep(Duration::from_millis(12));
                }
            } else {
                // Ring buffer is healthy; sleep briefly so CPU stays near 0%.
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        // Auto-detect OS default output device hot-swaps (e.g., plugging in headphones
        // or connecting Bluetooth) while playing on system default.
        if st.playing
            && st.native_atmos.is_none()
            && st.native_atmos_714.is_none()
            && st.selected_device.is_none()
            && st.last_device_check.elapsed() >= DEVICE_POLL_INTERVAL
        {
            st.last_device_check = Instant::now();
            if let (Some(info), Some(current_out)) = (&st.track_info, &st.output) {
                if let Some(default_name) = AudioOutput::current_default_device_name() {
                    if default_name != current_out.device_name {
                        let target_sr = info.output_sample_rate;
                        // Drop old output first so CoreAudio Hog Mode is released cleanly
                        st.output = None;
                        if let Ok(new_out) = AudioOutput::open(None, target_sr, st.bit_perfect) {
                            st.resampler.configure(target_sr, new_out.sample_rate);
                            st.dsp.set_sample_rate(new_out.sample_rate);
                            st.dsp.trigger_fade_in();
                            new_out.set_playing(true);
                            if let Ok(mut snap) = snapshot.lock() {
                                snap.output_device = Some(new_out.device_name.clone());
                                snap.output_device_type = Some(new_out.device_type.clone());
                                snap.output_max_sample_rate = Some(new_out.max_sample_rate);
                                snap.output_sample_rate = Some(new_out.sample_rate);
                                snap.exclusive_mode = new_out.is_exclusive_active();
                            }
                            st.output = Some(new_out);
                            emit_state_change(&st, "playing");
                        }
                    }
                }
            }
        }

        // Throttled ~6.7 Hz telemetry push (ONLY while actively playing).
        if st.playing && st.last_telemetry.elapsed() >= TELEMETRY_INTERVAL {
            st.last_telemetry = Instant::now();
            emit_progress(&st, &snapshot, "playing");
        }
    }

    stop_active_playback(&mut st);
    CavernSupervisor::global().shutdown();
}

fn handle_command(
    cmd: EngineCommand,
    st: &mut WorkerState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
) -> bool {
    match cmd {
        EngineCommand::Play {
            origin,
            source,
            track_id,
            headers,
            start_sec,
            proxy,
            track_generation,
        } => {
            st.seek_generation = st.seek_generation.wrapping_add(1);
            st.origin = Some(origin);
            st.proxy = Some(proxy);
            open_track(
                st,
                snapshot,
                source,
                track_id,
                headers,
                start_sec,
                true,
                track_generation,
            );
        }
        EngineCommand::Pause => {
            st.playing = false;
            if let Some(na) = st.native_atmos.as_mut() {
                na.pause();
            }
            if let Some(s) = st.native_atmos_714.as_mut() {
                s.pause();
            }
            if let Some(out) = &st.output {
                out.set_playing(false);
            }
            sync_snapshot(st, snapshot, "paused");
            emit_state_change(st, "paused");
            emit_progress(st, snapshot, "paused");
        }
        EngineCommand::Resume => {
            if (st.decoder.is_some()
                || st.native_atmos.is_some()
                || st.native_atmos_714.is_some())
                && !st.eof_reached
            {
                st.playing = true;
                st.last_telemetry = Instant::now();
                if let Some(na) = st.native_atmos.as_mut() {
                    na.play();
                } else if let Some(s) = st.native_atmos_714.as_mut() {
                    s.start();
                } else {
                    st.dsp.trigger_fade_in();
                    if let Some(out) = &st.output {
                        out.set_playing(true);
                    }
                }
                sync_snapshot(st, snapshot, "playing");
                emit_state_change(st, "playing");
                emit_progress(st, snapshot, "playing");
            }
        }
        EngineCommand::Stop => {
            st.seek_generation = st.seek_generation.wrapping_add(1);
            stop_active_playback(st);
            st.track_info = None;
            st.source = None;
            st.track_id = None;
            st.last_headers.clear();
            st.last_atmos_kind = None;
            if let Ok(mut snap) = snapshot.lock() {
                snap.active_atmos_engine = None;
                snap.source = None;
                snap.track_path = None;
                snap.track_id = None;
                snap.loading = false;
                snap.position = 0.0;
                snap.position_sec = 0.0;
                snap.duration = None;
                snap.duration_sec = None;
            }
            sync_snapshot(st, snapshot, "idle");
            emit_state_change(st, "idle");
        }
        EngineCommand::Seek(sec) => {
            st.seek_generation = st.seek_generation.wrapping_add(1);
            let clamped = if let Some(dur) = st.track_info.as_ref().and_then(|i| i.duration_sec) {
                sec.clamp(0.0, dur)
            } else {
                sec.max(0.0)
            };
            if let Some(na) = st.native_atmos.as_mut() {
                if na.seek(clamped) {
                    st.eof_reached = false;
                    st.last_telemetry = Instant::now();
                    let state_label = if st.playing { "playing" } else { "paused" };
                    if let Ok(mut snap) = snapshot.lock() {
                        snap.position = clamped;
                        snap.position_sec = clamped;
                    }
                    emit_state_change_at(st, state_label, clamped);
                    emit_progress_at(st, snapshot, state_label, clamped);
                }
            } else if st.native_atmos_714.is_some() && st.decoder.is_some() {
                if let Some(s) = st.native_atmos_714.as_mut() {
                    s.flush();
                }
                let seek_res = st.decoder.as_mut().unwrap().seek_sec(clamped);
                if seek_res.is_err() {
                    if let Some(source) = st.source.clone() {
                        let was_playing = st.playing;
                        let track_id = st.track_id.clone();
                        let headers = st.last_headers.clone();
                        let gen = st.track_generation;
                        open_track(st, snapshot, source, track_id, headers, clamped, was_playing, gen);
                        return true;
                    }
                } else {
                    st.eof_reached = false;
                    st.last_telemetry = Instant::now();
                    let state_label = if st.playing { "playing" } else { "paused" };
                    let pos = st
                        .decoder
                        .as_ref()
                        .map(|d| d.position_sec())
                        .unwrap_or(clamped);
                    if let Ok(mut snap) = snapshot.lock() {
                        snap.position = pos;
                        snap.position_sec = pos;
                    }
                    emit_state_change_at(st, state_label, pos);
                    emit_progress_at(st, snapshot, state_label, pos);
                }
            } else if st.decoder.is_some() {
                // Synchronously fade-out (~5 ms) and drain/clear all pre-seek audio
                // from the ring buffer BEFORE seeking and decoding post-seek audio.
                if let Some(out) = &st.output {
                    out.flush_with_fade();
                }
                let seek_res = st.decoder.as_mut().unwrap().seek_sec(clamped);
                if seek_res.is_err() {
                    // Guaranteed fallback: reopen the track at `clamped` if the demuxer
                    // refused an in-place seek so the slider never gets stuck mid-track.
                    if let Some(source) = st.source.clone() {
                        let was_playing = st.playing;
                        let track_id = st.track_id.clone();
                        let headers = st.last_headers.clone();
                        let gen = st.track_generation;
                        open_track(st, snapshot, source, track_id, headers, clamped, was_playing, gen);
                        return true;
                    }
                } else {
                    st.resampler.reset();
                    st.dsp.reset_states();
                    st.dsp.trigger_fade_in();
                    st.eof_reached = false;
                    st.last_telemetry = Instant::now();
                    let state_label = if st.playing { "playing" } else { "paused" };
                    let pos = st
                        .decoder
                        .as_ref()
                        .map(|d| d.position_sec())
                        .unwrap_or(clamped);
                    if let Some(out) = &st.output {
                        out.reset_played_frames((pos * out.sample_rate as f64).round() as u64);
                    }
                    if let Ok(mut snap) = snapshot.lock() {
                        snap.position = pos;
                        snap.position_sec = pos;
                    }
                    emit_state_change_at(st, state_label, pos);
                    emit_progress_at(st, snapshot, state_label, pos);
                }
            }
        }
        EngineCommand::SetVolume(vol) => {
            let clamped = vol.clamp(0.0, 1.0);
            st.volume = clamped;
            st.dsp.set_volume(clamped);
            if let Some(na) = st.native_atmos.as_mut() {
                na.set_volume(clamped);
            }
            if let Some(s) = st.native_atmos_714.as_mut() {
                s.set_volume(clamped);
            }
            if let Ok(mut snap) = snapshot.lock() {
                snap.volume = clamped;
            }
        }
        EngineCommand::SetEq(bands) => {
            st.dsp.set_eq(&bands);
        }
        EngineCommand::SetLoudnessNorm {
            enabled,
            target_lufs,
        } => {
            st.dsp.set_loudness_norm(enabled, target_lufs);
        }
        EngineCommand::SetLimiter(enabled) => {
            st.dsp.set_limiter(enabled);
        }
        EngineCommand::SetAtmosMode(mode) => {
            st.atmos_mode = mode;
            if let Ok(mut snap) = snapshot.lock() {
                snap.atmos_mode = mode.as_str();
            }
            // If an Atmos track is actively playing through Cavern and switching between
            // 12-channel 7.1.4 (Binaural BRIR / Layout714) and 2-channel (Speaker/Stereo),
            // reopen cleanly at the current timestamp so channel counts stay in sync.
            let is_cavern_atmos = st.track_info.as_ref().is_some_and(|i| i.is_atmos)
                && st.native_atmos.is_none()
                && st.native_atmos_714.is_none();
            if is_cavern_atmos {
                let want_714 = matches!(mode, AtmosRenderMode::Binaural | AtmosRenderMode::Layout714);
                let currently_714 = st.decoder.as_ref().is_some_and(|d| d.is_atmos_714());
                if want_714 != currently_714 {
                    if let Some(source) = st.source.clone() {
                        let resume_pos = current_position_sec(st);
                        let was_playing = st.playing;
                        let track_id = st.track_id.clone();
                        let headers = st.last_headers.clone();
                        let gen = st.track_generation;
                        open_track(st, snapshot, source, track_id, headers, resume_pos, was_playing, gen);
                        return true;
                    }
                } else if !want_714 {
                    let _ = CavernSupervisor::global().set_mode(mode, 1.0, 1.0);
                }
            }
        }
        EngineCommand::SetAtmosEngine(requested) => {
            let native_supported = detect_native_atmos_support();
            let sanitized = sanitize_atmos_engine_preference(requested, native_supported);
            st.atmos_engine_pref = sanitized;
            storage::save_audio_prefs(sanitized.as_str(), st.atmos_profile.as_str());
            if let Ok(mut snap) = snapshot.lock() {
                snap.atmos_engine = sanitized.as_str();
                snap.native_atmos_supported = native_supported;
            }

            let is_atmos_loaded = st.track_info.as_ref().is_some_and(|i| i.is_atmos);
            if is_atmos_loaded {
                if let Some(source) = st.source.clone() {
                    let is_truehd = st.last_atmos_kind == Some(AtmosContainerKind::TrueHd);
                    let target_engine = resolve_effective_atmos_engine(
                        sanitized,
                        native_supported,
                        true,
                        &source,
                        is_truehd,
                    );
                    if target_engine != st.active_atmos_engine {
                        let resume_pos = current_position_sec(st);
                        let was_playing = st.playing;
                        let track_id = st.track_id.clone();
                        let headers = st.last_headers.clone();
                        let gen = st.track_generation;
                        open_track(
                            st,
                            snapshot,
                            source,
                            track_id,
                            headers,
                            resume_pos,
                            was_playing,
                            gen,
                        );
                        return true;
                    }
                }
            }

            let state_label = if st.playing {
                "playing"
            } else if st.eof_reached {
                "ended"
            } else if st.decoder.is_some()
                || st.native_atmos.is_some()
                || st.native_atmos_714.is_some()
            {
                "paused"
            } else {
                "idle"
            };
            emit_state_change(st, state_label);
        }
        EngineCommand::SetAtmosProfile(profile) => {
            st.atmos_profile = profile;
            storage::save_audio_prefs(st.atmos_engine_pref.as_str(), profile.as_str());
            if let Some(dec) = st.decoder.as_mut() {
                dec.set_atmos_profile(profile);
            }
            if let Ok(mut snap) = snapshot.lock() {
                snap.atmos_profile = profile.as_str();
            }
            let state_label = if st.playing {
                "playing"
            } else if st.eof_reached {
                "ended"
            } else if st.decoder.is_some()
                || st.native_atmos.is_some()
                || st.native_atmos_714.is_some()
            {
                "paused"
            } else {
                "idle"
            };
            emit_state_change(st, state_label);
        }
        EngineCommand::SetBitPerfect(enabled) => {
            st.bit_perfect = enabled;
            let is_dop = st.track_info.as_ref().is_some_and(|i| i.is_dop);
            st.dsp.set_bypass(enabled || is_dop);
            let exclusive = if let Some(out) = st.output.as_mut() {
                out.set_exclusive_requested(enabled);
                out.is_exclusive_active()
            } else {
                false
            };
            if let Ok(mut snap) = snapshot.lock() {
                snap.bit_perfect = enabled;
                snap.exclusive_mode = exclusive;
            }
        }
        EngineCommand::SelectOutputDevice(dev_id) => {
            st.selected_device = dev_id.clone();
            if st.native_atmos.is_none() && st.native_atmos_714.is_none() {
                if let Some(info) = &st.track_info {
                    let target_sr = info.output_sample_rate;
                    // Drop previous output first to release any CoreAudio Hog Mode cleanly.
                    st.output = None;
                    if let Ok(new_out) =
                        AudioOutput::open(dev_id.as_deref(), target_sr, st.bit_perfect)
                    {
                        st.resampler.configure(target_sr, new_out.sample_rate);
                        st.dsp.set_sample_rate(new_out.sample_rate);
                        st.dsp.trigger_fade_in();
                        new_out.set_playing(st.playing);
                        if let Ok(mut snap) = snapshot.lock() {
                            snap.output_device = Some(new_out.device_name.clone());
                            snap.output_device_type = Some(new_out.device_type.clone());
                            snap.output_max_sample_rate = Some(new_out.max_sample_rate);
                            snap.output_sample_rate = Some(new_out.sample_rate);
                            snap.exclusive_mode = new_out.is_exclusive_active();
                        }
                        st.output = Some(new_out);
                    }
                }
            }
        }
        EngineCommand::Shutdown => {
            return false;
        }
    }
    true
}

fn sync_snapshot(
    st: &WorkerState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
    state_label: &'static str,
) {
    let pos = current_position_sec(st);
    let dur = st.track_info.as_ref().and_then(|i| i.duration_sec);
    if let Ok(mut snap) = snapshot.lock() {
        snap.state = state_label;
        snap.loading = st.loading;
        snap.track_path = st.source.clone();
        snap.track_generation = st.track_generation;
        snap.position = pos;
        snap.position_sec = pos;
        snap.duration = dur;
        snap.duration_sec = dur;
        snap.buffered_bytes = st.metrics.buffered_bytes.load(Ordering::Relaxed);
        snap.total_bytes = st.metrics.total_bytes.load(Ordering::Relaxed);
        snap.atmos_engine = st.atmos_engine_pref.as_str();
        snap.atmos_profile = st.atmos_profile.as_str();
        snap.active_atmos_engine = st.active_atmos_engine.map(AtmosEnginePreference::as_str);
        snap.native_atmos_supported = detect_native_atmos_support();
        snap.exclusive_mode = st
            .output
            .as_ref()
            .is_some_and(|o| o.is_exclusive_active());
    }
}

fn emit_state_change(st: &WorkerState, state_label: &'static str) {
    let pos = current_position_sec(st);
    emit_state_change_at(st, state_label, pos);
}

fn emit_state_change_at(st: &WorkerState, state_label: &'static str, pos: f64) {
    let dur = st.track_info.as_ref().and_then(|i| i.duration_sec);
    emit_event(
        st,
        "stateChange",
        serde_json::json!({
            "state": state_label,
            "loading": st.loading,
            "position": pos,
            "positionSec": pos,
            "duration": dur,
            "durationSec": dur,
            "trackId": st.track_id.as_deref(),
            "trackPath": st.source.as_deref(),
            "trackGeneration": st.track_generation,
            "source": st.source.as_deref(),
            "atmosEngine": st.atmos_engine_pref.as_str(),
            "atmosProfile": st.atmos_profile.as_str(),
            "activeAtmosEngine": st.active_atmos_engine.map(AtmosEnginePreference::as_str),
            "nativeAtmosSupported": detect_native_atmos_support(),
        }),
    );
}

fn emit_progress(
    st: &WorkerState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
    state_label: &'static str,
) {
    let pos = current_position_sec(st);
    emit_progress_at(st, snapshot, state_label, pos);
}

fn emit_progress_at(
    st: &WorkerState,
    snapshot: &Arc<Mutex<EngineSnapshot>>,
    state_label: &'static str,
    pos: f64,
) {
    let dur = st.track_info.as_ref().and_then(|i| i.duration_sec);
    let buf_b = st.metrics.buffered_bytes.load(Ordering::Relaxed);
    let tot_b = st.metrics.total_bytes.load(Ordering::Relaxed);
    let played_f = st
        .output
        .as_ref()
        .map(|o| o.played_frames.load(Ordering::Relaxed))
        .unwrap_or(0);
    if let Ok(mut snap) = snapshot.lock() {
        snap.loading = st.loading;
        snap.track_path = st.source.clone();
        snap.track_generation = st.track_generation;
        snap.position = pos;
        snap.position_sec = pos;
        snap.duration = dur;
        snap.duration_sec = dur;
        snap.buffered_bytes = buf_b;
        snap.total_bytes = tot_b;
        snap.played_frames = played_f;
    }
    emit_event(
        st,
        "progress",
        serde_json::json!({
            "position": pos,
            "duration": dur,
            "state": state_label,
            "loading": st.loading,
            "trackId": st.track_id.as_deref(),
            "trackPath": st.source.as_deref(),
            "trackGeneration": st.track_generation,
            "positionSec": pos,
            "durationSec": dur,
            "source": st.source.as_deref(),
            "bufferedBytes": buf_b,
            "totalBytes": tot_b,
        }),
    );
}

fn emit_event(st: &WorkerState, event_name: &str, detail: serde_json::Value) {
    let (Some(origin), Some(proxy)) = (&st.origin, &st.proxy) else {
        return;
    };
    let payload = serde_json::json!({ "event": event_name, "detail": detail });
    if let Ok(encoded) = serde_json::to_string(&payload) {
        let source = format!(
            "if (typeof window.__voidAudioEvent === 'function') window.__voidAudioEvent({encoded});"
        );
        let _ = proxy.send_event(UserEvent::Script {
            origin: origin.clone(),
            source,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_track_switch_cancels_stale_generations() {
        let latest = AtomicU64::new(0);
        let g1 = latest.fetch_add(1, Ordering::SeqCst) + 1;
        let g2 = latest.fetch_add(1, Ordering::SeqCst) + 1;
        let g3 = latest.fetch_add(1, Ordering::SeqCst) + 1;

        assert!(is_stale_track_generation(&latest, g1));
        assert!(is_stale_track_generation(&latest, g2));
        assert!(!is_stale_track_generation(&latest, g3));
        assert!(!is_stale_track_generation(&latest, 0));
    }

    #[test]
    fn track_switch_immediately_resets_position_to_zero_and_sets_loading() {
        let snapshot = Arc::new(Mutex::new(EngineSnapshot {
            state: "playing",
            loading: false,
            source: Some("/music/01.mka".to_string()),
            track_path: Some("/music/01.mka".to_string()),
            track_id: Some("t1".to_string()),
            track_generation: 1,
            position: 142.5,
            position_sec: 142.5,
            duration: Some(260.0),
            duration_sec: Some(260.0),
            ..EngineSnapshot::default()
        }));

        reset_snapshot_for_track_loading(&snapshot, "/music/02.mka", Some("t2"), 2, 0.0);

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.state, "loading");
        assert!(snap.loading);
        assert_eq!(snap.source.as_deref(), Some("/music/02.mka"));
        assert_eq!(snap.track_path.as_deref(), Some("/music/02.mka"));
        assert_eq!(snap.track_id.as_deref(), Some("t2"));
        assert_eq!(snap.track_generation, 2);
        assert_eq!(snap.position, 0.0);
        assert_eq!(snap.position_sec, 0.0);
        assert!(snap.duration.is_none());
        assert!(snap.duration_sec.is_none());
    }
}
