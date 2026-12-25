pub(crate) mod decoder;
pub(crate) mod dsd;
pub(crate) mod dsp;
pub(crate) mod metadata;
pub(crate) mod output;
pub(crate) mod sidecar;
pub(crate) mod stream;

use self::{
    decoder::{ActiveDecoder, DecodedTrackInfo},
    dsp::{DspChain, EqBandSpec, StereoResampler},
    output::{AudioOutput, OutputDeviceInfo},
    sidecar::{AtmosRenderMode, CavernSupervisor},
    stream::{BufferMetrics, StreamSpec, DEFAULT_STREAM_CACHE_BYTES},
};
use crate::native_bridge::UserEvent;
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{
        atomic::Ordering,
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

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngineSnapshot {
    pub(crate) state: &'static str,
    pub(crate) source: Option<String>,
    pub(crate) track_id: Option<String>,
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
    pub(crate) atmos_object_count: u16,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        Self {
            state: "idle",
            source: None,
            track_id: None,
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
    SetBitPerfect(bool),
    SelectOutputDevice(Option<String>),
    Shutdown,
}

pub(crate) struct AudioEngine {
    tx: Mutex<Option<Sender<EngineCommand>>>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
}

static ENGINE: OnceLock<AudioEngine> = OnceLock::new();

impl AudioEngine {
    pub(crate) fn global() -> &'static Self {
        ENGINE.get_or_init(|| Self {
            tx: Mutex::new(None),
            snapshot: Arc::new(Mutex::new(EngineSnapshot::default())),
        })
    }

    pub(crate) fn send(&self, cmd: EngineCommand) -> Result<(), String> {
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
            std::thread::Builder::new()
                .name("void-audio-decode".into())
                .spawn(move || run_worker(rx, snapshot))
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
    track_info: Option<DecodedTrackInfo>,
    source: Option<String>,
    track_id: Option<String>,
    output: Option<AudioOutput>,
    dsp: DspChain,
    resampler: StereoResampler,
    metrics: Arc<BufferMetrics>,
    playing: bool,
    eof_reached: bool,
    bit_perfect: bool,
    atmos_mode: AtmosRenderMode,
    selected_device: Option<String>,
    origin: Option<String>,
    proxy: Option<EventLoopProxy<UserEvent>>,
    last_telemetry: Instant,
    last_device_check: Instant,
    decode_buf: Vec<f32>,
    resample_buf: Vec<f32>,
}

fn current_position_sec(st: &WorkerState) -> f64 {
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

fn run_worker(rx: Receiver<EngineCommand>, snapshot: Arc<Mutex<EngineSnapshot>>) {
    let mut st = WorkerState {
        decoder: None,
        track_info: None,
        source: None,
        track_id: None,
        output: None,
        dsp: DspChain::new(48_000),
        resampler: StereoResampler::new(48_000, 48_000),
        metrics: Arc::new(BufferMetrics::default()),
        playing: false,
        eof_reached: false,
        bit_perfect: false,
        atmos_mode: AtmosRenderMode::Binaural,
        selected_device: None,
        origin: None,
        proxy: None,
        last_telemetry: Instant::now(),
        last_device_check: Instant::now(),
        decode_buf: vec![0.0f32; DECODE_CHUNK_FRAMES * 2],
        resample_buf: Vec::with_capacity(DECODE_CHUNK_FRAMES * 4),
    };

    loop {
        // Stay awake while actively playing (including while draining the tail after EOF).
        // When paused or idle, block on the command channel -> 0% CPU usage.
        let cmd_opt = if st.playing && st.decoder.is_some() {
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
                            st.dsp.process_interleaved_stereo(&mut st.decode_buf[..raw_floats]);
                            raw_floats
                        };
                        if out_floats > 0 {
                            let mut offset = 0;
                            while offset < out_floats && st.playing {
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
                                        break;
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

        // Auto-detect OS default output device hot-swaps (e.g., plugging in headphones
        // or connecting Bluetooth) while playing on system default.
        if st.playing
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

    if let Some(dec) = &st.decoder {
        dec.stop_if_atmos();
    }
    st.output = None;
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
        } => {
            if let Some(prev) = st.decoder.take() {
                prev.stop_if_atmos();
            }
            // Drop any previous output before opening the new stream so CoreAudio
            // Hog Mode is released cleanly prior to hardware sample-rate switching.
            st.output = None;
            st.playing = false;
            st.eof_reached = false;
            st.origin = Some(origin);
            st.proxy = Some(proxy);
            st.source = Some(source.clone());
            st.track_id = track_id.or_else(|| Some(source.clone()));
            st.metrics = Arc::new(BufferMetrics::default());

            let supported_rates = AudioOutput::supported_rates(st.selected_device.as_deref());
            let spec = StreamSpec {
                source: source.clone(),
                headers,
                cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
            };

            match ActiveDecoder::open(
                &spec,
                Some(Arc::clone(&st.metrics)),
                st.bit_perfect,
                &supported_rates,
                st.atmos_mode,
            ) {
                Ok((mut dec, info)) => {
                    if start_sec > 0.0 {
                        let _ = dec.seek_sec(start_sec);
                    }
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
                            out.set_playing(true);

                            if let Ok(mut snap) = snapshot.lock() {
                                snap.source = st.source.clone();
                                snap.track_id = st.track_id.clone();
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
                                snap.played_frames = 0;
                                snap.position = start_sec;
                                snap.position_sec = start_sec;
                            }

                            st.output = Some(out);
                            st.decoder = Some(dec);
                            st.track_info = Some(info);
                            st.playing = true;
                            st.last_telemetry = Instant::now();
                            sync_snapshot(st, snapshot, "playing");
                            emit_state_change(st, "playing");
                            emit_progress(st, snapshot, "playing");
                        }
                        Err(err) => {
                            dec.stop_if_atmos();
                            sync_snapshot(st, snapshot, "error");
                            emit_state_change(st, "error");
                            emit_event(st, "error", serde_json::json!({ "message": err }));
                        }
                    }
                }
                Err(err) => {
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
        EngineCommand::Pause => {
            st.playing = false;
            if let Some(out) = &st.output {
                out.set_playing(false);
            }
            sync_snapshot(st, snapshot, "paused");
            emit_state_change(st, "paused");
            emit_progress(st, snapshot, "paused");
        }
        EngineCommand::Resume => {
            if st.decoder.is_some() && !st.eof_reached {
                st.dsp.trigger_fade_in();
                st.playing = true;
                st.last_telemetry = Instant::now();
                if let Some(out) = &st.output {
                    out.set_playing(true);
                }
                sync_snapshot(st, snapshot, "playing");
                emit_state_change(st, "playing");
                emit_progress(st, snapshot, "playing");
            }
        }
        EngineCommand::Stop => {
            st.playing = false;
            st.eof_reached = false;
            if let Some(out) = &st.output {
                out.set_playing(false);
            }
            if let Some(dec) = st.decoder.take() {
                dec.stop_if_atmos();
            }
            st.output = None;
            st.track_info = None;
            st.source = None;
            st.track_id = None;
            sync_snapshot(st, snapshot, "idle");
            emit_state_change(st, "idle");
        }
        EngineCommand::Seek(sec) => {
            if let Some(dec) = st.decoder.as_mut() {
                if dec.seek_sec(sec).is_ok() {
                    if let Some(out) = &st.output {
                        out.request_flush();
                    }
                    st.resampler.reset();
                    st.eof_reached = false;
                    st.dsp.trigger_fade_in();
                    st.last_telemetry = Instant::now();
                    let state_label = if st.playing { "playing" } else { "paused" };
                    let pos = dec.position_sec();
                    if let Ok(mut snap) = snapshot.lock() {
                        snap.position = pos;
                        snap.position_sec = pos;
                    }
                    emit_progress_at(st, snapshot, state_label, pos);
                }
            }
        }
        EngineCommand::SetVolume(vol) => {
            st.dsp.set_volume(vol);
            if let Ok(mut snap) = snapshot.lock() {
                snap.volume = vol.clamp(0.0, 1.0);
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
            let _ = CavernSupervisor::global().set_mode(mode, 1.0, 1.0);
            if let Ok(mut snap) = snapshot.lock() {
                snap.atmos_mode = mode.as_str();
            }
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
            if let Some(info) = &st.track_info {
                let target_sr = info.output_sample_rate;
                // Drop previous output first to release any CoreAudio Hog Mode cleanly.
                st.output = None;
                if let Ok(new_out) = AudioOutput::open(dev_id.as_deref(), target_sr, st.bit_perfect)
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
        snap.position = pos;
        snap.position_sec = pos;
        snap.duration = dur;
        snap.duration_sec = dur;
        snap.buffered_bytes = st.metrics.buffered_bytes.load(Ordering::Relaxed);
        snap.total_bytes = st.metrics.total_bytes.load(Ordering::Relaxed);
        snap.exclusive_mode = st
            .output
            .as_ref()
            .is_some_and(|o| o.is_exclusive_active());
    }
}

fn emit_state_change(st: &WorkerState, state_label: &'static str) {
    let pos = current_position_sec(st);
    let dur = st.track_info.as_ref().and_then(|i| i.duration_sec);
    emit_event(
        st,
        "stateChange",
        serde_json::json!({
            "state": state_label,
            "position": pos,
            "positionSec": pos,
            "duration": dur,
            "durationSec": dur,
            "trackId": st.track_id.as_deref(),
            "source": st.source.as_deref(),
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
            "trackId": st.track_id.as_deref(),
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
