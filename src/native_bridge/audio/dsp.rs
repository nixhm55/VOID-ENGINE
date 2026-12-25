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
            limiter_enabled: true,
            limiter_ceiling: 0.9885, // -0.1 dBTP ceiling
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
    pub(crate) fn process_interleaved_stereo(&mut self, samples: &mut [f32]) {
        if self.bypass {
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
}
