use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

/// Maximum simultaneous parametric EQ bands (zero-allocation fixed array).
pub(crate) const MAX_EQ_BANDS: usize = 16;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EqBandSpec {
    pub(crate) freq_hz: f32,
    pub(crate) gain_db: f32,
    #[serde(default = "default_q")]
    pub(crate) q: f32,
    #[serde(default)]
    pub(crate) filter_type: EqFilterType,
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
}

fn default_q() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum EqFilterType {
    #[default]
    Peaking,
    LowShelf,
    HighShelf,
}

#[derive(Clone, Copy, Debug)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

impl BiquadState {
    #[inline(always)]
    fn process(&mut self, x: f32, c: &BiquadCoeffs) -> f32 {
        // Direct Form II Transposed — numerically stable and branch-free.
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }
}

/// Zero-allocation stereo DSP chain (runs in the decode/DSP worker before
/// pushing to the lock-free SPSC ring buffer, or bypassed in Bit-Perfect/DoP).
pub(crate) struct DspChain {
    sample_rate: u32,
    bypass: bool,

    // Parametric EQ
    eq_count: usize,
    eq_specs: [Option<EqBandSpec>; MAX_EQ_BANDS],
    eq_coeffs: [BiquadCoeffs; MAX_EQ_BANDS],
    eq_state_l: [BiquadState; MAX_EQ_BANDS],
    eq_state_r: [BiquadState; MAX_EQ_BANDS],

    // Loudness normalization (LUFS / Dialnorm compensation)
    loudness_enabled: bool,
    target_lufs: f32,
    track_lufs: f32,
    loudness_gain: f32,

    // True-peak soft-knee limiter
    limiter_enabled: bool,
    limiter_ceiling: f32,
    limiter_env: f32,
    limiter_attack: f32,
    limiter_release: f32,

    // Click-free smooth volume ramp
    current_volume: f32,
    target_volume: f32,
    volume_step: f32,

    // Short fade-in on seek/start/resume
    fade_remaining: u32,
    fade_total: u32,
}

impl DspChain {
    pub(crate) fn new(sample_rate: u32) -> Self {
        let mut chain = Self {
            sample_rate: sample_rate.max(8000),
            bypass: false,
            eq_count: 0,
            eq_specs: [None; MAX_EQ_BANDS],
            eq_coeffs: [BiquadCoeffs::default(); MAX_EQ_BANDS],
            eq_state_l: [BiquadState::default(); MAX_EQ_BANDS],
            eq_state_r: [BiquadState::default(); MAX_EQ_BANDS],
            loudness_enabled: false,
            target_lufs: -14.0,
            track_lufs: -14.0,
            loudness_gain: 1.0,
            // Default OFF so full-scale Lossless FLAC/ALAC/WAV masters stay 100% transparent
            // and uncolored unless the user explicitly enables the limiter.
            limiter_enabled: false,
            limiter_ceiling: 0.9885, // -0.1 dBTP ceiling when enabled
            limiter_env: 1.0,
            limiter_attack: 0.0,
            limiter_release: 0.0,
            current_volume: 1.0,
            target_volume: 1.0,
            volume_step: 0.002,
            fade_remaining: 0,
            fade_total: 0,
        };
        chain.recompute_time_constants();
        chain
    }

    pub(crate) fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.max(8000);
        if sr == self.sample_rate {
            return;
        }
        self.sample_rate = sr;
        self.recompute_time_constants();
        self.recompute_eq_coeffs();
        self.reset_states();
    }

    pub(crate) fn set_bypass(&mut self, bypass: bool) {
        self.bypass = bypass;
    }

    pub(crate) fn set_volume(&mut self, volume: f32) {
        self.target_volume = volume.clamp(0.0, 1.0);
    }

    pub(crate) fn set_eq(&mut self, bands: &[EqBandSpec]) {
        let count = bands.len().min(MAX_EQ_BANDS);
        self.eq_count = count;
        for i in 0..MAX_EQ_BANDS {
            self.eq_specs[i] = if i < count { Some(bands[i]) } else { None };
        }
        self.recompute_eq_coeffs();
    }

    pub(crate) fn set_loudness_norm(&mut self, enabled: bool, target_lufs: f32) {
        self.loudness_enabled = enabled;
        self.target_lufs = target_lufs.clamp(-30.0, -6.0);
        self.recompute_loudness_gain();
    }

    pub(crate) fn set_track_lufs(&mut self, track_lufs: f32) {
        self.track_lufs = track_lufs.clamp(-40.0, 0.0);
        self.recompute_loudness_gain();
    }

    pub(crate) fn set_limiter(&mut self, enabled: bool) {
        self.limiter_enabled = enabled;
    }

    /// Triggers a short click-free fade-in (12 ms) after start, resume, or seek.
    pub(crate) fn trigger_fade_in(&mut self) {
        let samples = (self.sample_rate / 80).clamp(64, 4096);
        self.fade_total = samples;
        self.fade_remaining = samples;
    }

    pub(crate) fn reset_states(&mut self) {
        self.eq_state_l = [BiquadState::default(); MAX_EQ_BANDS];
        self.eq_state_r = [BiquadState::default(); MAX_EQ_BANDS];
        self.limiter_env = 1.0;
    }

    /// Processes interleaved stereo `[L, R, L, R, ...]` in-place with zero allocations.
    /// When flat (no EQ, no loudness norm, no limiter, unity volume, no active fade),
    /// returns immediately without touching a single sample (bit-exact passthrough).
    pub(crate) fn process_interleaved_stereo(&mut self, samples: &mut [f32]) {
        if self.bypass
            || (self.eq_count == 0
                && !self.loudness_enabled
                && !self.limiter_enabled
                && (self.current_volume - 1.0).abs() < 1e-6
                && (self.target_volume - 1.0).abs() < 1e-6
                && self.fade_remaining == 0)
        {
            return;
        }

        let loud = if self.loudness_enabled {
            self.loudness_gain
        } else {
            1.0
        };

        for frame in samples.chunks_exact_mut(2) {
            let mut l = frame[0];
            let mut r = frame[1];

            // 1. Parametric EQ
            for i in 0..self.eq_count {
                let c = &self.eq_coeffs[i];
                l = self.eq_state_l[i].process(l, c);
                r = self.eq_state_r[i].process(r, c);
            }

            // 2. Loudness / Dialnorm compensation + click-free volume ramp
            let diff = self.target_volume - self.current_volume;
            if diff.abs() <= self.volume_step {
                self.current_volume = self.target_volume;
            } else {
                self.current_volume += self.volume_step * diff.signum();
            }

            let fade_mul = if self.fade_remaining > 0 && self.fade_total > 0 {
                let done = self.fade_total - self.fade_remaining;
                self.fade_remaining -= 1;
                done as f32 / self.fade_total as f32
            } else {
                1.0
            };

            let gain = loud * self.current_volume * fade_mul;
            l *= gain;
            r *= gain;

            // 3. True-Peak Limiter (linked stereo envelope)
            if self.limiter_enabled {
                let peak = l.abs().max(r.abs());
                let desired = if peak > self.limiter_ceiling {
                    self.limiter_ceiling / peak
                } else {
                    1.0
                };
                if desired < self.limiter_env {
                    self.limiter_env =
                        self.limiter_attack * self.limiter_env + (1.0 - self.limiter_attack) * desired;
                } else {
                    self.limiter_env = self.limiter_release * self.limiter_env
                        + (1.0 - self.limiter_release) * desired;
                }
                l = (l * self.limiter_env).clamp(-self.limiter_ceiling, self.limiter_ceiling);
                r = (r * self.limiter_env).clamp(-self.limiter_ceiling, self.limiter_ceiling);
            }

            frame[0] = l;
            frame[1] = r;
        }
    }

    fn recompute_time_constants(&mut self) {
        let sr = self.sample_rate as f32;
        // ~15 ms volume ramp across full 0..1 range
        self.volume_step = (1.0 / (sr * 0.015)).clamp(0.0001, 0.05);
        // Fast attack (0.2 ms), musical release (80 ms)
        self.limiter_attack = (-1.0 / (sr * 0.0002)).exp();
        self.limiter_release = (-1.0 / (sr * 0.080)).exp();
    }

    fn recompute_loudness_gain(&mut self) {
        // Clamp boost/cut to [-18 dB, +15 dB] so Atmos (-25 LUFS) and loud
        // mastered ALAC/FLAC (-8 LUFS) match cleanly without noise-floor blowup.
        let delta_db = (self.target_lufs - self.track_lufs).clamp(-18.0, 15.0);
        self.loudness_gain = 10.0_f32.powf(delta_db / 20.0);
    }

    fn recompute_eq_coeffs(&mut self) {
        let fs = self.sample_rate as f64;
        for i in 0..self.eq_count {
            let Some(spec) = self.eq_specs[i] else {
                self.eq_coeffs[i] = BiquadCoeffs::default();
                continue;
            };
            if !spec.enabled || spec.gain_db.abs() < 0.01 {
                self.eq_coeffs[i] = BiquadCoeffs::default();
                continue;
            }
            let freq = (spec.freq_hz as f64).clamp(20.0, fs * 0.45);
            let q = (spec.q as f64).clamp(0.1, 18.0);
            let gain_db = (spec.gain_db as f64).clamp(-24.0, 24.0);
            self.eq_coeffs[i] = design_biquad(spec.filter_type, fs, freq, q, gain_db);
        }
    }
}

fn design_biquad(
    kind: EqFilterType,
    fs: f64,
    freq: f64,
    q: f64,
    gain_db: f64,
) -> BiquadCoeffs {
    let a = 10.0_f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * freq / fs;
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();
    let alpha = sin_w0 / (2.0 * q);

    let (b0, b1, b2, a0, a1, a2) = match kind {
        EqFilterType::Peaking => (
            1.0 + alpha * a,
            -2.0 * cos_w0,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos_w0,
            1.0 - alpha / a,
        ),
        EqFilterType::LowShelf => {
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            )
        }
        EqFilterType::HighShelf => {
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            )
        }
    };

    BiquadCoeffs {
        b0: (b0 / a0) as f32,
        b1: (b1 / a0) as f32,
        b2: (b2 / a0) as f32,
        a1: (a1 / a0) as f32,
        a2: (a2 / a0) as f32,
    }
}

/// Number of polyphase sub-phases in `StereoResampler` (linearly interpolated across 256+1 rows).
const RESAMPLER_PHASES: usize = 256;

/// Real-time band-limited Kaiser-windowed sinc stereo resampler.
/// When `in_rate == out_rate`, operates in zero-cost bypass mode (`is_active() == false`).
/// When `in_rate != out_rate` (e.g., 88.2 kHz DSD or 96/176.4/192 kHz Hi-Res Lossless
/// playing on a 48 kHz or 44.1 kHz shared-mode macOS CoreAudio device), converts cleanly
/// with >90 dB anti-aliasing stopband rejection and exact 1.000x pitch & speed.
pub(crate) struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    ratio: f64,
    half_taps: usize,
    total_taps: usize,
    phases: Vec<f32>,
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    pos: f64,
}

impl StereoResampler {
    pub(crate) fn new(in_rate: u32, out_rate: u32) -> Self {
        let mut r = Self {
            in_rate: 0,
            out_rate: 0,
            ratio: 1.0,
            half_taps: 0,
            total_taps: 0,
            phases: Vec::new(),
            buf_l: Vec::new(),
            buf_r: Vec::new(),
            pos: 0.0,
        };
        r.configure(in_rate, out_rate);
        r
    }

    pub(crate) fn is_active(&self) -> bool {
        self.in_rate != self.out_rate && self.in_rate > 0 && self.out_rate > 0
    }

    pub(crate) fn configure(&mut self, in_rate: u32, out_rate: u32) {
        let in_sr = in_rate.max(8_000);
        let out_sr = out_rate.max(8_000);
        if self.in_rate == in_sr && self.out_rate == out_sr {
            self.reset();
            return;
        }
        self.in_rate = in_sr;
        self.out_rate = out_sr;
        self.ratio = in_sr as f64 / out_sr as f64;

        if in_sr == out_sr {
            self.half_taps = 0;
            self.total_taps = 0;
            self.phases.clear();
            self.buf_l.clear();
            self.buf_r.clear();
            self.pos = 0.0;
            return;
        }

        // Scale kernel half-width cleanly up to 16x DXD downsampling (352.8k/384k/768k -> 44.1k/48k)
        // so anti-aliasing stays sharp (>89 dB stopband before output Nyquist) with low CPU cost.
        let down_scale = self.ratio.max(1.0);
        let half_taps = ((16.0 * down_scale).ceil() as usize).clamp(16, 256);
        let total_taps = half_taps * 2;
        let fc = if in_sr > out_sr {
            (0.455 / down_scale).clamp(0.005, 0.455)
        } else {
            0.455
        };
        let beta = 9.0;
        let inv_i0_beta = 1.0 / bessel_i0(beta);

        let mut phases = vec![0.0f32; (RESAMPLER_PHASES + 1) * total_taps];
        for p in 0..=RESAMPLER_PHASES {
            let frac = p as f64 / RESAMPLER_PHASES as f64;
            let row = &mut phases[p * total_taps..(p + 1) * total_taps];
            let mut sum = 0.0f64;
            for (k, slot) in row.iter_mut().enumerate() {
                let d = (half_taps as f64 - 1.0 - k as f64) + frac;
                let norm = d / half_taps as f64;
                if norm.abs() >= 1.0 {
                    *slot = 0.0;
                    continue;
                }
                let sinc = if d.abs() < 1e-12 {
                    2.0 * fc
                } else {
                    let x = 2.0 * PI * fc * d;
                    x.sin() / (PI * d)
                };
                let win = bessel_i0(beta * (1.0 - norm * norm).max(0.0).sqrt()) * inv_i0_beta;
                let v = sinc * win;
                *slot = v as f32;
                sum += v;
            }
            if sum.abs() > 1e-12 {
                let inv = (1.0 / sum) as f32;
                for slot in row.iter_mut() {
                    *slot *= inv;
                }
            }
        }

        self.half_taps = half_taps;
        self.total_taps = total_taps;
        self.phases = phases;
        self.reset();
    }

    pub(crate) fn reset(&mut self) {
        self.buf_l.clear();
        self.buf_r.clear();
        if self.half_taps > 0 {
            self.buf_l.resize(self.half_taps, 0.0);
            self.buf_r.resize(self.half_taps, 0.0);
            self.pos = self.half_taps as f64;
        } else {
            self.pos = 0.0;
        }
    }

    /// Resamples interleaved stereo `in_stereo` into `out_stereo` (cleared first).
    /// Returns the number of output stereo frames written.
    pub(crate) fn process(&mut self, in_stereo: &[f32], out_stereo: &mut Vec<f32>) -> usize {
        out_stereo.clear();
        if !self.is_active() {
            out_stereo.extend_from_slice(in_stereo);
            return in_stereo.len() / 2;
        }

        let in_frames = in_stereo.len() / 2;
        if in_frames == 0 {
            return 0;
        }

        self.buf_l.reserve(in_frames);
        self.buf_r.reserve(in_frames);
        for frame in in_stereo.chunks_exact(2) {
            self.buf_l.push(frame[0]);
            self.buf_r.push(frame[1]);
        }

        let half = self.half_taps;
        let total = self.total_taps;
        let est_out = ((in_frames as f64 / self.ratio).ceil() as usize) + 8;
        out_stereo.reserve(est_out * 2);

        while (self.pos.floor() as usize) + half < self.buf_l.len() {
            let base = self.pos.floor() as usize;
            let frac = self.pos - base as f64;
            let phase_f = frac * RESAMPLER_PHASES as f64;
            let p0 = (phase_f.floor() as usize).min(RESAMPLER_PHASES - 1);
            let alpha = (phase_f - p0 as f64) as f32;

            let row0 = &self.phases[p0 * total..(p0 + 1) * total];
            let row1 = &self.phases[(p0 + 1) * total..(p0 + 2) * total];
            let start = base + 1 - half;
            let sl = &self.buf_l[start..start + total];
            let sr = &self.buf_r[start..start + total];

            let mut acc_l = 0.0f32;
            let mut acc_r = 0.0f32;
            for k in 0..total {
                let h = row0[k] + alpha * (row1[k] - row0[k]);
                acc_l += h * sl[k];
                acc_r += h * sr[k];
            }
            out_stereo.push(acc_l);
            out_stereo.push(acc_r);
            self.pos += self.ratio;
        }

        let keep_from = (self.pos.floor() as usize).saturating_sub(half);
        if keep_from > 0 {
            self.buf_l.drain(..keep_from);
            self.buf_r.drain(..keep_from);
            self.pos -= keep_from as f64;
        }

        out_stereo.len() / 2
    }
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half_x = 0.5 * x;
    for k in 1..=32 {
        term *= (half_x / k as f64).powi(2);
        sum += term;
        if term < sum * 1e-15 {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_prevents_digital_clipping_with_eq_and_loudness_boost() {
        let mut dsp = DspChain::new(48_000);
        dsp.set_eq(&[EqBandSpec {
            freq_hz: 1000.0,
            gain_db: 12.0,
            q: 1.0,
            filter_type: EqFilterType::Peaking,
            enabled: true,
        }]);
        dsp.set_loudness_norm(true, -14.0);
        dsp.set_track_lufs(-25.0); // +11 dB Atmos-style loudness boost
        dsp.set_limiter(true);

        let mut buf = vec![0.0f32; 2048];
        for i in 0..1024 {
            let s = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin() * 0.8;
            buf[i * 2] = s;
            buf[i * 2 + 1] = s;
        }
        dsp.process_interleaved_stereo(&mut buf);
        let peak = buf.iter().fold(0.0f32, |acc, &v| acc.max(v.abs()));
        assert!(peak <= 0.99, "Limiter allowed peak={peak}");
        assert!(peak > 0.5, "Signal unexpectedly crushed: peak={peak}");
    }

    #[test]
    fn bit_perfect_bypass_leaves_samples_bit_exact() {
        let mut dsp = DspChain::new(96_000);
        dsp.set_volume(0.25);
        dsp.set_bypass(true);
        let original = vec![0.123456f32, -0.654321, 0.5, -0.5];
        let mut buf = original.clone();
        dsp.process_interleaved_stereo(&mut buf);
        assert_eq!(buf, original);
    }

    #[test]
    fn default_dsp_chain_is_bit_exact_for_full_scale_lossless() {
        let mut dsp = DspChain::new(44_100);
        let original = vec![1.0f32, -1.0, 0.9999695, -0.9999695, 0.5, -0.25];
        let mut buf = original.clone();
        dsp.process_interleaved_stereo(&mut buf);
        assert_eq!(buf, original, "Default Lossless DSP path must not color or limit full-scale PCM");
    }

    #[test]
    fn resampler_preserves_pitch_and_duration_for_hires_to_48khz() {
        for (in_rate, out_rate) in [
            (88_200u32, 48_000u32),
            (88_200u32, 96_000u32),
            (176_400u32, 48_000u32),
            (44_100u32, 48_000u32),
            (88_200u32, 44_100u32),
        ] {
            let mut resampler = StereoResampler::new(in_rate, out_rate);
            assert!(resampler.is_active());

            // Generate 0.25 seconds of a 1000 Hz stereo sine wave at `in_rate`
            let duration_sec = 0.25f64;
            let in_frames = (in_rate as f64 * duration_sec).round() as usize;
            let mut input = Vec::with_capacity(in_frames * 2);
            for i in 0..in_frames {
                let s = (2.0 * PI * 1000.0 * i as f64 / in_rate as f64).sin() as f32 * 0.7;
                input.push(s);
                input.push(-s);
            }

            // Stream in realistic 1024-frame chunks
            let mut output = Vec::new();
            let mut chunk_out = Vec::new();
            for chunk in input.chunks(1024 * 2) {
                resampler.process(chunk, &mut chunk_out);
                output.extend_from_slice(&chunk_out);
            }

            let out_frames = output.len() / 2;
            let expected_frames = (out_rate as f64 * duration_sec).round() as usize;
            assert!(
                out_frames.abs_diff(expected_frames) <= 64,
                "{in_rate}->{out_rate}: expected ~{expected_frames} frames, got {out_frames}"
            );

            // Check exact 1000 Hz pitch and high SNR in steady state (skip filter warm-up)
            let left: Vec<f32> = output.iter().step_by(2).copied().collect();
            let steady = &left[128..128 + 2048];
            let n = steady.len();
            let nf = n as f64;
            let two_pi = 2.0 * PI;

            let mut peak_bin = 0usize;
            let mut peak_mag2 = 0.0f64;
            let mut sig_pow = 0.0f64;
            let mut noise_pow = 0.0f64;
            let k_expected = (1000.0 * nf / out_rate as f64).round() as usize;
            let k_max = ((20_000.0 * nf / out_rate as f64).floor() as usize).min(n / 2 - 1);

            for k in 1..=k_max {
                let step = two_pi * k as f64 / nf;
                let mut re = 0.0f64;
                let mut im = 0.0f64;
                for (i, &s) in steady.iter().enumerate() {
                    let phase = two_pi * i as f64 / nf;
                    let w = 0.35875 - 0.48829 * phase.cos() + 0.14128 * (2.0 * phase).cos()
                        - 0.01168 * (3.0 * phase).cos();
                    let x = s as f64 * w;
                    let angle = step * i as f64;
                    re += x * angle.cos();
                    im -= x * angle.sin();
                }
                let mag2 = re * re + im * im;
                if mag2 > peak_mag2 {
                    peak_mag2 = mag2;
                    peak_bin = k;
                }
                // 4-term Blackman-Harris main lobe spans ±4 bins around a fractional frequency bin
                if k.abs_diff(k_expected) <= 4 {
                    sig_pow += mag2;
                } else {
                    noise_pow += mag2;
                }
            }

            let peak_hz = peak_bin as f64 * out_rate as f64 / nf;
            assert!(
                peak_bin.abs_diff(k_expected) <= 1,
                "{in_rate}->{out_rate}: expected 1000 Hz peak (bin {k_expected}), got {peak_hz:.1} Hz (bin {peak_bin})"
            );
            let snr = 10.0 * (sig_pow / noise_pow.max(1e-18)).log10();
            assert!(
                snr > 75.0,
                "{in_rate}->{out_rate}: expected SNR > 75 dB, got {snr:.1} dB"
            );
        }
    }

    #[test]
    fn resampler_preserves_pitch_and_duration_for_dxd_ultrahires() {
        for (in_rate, out_rate) in [
            (352_800u32, 44_100u32),
            (384_000u32, 48_000u32),
            (768_000u32, 48_000u32),
        ] {
            let mut resampler = StereoResampler::new(in_rate, out_rate);
            assert!(resampler.is_active());

            let duration_sec = 0.15f64;
            let in_frames = (in_rate as f64 * duration_sec).round() as usize;
            let mut input = Vec::with_capacity(in_frames * 2);
            for i in 0..in_frames {
                // Combine 1000 Hz audible tone + 60 kHz ultrasonic tone that MUST be rejected
                let t = i as f64 / in_rate as f64;
                let s = ((2.0 * PI * 1000.0 * t).sin() * 0.6
                    + (2.0 * PI * 60_000.0 * t).sin() * 0.25) as f32;
                input.push(s);
                input.push(-s);
            }

            let mut output = Vec::new();
            let mut chunk_out = Vec::new();
            for chunk in input.chunks(4096 * 2) {
                resampler.process(chunk, &mut chunk_out);
                output.extend_from_slice(&chunk_out);
            }

            let out_frames = output.len() / 2;
            let expected_frames = (out_rate as f64 * duration_sec).round() as usize;
            assert!(
                out_frames.abs_diff(expected_frames) <= 64,
                "{in_rate}->{out_rate}: expected ~{expected_frames} frames, got {out_frames}"
            );

            let left: Vec<f32> = output.iter().step_by(2).copied().collect();
            let steady = &left[128..128 + 2048];
            let n = steady.len();
            let nf = n as f64;
            let two_pi = 2.0 * PI;

            let mut peak_bin = 0usize;
            let mut peak_mag2 = 0.0f64;
            let mut sig_pow = 0.0f64;
            let mut noise_pow = 0.0f64;
            let k_expected = (1000.0 * nf / out_rate as f64).round() as usize;
            let k_max = ((20_000.0 * nf / out_rate as f64).floor() as usize).min(n / 2 - 1);

            for k in 1..=k_max {
                let step = two_pi * k as f64 / nf;
                let mut re = 0.0f64;
                let mut im = 0.0f64;
                for (i, &s) in steady.iter().enumerate() {
                    let phase = two_pi * i as f64 / nf;
                    let w = 0.35875 - 0.48829 * phase.cos() + 0.14128 * (2.0 * phase).cos()
                        - 0.01168 * (3.0 * phase).cos();
                    let x = s as f64 * w;
                    let angle = step * i as f64;
                    re += x * angle.cos();
                    im -= x * angle.sin();
                }
                let mag2 = re * re + im * im;
                if mag2 > peak_mag2 {
                    peak_mag2 = mag2;
                    peak_bin = k;
                }
                if k.abs_diff(k_expected) <= 4 {
                    sig_pow += mag2;
                } else {
                    noise_pow += mag2;
                }
            }

            assert!(
                peak_bin.abs_diff(k_expected) <= 1,
                "{in_rate}->{out_rate}: expected 1000 Hz peak (bin {k_expected}), got bin {peak_bin}"
            );
            let snr = 10.0 * (sig_pow / noise_pow.max(1e-18)).log10();
            assert!(
                snr > 75.0,
                "{in_rate}->{out_rate}: expected DXD SNR > 75 dB (including 60 kHz alias rejection), got {snr:.1} dB"
            );
        }
    }
}
