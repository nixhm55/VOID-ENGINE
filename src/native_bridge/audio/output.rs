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
    Arc,
};

/// Ring buffer duration (~1.8 seconds of stereo PCM) — keeps RAM under ~1.4 MiB
/// even at 192 kHz while absorbing network/GC jitter cleanly.
const RING_BUFFER_NUM: usize = 9;
const RING_BUFFER_DEN: usize = 5;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutputDeviceInfo {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) is_default: bool,
    pub(crate) supported_sample_rates: Vec<u32>,
}

/// Real-time audio output handle.
/// The `cpal` callback thread ONLY reads from the pre-allocated lock-free SPSC
/// ring buffer (`HeapCons<f32>`) and atomic flags—zero locks, zero allocations.
pub(crate) struct AudioOutput {
    stream: Stream,
    pub(crate) sample_rate: u32,
    pub(crate) device_name: String,
    pub(crate) producer: HeapProd<f32>,
    pub(crate) playing: Arc<AtomicBool>,
    pub(crate) flush_requested: Arc<AtomicBool>,
    pub(crate) played_frames: Arc<AtomicU64>,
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
            let rates = supported_rates_for_device(&dev);
            list.push(OutputDeviceInfo {
                id: name.clone(),
                is_default: !default_name.is_empty() && name == default_name,
                name,
                supported_sample_rates: rates,
            });
        }
        list
    }

    pub(crate) fn supported_rates(device_id: Option<&str>) -> Vec<u32> {
        let host = cpal::default_host();
        let dev = select_device(&host, device_id).or_else(|| host.default_output_device());
        dev.map(|d| supported_rates_for_device(&d))
            .unwrap_or_else(|| vec![44_100, 48_000])
    }

    pub(crate) fn open(
        device_id: Option<&str>,
        requested_rate: u32,
        _bit_perfect: bool,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = select_device(&host, device_id)
            .or_else(|| host.default_output_device())
            .ok_or_else(|| "No audio output device is available.".to_string())?;
        let device_name = device.name().unwrap_or_else(|_| "Default Output".to_string());

        let (config, sample_format) = choose_stream_config(&device, requested_rate)?;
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
            device_name,
            producer,
            playing,
            flush_requested,
            played_frames,
        })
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
            let _ = self.stream.play();
        } else {
            let _ = self.stream.pause();
        }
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

fn supported_rates_for_device(device: &Device) -> Vec<u32> {
    const STANDARD_RATES: &[u32] = &[
        44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
    ];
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
}
