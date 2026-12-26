use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, SampleFormat, SampleRate, Stream, StreamConfig,
};
use ringbuf::{
    traits::{Consumer, Observer, Producer, Split},
    HeapCons, HeapProd, HeapRb,
};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

/// Ring buffer duration (~1.8 seconds of stereo PCM) — keeps RAM under ~1.4 MiB
/// even at 192 kHz while absorbing network/GC jitter cleanly.
const RING_BUFFER_NUM: usize = 9;
const RING_BUFFER_DEN: usize = 5;

const STANDARD_RATES: &[u32] = &[
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutputDeviceInfo {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) device_type: String,
    pub(crate) is_default: bool,
    pub(crate) max_sample_rate: u32,
    pub(crate) supported_sample_rates: Vec<u32>,
}

/// Real-time audio output handle.
/// The `cpal` callback thread ONLY reads from the pre-allocated lock-free SPSC
/// ring buffer (`HeapCons<f32>`) and atomic flags—zero locks, zero allocations.
pub(crate) struct AudioOutput {
    stream: Stream,
    pub(crate) sample_rate: u32,
    pub(crate) max_sample_rate: u32,
    pub(crate) device_name: String,
    pub(crate) device_type: String,
    pub(crate) producer: HeapProd<f32>,
    pub(crate) playing: Arc<AtomicBool>,
    pub(crate) flush_requested: Arc<AtomicBool>,
    pub(crate) played_frames: Arc<AtomicU64>,
    exclusive_requested: bool,
    #[cfg(target_os = "macos")]
    hog_guard: Mutex<macos_coreaudio::CoreAudioHogGuard>,
    #[cfg(not(target_os = "macos"))]
    hog_guard: Mutex<()>,
}

impl AudioOutput {
    pub(crate) fn list_devices() -> Vec<OutputDeviceInfo> {
        let host = cpal::default_host();
        let default_name = host
            .default_output_device()
            .and_then(|d| d.name().ok())
            .unwrap_or_default();

        let Ok(devices) = host.output_devices() else {
            return Vec::new();
        };

        let mut list = Vec::new();
        for (idx, dev) in devices.enumerate() {
            let name = dev.name().unwrap_or_else(|_| format!("Output Device {idx}"));
            let rates = supported_rates_for_device(&dev, &name);
            let max_sample_rate = rates.iter().copied().max().unwrap_or(48_000);
            let device_type = detect_device_type(&name);
            list.push(OutputDeviceInfo {
                id: name.clone(),
                is_default: !default_name.is_empty() && name == default_name,
                name,
                device_type,
                max_sample_rate,
                supported_sample_rates: rates,
            });
        }
        list
    }

    pub(crate) fn current_default_device_name() -> Option<String> {
        cpal::default_host()
            .default_output_device()
            .and_then(|d| d.name().ok())
    }

    pub(crate) fn supported_rates(device_id: Option<&str>) -> Vec<u32> {
        let host = cpal::default_host();
        let dev = select_device(&host, device_id).or_else(|| host.default_output_device());
        dev.map(|d| {
            let name = d.name().unwrap_or_default();
            supported_rates_for_device(&d, &name)
        })
        .unwrap_or_else(|| vec![44_100, 48_000])
    }

    pub(crate) fn open(
        device_id: Option<&str>,
        requested_rate: u32,
        bit_perfect: bool,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = select_device(&host, device_id)
            .or_else(|| host.default_output_device())
            .ok_or_else(|| "No audio output device is available.".to_string())?;
        let device_name = device.name().unwrap_or_else(|_| "Default Output".to_string());
        let device_type = detect_device_type(&device_name);
        let supported = supported_rates_for_device(&device, &device_name);
        let max_sample_rate = supported.iter().copied().max().unwrap_or(48_000);
        let target_rate = select_optimal_sample_rate(requested_rate, &supported);

        // On macOS, proactively switch CoreAudio hardware nominal sample rate to
        // `target_rate` (Audirvana-style) before opening the cpal stream, and prepare
        // optional Exclusive (Hog) Mode when `bit_perfect` is enabled on non-Bluetooth devices.
        let exclusive_requested = bit_perfect && is_exclusive_mode_eligible(&device_type);
        #[cfg(target_os = "macos")]
        let hog_guard = {
            let mut guard = macos_coreaudio::CoreAudioHogGuard::for_device_name(&device_name);
            if let Some(ca_id) = guard.device_id() {
                let _ = macos_coreaudio::try_set_nominal_sample_rate(ca_id, target_rate);
            }
            if exclusive_requested {
                guard.engage();
            }
            Mutex::new(guard)
        };
        #[cfg(not(target_os = "macos"))]
        let hog_guard = Mutex::new(());

        let (config, sample_format) = choose_stream_config(&device, target_rate)?;
        let actual_rate = config.sample_rate.0;
        let out_channels = config.channels as usize;

        // Pre-allocate lock-free SPSC ring buffer (~1.8s of stereo f32 samples).
        let capacity_floats = ((actual_rate as usize) * 2 * RING_BUFFER_NUM / RING_BUFFER_DEN)
            .max(16_384)
            & !1;
        let rb = HeapRb::<f32>::new(capacity_floats);
        let (producer, consumer) = rb.split();

        let playing = Arc::new(AtomicBool::new(false));
        let flush_requested = Arc::new(AtomicBool::new(false));
        let played_frames = Arc::new(AtomicU64::new(0));

        let stream = build_cpal_stream(
            &device,
            &config,
            sample_format,
            out_channels,
            consumer,
            Arc::clone(&playing),
            Arc::clone(&flush_requested),
            Arc::clone(&played_frames),
        )?;
        stream
            .play()
            .map_err(|e| format!("Failed to start audio output stream: {e}"))?;

        Ok(Self {
            stream,
            sample_rate: actual_rate,
            max_sample_rate,
            device_name,
            device_type,
            producer,
            playing,
            flush_requested,
            played_frames,
            exclusive_requested,
            hog_guard,
        })
    }

    pub(crate) fn is_exclusive_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.hog_guard
                .lock()
                .map(|g| g.is_engaged())
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = &self.hog_guard;
            false
        }
    }

    pub(crate) fn set_exclusive_requested(&mut self, enabled: bool) {
        self.exclusive_requested = enabled && is_exclusive_mode_eligible(&self.device_type);
        #[cfg(target_os = "macos")]
        if let Ok(mut guard) = self.hog_guard.lock() {
            if self.exclusive_requested && self.playing.load(Ordering::Acquire) {
                guard.engage();
            } else {
                guard.release();
            }
        }
    }

    /// Pushes interleaved stereo `f32` samples into the lock-free ring buffer.
    /// Returns how many floats were accepted.
    pub(crate) fn push_stereo(&mut self, samples: &[f32]) -> usize {
        self.producer.push_slice(samples)
    }

    pub(crate) fn vacant_floats(&self) -> usize {
        self.producer.vacant_len()
    }

    pub(crate) fn occupied_frames(&self) -> usize {
        self.producer.occupied_len() / 2
    }

    /// Signals the audio callback to discard any queued pre-seek samples on the next tick.
    pub(crate) fn request_flush(&self) {
        self.flush_requested.store(true, Ordering::Release);
    }

    pub(crate) fn set_playing(&self, is_playing: bool) {
        self.playing.store(is_playing, Ordering::Release);
        if is_playing {
            #[cfg(target_os = "macos")]
            if self.exclusive_requested {
                if let Ok(mut guard) = self.hog_guard.lock() {
                    guard.engage();
                }
            }
            let _ = self.stream.play();
        } else {
            let _ = self.stream.pause();
            // Always release CoreAudio Hog Mode on pause/stop so system audio is never muted.
            #[cfg(target_os = "macos")]
            if let Ok(mut guard) = self.hog_guard.lock() {
                guard.release();
            }
        }
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.playing.store(false, Ordering::Release);
        let _ = self.stream.pause();
        #[cfg(target_os = "macos")]
        if let Ok(mut guard) = self.hog_guard.lock() {
            guard.release();
        }
    }
}

/// Audirvana-style optimal target sample rate selection:
/// 1. Exact match (preferred): zero resampling when the device natively supports `requested_rate`.
/// 2. Exceeds device ceiling (e.g., DSD / 192 kHz on a 96 kHz MacBook or 48 kHz Bluetooth):
///    prefers the highest native integer divisor in the same rate family >= 88.2 kHz (e.g., 88.2 kHz
///    for 176.4 kHz, 96 kHz for 192 kHz), otherwise the device's highest native ceiling.
/// 3. Below device ceiling but not directly listed (e.g., 88.2 kHz on a `[44.1k, 48k, 96k]` device):
///    picks the lowest native rate strictly above `requested_rate` (e.g., 96 kHz) to preserve full bandwidth.
pub(crate) fn select_optimal_sample_rate(requested_rate: u32, supported_rates: &[u32]) -> u32 {
    if supported_rates.is_empty() {
        return requested_rate.clamp(44_100, 48_000);
    }
    if supported_rates.contains(&requested_rate) {
        return requested_rate;
    }

    let mut sorted: Vec<u32> = supported_rates.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let max_rate = *sorted.last().unwrap_or(&48_000);

    if requested_rate > max_rate {
        // Prefer high integer divisor in the same clock family (44.1k or 48k) if >= 88.2 kHz
        if requested_rate % 44_100 == 0 {
            if let Some(&r) = sorted
                .iter()
                .rev()
                .find(|&&r| r >= 88_200 && r % 44_100 == 0 && requested_rate % r == 0)
            {
                return r;
            }
        } else if requested_rate % 48_000 == 0 {
            if let Some(&r) = sorted
                .iter()
                .rev()
                .find(|&&r| r >= 96_000 && r % 48_000 == 0 && requested_rate % r == 0)
            {
                return r;
            }
        }
        return max_rate;
    }

    // Requested rate is below max_rate but not directly listed: pick lowest rate above requested.
    sorted
        .iter()
        .copied()
        .find(|&r| r > requested_rate)
        .unwrap_or(max_rate)
}

pub(crate) fn is_exclusive_mode_eligible(device_type: &str) -> bool {
    device_type != "bluetooth" && device_type != "airplay"
}

pub(crate) fn classify_device_type(transport_fourcc: Option<[u8; 4]>, name: &str) -> &'static str {
    if let Some(bytes) = transport_fourcc {
        match &bytes {
            b"blue" | b"blea" => return "bluetooth",
            b"bltn" => return "built_in",
            b"usb " | b"thun" | b"hdmi" | b"dprt" | b"fire" => return "usb_dac",
            b"airp" => return "airplay",
            b"virt" | b"grup" => return "virtual",
            _ => {}
        }
    }
    infer_device_type_from_name(name)
}

fn detect_device_type(device_name: &str) -> String {
    #[cfg(target_os = "macos")]
    {
        let transport = macos_coreaudio::transport_type_for_name(device_name);
        return classify_device_type(transport, device_name).to_string();
    }
    #[cfg(not(target_os = "macos"))]
    {
        classify_device_type(None, device_name).to_string()
    }
}

fn infer_device_type_from_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    // Check wired USB-C / external DACs and built-in 3.5mm jack FIRST so wired
    // headsets (e.g. "Apple USB-C to 3.5 mm Headphone Jack Adapter", "USB-C Headset",
    // "External Headphones", or wired USB-C Bose/Beats) are NEVER misclassified as bluetooth.
    if lower.contains("usb")
        || lower.contains("dac")
        || lower.contains("fiio")
        || lower.contains("ifi")
        || lower.contains("topping")
        || lower.contains("schiit")
        || lower.contains("focusrite")
        || lower.contains("scarlett")
        || lower.contains("moondrop")
        || lower.contains("3.5 mm")
        || lower.contains("3.5mm")
        || lower.contains("headphone jack")
    {
        "usb_dac"
    } else if lower.contains("external headphones")
        || lower.contains("macbook")
        || lower.contains("built-in")
        || lower.contains("speakers")
        || lower.contains("realtek")
        || lower.contains("line out")
    {
        "built_in"
    } else if lower.contains("airpods")
        || lower.contains("bluetooth")
        || lower.contains("buds")
        || lower.contains("wh-1000")
        || lower.contains("wf-1000")
        || lower.contains("bose")
        || lower.contains("beats")
        || lower.contains("hands-free")
    {
        "bluetooth"
    } else if lower.contains("airplay") || lower.contains("homepod") {
        "airplay"
    } else if lower.contains("blackhole") || lower.contains("virtual") || lower.contains("aggregate") {
        "virtual"
    } else {
        "external"
    }
}

fn select_device(host: &cpal::Host, device_id: Option<&str>) -> Option<Device> {
    let target = device_id?.trim();
    if target.is_empty() || target.eq_ignore_ascii_case("default") {
        return host.default_output_device();
    }
    host.output_devices()
        .ok()?
        .find(|d| d.name().ok().as_deref() == Some(target))
}

fn supported_rates_for_device(device: &Device, device_name: &str) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        if let Some(ca_rates) = macos_coreaudio::supported_rates_for_name(device_name) {
            if !ca_rates.is_empty() {
                return ca_rates;
            }
        }
    }
    let _ = device_name;

    let Ok(configs) = device.supported_output_configs() else {
        return vec![44_100, 48_000];
    };
    let mut rates = Vec::new();
    for cfg in configs {
        let min = cfg.min_sample_rate().0;
        let max = cfg.max_sample_rate().0;
        for &r in STANDARD_RATES {
            if r >= min && r <= max && !rates.contains(&r) {
                rates.push(r);
            }
        }
    }
    rates.sort_unstable();
    if rates.is_empty() {
        vec![44_100, 48_000]
    } else {
        rates
    }
}

fn choose_stream_config(
    device: &Device,
    requested_rate: u32,
) -> Result<(StreamConfig, SampleFormat), String> {
    if let Ok(configs) = device.supported_output_configs() {
        let mut best: Option<(StreamConfig, SampleFormat, i64)> = None;
        for range in configs {
            if range.channels() < 2 {
                continue;
            }
            let min = range.min_sample_rate().0;
            let max = range.max_sample_rate().0;
            let chosen_rate = requested_rate.clamp(min, max);
            let rate_penalty = (chosen_rate as i64 - requested_rate as i64).abs() * 10;
            let fmt_penalty = match range.sample_format() {
                SampleFormat::F32 => 0,
                SampleFormat::I32 => 1,
                SampleFormat::I16 => 2,
                _ => 5,
            };
            let ch_penalty = (range.channels() as i64 - 2).abs() * 3;
            let score = rate_penalty + fmt_penalty + ch_penalty;
            if best.as_ref().is_none_or(|(_, _, s)| score < *s) {
                best = Some((
                    range.with_sample_rate(SampleRate(chosen_rate)).into(),
                    range.sample_format(),
                    score,
                ));
            }
        }
        if let Some((cfg, fmt, _)) = best {
            return Ok((cfg, fmt));
        }
    }

    let default = device
        .default_output_config()
        .map_err(|e| format!("Could not query default output config: {e}"))?;
    let fmt = default.sample_format();
    Ok((default.into(), fmt))
}

#[allow(clippy::too_many_arguments)]
fn build_cpal_stream(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    out_channels: usize,
    mut consumer: HeapCons<f32>,
    playing: Arc<AtomicBool>,
    flush_requested: Arc<AtomicBool>,
    played_frames: Arc<AtomicU64>,
) -> Result<Stream, String> {
    let err_fn = |err| {
        eprintln!("[void-audio] output stream error: {err}");
    };

    match format {
        SampleFormat::F32 => device
            .build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    fill_callback_f32(
                        data,
                        out_channels,
                        &mut consumer,
                        &playing,
                        &flush_requested,
                        &played_frames,
                    );
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("Failed to build f32 output stream: {e}")),
        SampleFormat::I16 => device
            .build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    fill_callback_i16(
                        data,
                        out_channels,
                        &mut consumer,
                        &playing,
                        &flush_requested,
                        &played_frames,
                    );
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("Failed to build i16 output stream: {e}")),
        SampleFormat::I32 => device
            .build_output_stream(
                config,
                move |data: &mut [i32], _| {
                    fill_callback_i32(
                        data,
                        out_channels,
                        &mut consumer,
                        &playing,
                        &flush_requested,
                        &played_frames,
                    );
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("Failed to build i32 output stream: {e}")),
        other => Err(format!("Unsupported output sample format: {other:?}")),
    }
}

/// Strictly lock-free, zero-allocation real-time f32 audio callback.
#[inline]
fn fill_callback_f32(
    data: &mut [f32],
    out_channels: usize,
    consumer: &mut HeapCons<f32>,
    playing: &AtomicBool,
    flush_requested: &AtomicBool,
    played_frames: &AtomicU64,
) {
    if flush_requested.swap(false, Ordering::AcqRel) {
        consumer.clear();
    }
    if !playing.load(Ordering::Acquire) {
        data.fill(0.0);
        return;
    }

    if out_channels == 2 {
        let popped = consumer.pop_slice(data);
        if popped < data.len() {
            data[popped..].fill(0.0);
        }
        played_frames.fetch_add((popped / 2) as u64, Ordering::Relaxed);
        return;
    }

    let mut frames_consumed = 0u64;
    for frame in data.chunks_exact_mut(out_channels) {
        let l = consumer.try_pop().unwrap_or(0.0);
        let r = consumer.try_pop().unwrap_or(0.0);
        frame[0] = l;
        if out_channels > 1 {
            frame[1] = r;
        }
        for extra in &mut frame[2..] {
            *extra = 0.0;
        }
        frames_consumed += 1;
    }
    played_frames.fetch_add(frames_consumed, Ordering::Relaxed);
}

#[inline]
fn fill_callback_i16(
    data: &mut [i16],
    out_channels: usize,
    consumer: &mut HeapCons<f32>,
    playing: &AtomicBool,
    flush_requested: &AtomicBool,
    played_frames: &AtomicU64,
) {
    if flush_requested.swap(false, Ordering::AcqRel) {
        consumer.clear();
    }
    if !playing.load(Ordering::Acquire) {
        data.fill(0);
        return;
    }
    let mut frames = 0u64;
    for frame in data.chunks_exact_mut(out_channels) {
        let l = consumer.try_pop().unwrap_or(0.0).clamp(-1.0, 1.0);
        let r = consumer.try_pop().unwrap_or(0.0).clamp(-1.0, 1.0);
        frame[0] = (l * 32_767.0) as i16;
        if out_channels > 1 {
            frame[1] = (r * 32_767.0) as i16;
        }
        for extra in &mut frame[2..] {
            *extra = 0;
        }
        frames += 1;
    }
    played_frames.fetch_add(frames, Ordering::Relaxed);
}

#[inline]
fn fill_callback_i32(
    data: &mut [i32],
    out_channels: usize,
    consumer: &mut HeapCons<f32>,
    playing: &AtomicBool,
    flush_requested: &AtomicBool,
    played_frames: &AtomicU64,
) {
    if flush_requested.swap(false, Ordering::AcqRel) {
        consumer.clear();
    }
    if !playing.load(Ordering::Acquire) {
        data.fill(0);
        return;
    }
    let mut frames = 0u64;
    for frame in data.chunks_exact_mut(out_channels) {
        let l = consumer.try_pop().unwrap_or(0.0).clamp(-1.0, 1.0);
        let r = consumer.try_pop().unwrap_or(0.0).clamp(-1.0, 1.0);
        frame[0] = (l * 2_147_483_647.0) as i32;
        if out_channels > 1 {
            frame[1] = (r * 2_147_483_647.0) as i32;
        }
        for extra in &mut frame[2..] {
            *extra = 0;
        }
        frames += 1;
    }
    played_frames.fetch_add(frames, Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
mod macos_coreaudio {
    use super::STANDARD_RATES;
    use std::{
        ffi::{c_char, c_void, CStr},
        mem, ptr,
        time::Duration,
    };

    type AudioObjectID = u32;
    type AudioDeviceID = u32;
    type OSStatus = i32;

    const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
    const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 = u32::from_be_bytes(*b"dOut");
    const K_AUDIO_OBJECT_PROPERTY_NAME: u32 = u32::from_be_bytes(*b"lnam");
    const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: u32 = u32::from_be_bytes(*b"nsrt");
    const K_AUDIO_DEVICE_PROPERTY_AVAILABLE_NOMINAL_SAMPLE_RATES: u32 =
        u32::from_be_bytes(*b"nsr#");
    const K_AUDIO_DEVICE_PROPERTY_HOG_MODE: u32 = u32::from_be_bytes(*b"oink");
    const K_AUDIO_DEVICE_PROPERTY_TRANSPORT_TYPE: u32 = u32::from_be_bytes(*b"tran");

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioObjectPropertyAddress {
        m_selector: u32,
        m_scope: u32,
        m_element: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AudioValueRange {
        m_minimum: f64,
        m_maximum: f64,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectGetPropertyDataSize(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            out_data_size: *mut u32,
        ) -> OSStatus;

        fn AudioObjectGetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OSStatus;

        fn AudioObjectSetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> OSStatus;

        fn AudioObjectIsPropertySettable(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            out_is_settable: *mut u8,
        ) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    /// RAII guard for macOS CoreAudio Exclusive (Hog) Mode (`kAudioDevicePropertyHogMode`).
    /// Guarantees Hog Mode is always released on Pause, Stop, device switch, or Drop.
    pub(super) struct CoreAudioHogGuard {
        device_id: Option<AudioDeviceID>,
        engaged: bool,
    }

    impl CoreAudioHogGuard {
        pub(super) fn for_device_name(name: &str) -> Self {
            Self {
                device_id: find_device_id_by_name(name).or_else(default_output_device_id),
                engaged: false,
            }
        }

        pub(super) fn device_id(&self) -> Option<AudioDeviceID> {
            self.device_id
        }

        pub(super) fn is_engaged(&self) -> bool {
            self.engaged
        }

        pub(super) fn engage(&mut self) {
            if self.engaged {
                return;
            }
            let Some(dev_id) = self.device_id else {
                return;
            };
            let addr = AudioObjectPropertyAddress {
                m_selector: K_AUDIO_DEVICE_PROPERTY_HOG_MODE,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
            };
            let mut settable: u8 = 0;
            let ok_settable = unsafe { AudioObjectIsPropertySettable(dev_id, &addr, &mut settable) };
            if ok_settable != 0 || settable == 0 {
                return;
            }

            let my_pid = std::process::id() as i32;
            let mut current_pid: i32 = -1;
            let mut size = mem::size_of::<i32>() as u32;
            let _ = unsafe {
                AudioObjectGetPropertyData(
                    dev_id,
                    &addr,
                    0,
                    ptr::null(),
                    &mut size,
                    (&mut current_pid as *mut i32).cast(),
                )
            };
            if current_pid != -1 && current_pid != my_pid {
                // Another app already owns Hog Mode — stay safely in shared mode.
                return;
            }

            let status = unsafe {
                AudioObjectSetPropertyData(
                    dev_id,
                    &addr,
                    0,
                    ptr::null(),
                    mem::size_of::<i32>() as u32,
                    (&my_pid as *const i32).cast(),
                )
            };
            if status == 0 {
                self.engaged = true;
            }
        }

        pub(super) fn release(&mut self) {
            if !self.engaged {
                return;
            }
            if let Some(dev_id) = self.device_id {
                let addr = AudioObjectPropertyAddress {
                    m_selector: K_AUDIO_DEVICE_PROPERTY_HOG_MODE,
                    m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                    m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
                };
                let release_pid: i32 = -1;
                let _ = unsafe {
                    AudioObjectSetPropertyData(
                        dev_id,
                        &addr,
                        0,
                        ptr::null(),
                        mem::size_of::<i32>() as u32,
                        (&release_pid as *const i32).cast(),
                    )
                };
            }
            self.engaged = false;
        }
    }

    impl Drop for CoreAudioHogGuard {
        fn drop(&mut self) {
            self.release();
        }
    }

    /// Switches a CoreAudio output device's hardware nominal sample rate if settable,
    /// waiting briefly for the hardware clock to lock. Returns the settled rate in Hz.
    pub(super) fn try_set_nominal_sample_rate(dev_id: AudioDeviceID, target_hz: u32) -> Option<u32> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let current = get_nominal_sample_rate(dev_id)?;
        if (current - target_hz as f64).abs() < 1.0 {
            return Some(current.round() as u32);
        }

        let mut settable: u8 = 0;
        let ok = unsafe { AudioObjectIsPropertySettable(dev_id, &addr, &mut settable) };
        if ok != 0 || settable == 0 {
            return Some(current.round() as u32);
        }

        let desired = target_hz as f64;
        let status = unsafe {
            AudioObjectSetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                mem::size_of::<f64>() as u32,
                (&desired as *const f64).cast(),
            )
        };
        if status != 0 {
            return Some(current.round() as u32);
        }

        // CoreAudio clock switches complete asynchronously; poll up to 150 ms.
        for _ in 0..10 {
            if let Some(now) = get_nominal_sample_rate(dev_id) {
                if (now - desired).abs() < 1.0 {
                    return Some(now.round() as u32);
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        get_nominal_sample_rate(dev_id).map(|r| r.round() as u32)
    }

    pub(super) fn supported_rates_for_name(name: &str) -> Option<Vec<u32>> {
        let dev_id = find_device_id_by_name(name)?;
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_AVAILABLE_NOMINAL_SAMPLE_RATES,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut size: u32 = 0;
        let mut status =
            unsafe { AudioObjectGetPropertyDataSize(dev_id, &addr, 0, ptr::null(), &mut size) };
        let use_addr = if status == 0 && size > 0 {
            addr
        } else {
            let global = AudioObjectPropertyAddress {
                m_selector: K_AUDIO_DEVICE_PROPERTY_AVAILABLE_NOMINAL_SAMPLE_RATES,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
            };
            status = unsafe {
                AudioObjectGetPropertyDataSize(dev_id, &global, 0, ptr::null(), &mut size)
            };
            if status != 0 || size == 0 {
                return None;
            }
            global
        };

        let count = size as usize / mem::size_of::<AudioValueRange>();
        if count == 0 {
            return None;
        }
        let mut ranges = vec![AudioValueRange::default(); count];
        let status = unsafe {
            AudioObjectGetPropertyData(
                dev_id,
                &use_addr,
                0,
                ptr::null(),
                &mut size,
                ranges.as_mut_ptr().cast(),
            )
        };
        if status != 0 {
            return None;
        }

        let mut rates = Vec::new();
        for range in ranges {
            for &r in STANDARD_RATES {
                let rf = r as f64;
                if rf + 1.0 >= range.m_minimum && rf - 1.0 <= range.m_maximum && !rates.contains(&r)
                {
                    rates.push(r);
                }
            }
        }
        rates.sort_unstable();
        if rates.is_empty() {
            None
        } else {
            Some(rates)
        }
    }

    pub(super) fn transport_type_for_name(name: &str) -> Option<[u8; 4]> {
        let dev_id = find_device_id_by_name(name)?;
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_TRANSPORT_TYPE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut transport: u32 = 0;
        let mut size = mem::size_of::<u32>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut transport as *mut u32).cast(),
            )
        };
        if status != 0 {
            return None;
        }
        Some(transport.to_be_bytes())
    }

    fn get_nominal_sample_rate(dev_id: AudioDeviceID) -> Option<f64> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut rate: f64 = 0.0;
        let mut size = mem::size_of::<f64>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut rate as *mut f64).cast(),
            )
        };
        if status == 0 && rate > 0.0 {
            Some(rate)
        } else {
            None
        }
    }

    fn default_output_device_id() -> Option<AudioDeviceID> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut dev_id: AudioDeviceID = 0;
        let mut size = mem::size_of::<AudioDeviceID>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut dev_id as *mut AudioDeviceID).cast(),
            )
        };
        if status == 0 && dev_id != 0 {
            Some(dev_id)
        } else {
            None
        }
    }

    fn find_device_id_by_name(target_name: &str) -> Option<AudioDeviceID> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut size: u32 = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
            )
        };
        if status != 0 || size == 0 {
            return None;
        }
        let count = size as usize / mem::size_of::<AudioDeviceID>();
        let mut ids = vec![0u32; count];
        let status = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
                ids.as_mut_ptr().cast(),
            )
        };
        if status != 0 {
            return None;
        }

        for id in ids {
            if let Some(dev_name) = get_device_name(id) {
                if dev_name == target_name {
                    return Some(id);
                }
            }
        }
        None
    }

    fn get_device_name(dev_id: AudioDeviceID) -> Option<String> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_OBJECT_PROPERTY_NAME,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut cf_str: *const c_void = ptr::null();
        let mut size = mem::size_of::<*const c_void>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut cf_str as *mut *const c_void).cast(),
            )
        };
        if status != 0 || cf_str.is_null() {
            return None;
        }
        let mut buf = [0 as c_char; 256];
        let ok = unsafe {
            CFStringGetCString(
                cf_str,
                buf.as_mut_ptr(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        unsafe { CFRelease(cf_str) };
        if ok == 0 {
            return None;
        }
        let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
        cstr.to_str().ok().map(ToOwned::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_callback_is_lock_free_and_zero_fills_underrun() {
        let rb = HeapRb::<f32>::new(16);
        let (mut prod, mut cons) = rb.split();
        prod.push_slice(&[0.25, -0.25, 0.5, -0.5]);

        let playing = AtomicBool::new(true);
        let flush = AtomicBool::new(false);
        let played = AtomicU64::new(0);
        let mut out = [99.0f32; 8];
        fill_callback_f32(&mut out, 2, &mut cons, &playing, &flush, &played);
        assert_eq!(out, [0.25, -0.25, 0.5, -0.5, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(played.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn selects_optimal_sample_rate_for_macbook_bluetooth_and_dac() {
        let macbook = [44_100, 48_000, 88_200, 96_000];
        let macbook_no_88k = [44_100, 48_000, 96_000];
        let bluetooth = [44_100, 48_000];
        let usb_dac = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000];

        // Exact matches (zero resampling)
        assert_eq!(select_optimal_sample_rate(44_100, &macbook), 44_100);
        assert_eq!(select_optimal_sample_rate(88_200, &macbook), 88_200);
        assert_eq!(select_optimal_sample_rate(192_000, &usb_dac), 192_000);

        // DSD 88.2 kHz on MacBook without 88.2k -> 96 kHz (preserves full bandwidth)
        assert_eq!(select_optimal_sample_rate(88_200, &macbook_no_88k), 96_000);

        // DSD 88.2 kHz & Hi-Res 192 kHz on Bluetooth headset -> 48 kHz ceiling
        assert_eq!(select_optimal_sample_rate(88_200, &bluetooth), 48_000);
        assert_eq!(select_optimal_sample_rate(192_000, &bluetooth), 48_000);

        // Hi-Res 176.4 kHz on 96 kHz MacBook -> prefers exact 2x integer divisor 88.2 kHz
        assert_eq!(select_optimal_sample_rate(176_400, &macbook), 88_200);
        // Hi-Res 192 kHz on 96 kHz MacBook -> exact 2x integer divisor 96 kHz
        assert_eq!(select_optimal_sample_rate(192_000, &macbook), 96_000);
    }

    #[test]
    fn classifies_wired_headsets_and_dacs_without_bluetooth_false_positives() {
        // macOS built-in 3.5mm jack ("External Headphones", transport 'bltn')
        let jack_with_transport = classify_device_type(Some(*b"bltn"), "External Headphones");
        let jack_by_name = classify_device_type(None, "External Headphones");
        assert_eq!(jack_with_transport, "built_in");
        assert_eq!(jack_by_name, "built_in");
        assert!(is_exclusive_mode_eligible(jack_with_transport));
        assert_eq!(
            select_optimal_sample_rate(96_000, &[44_100, 48_000, 88_200, 96_000]),
            96_000
        );

        // Wired USB-C headsets & USB DACs (transport 'usb ')
        for name in [
            "USB-C Headset",
            "Apple USB-C to 3.5 mm Headphone Jack Adapter",
            "Beats USB-C Audio",
            "FiiO K7 DAC",
        ] {
            let with_transport = classify_device_type(Some(*b"usb "), name);
            let by_name = classify_device_type(None, name);
            assert_eq!(with_transport, "usb_dac", "{name} (transport)");
            assert_eq!(by_name, "usb_dac", "{name} (name)");
            assert!(is_exclusive_mode_eligible(with_transport));
        }
        assert_eq!(
            select_optimal_sample_rate(
                192_000,
                &[44_100, 48_000, 88_200, 96_000, 176_400, 192_000]
            ),
            192_000
        );

        // True Bluetooth headsets must stay classified as bluetooth and ineligible for Hog Mode
        assert_eq!(classify_device_type(Some(*b"blue"), "AirPods Pro"), "bluetooth");
        assert_eq!(classify_device_type(None, "WH-1000XM5"), "bluetooth");
        assert!(!is_exclusive_mode_eligible("bluetooth"));
    }
}
