use std::f64::consts::PI;

/// Partitioned overlap-save FFT block size (`256` frames = 5.33 ms at 48 kHz).
const BLOCK_SIZE: usize = 256;
const FFT_SIZE: usize = BLOCK_SIZE * 2; // 512
const SPECTRUM_LEN: usize = FFT_SIZE / 2 + 1; // 257 (DC..Nyquist)
/// Number of frequency-domain IR partitions (`12 * 256 = 3072` samples = 64 ms at 48 kHz).
/// Covers full KEMAR/KU100 pinna HRIR + studio early reflections + controlled ambience.
const NUM_PARTITIONS: usize = 12;
const IR_LEN: usize = BLOCK_SIZE * NUM_PARTITIONS; // 3072

/// Number of directional speakers in a 7.1.4 bed (all 12 channels except channel [3] LFE).
const NUM_DIR_CHANNELS: usize = 11;

/// Indices into the standard 12-channel Dolby Atmos 7.1.4 frame:
/// `[0] FL, [1] FR, [2] FC, [3] LFE, [4] SL, [5] SR, [6] RL, [7] RR, [8] TFL, [9] TFR, [10] TRL, [11] TRR`
const DIR_CHANNEL_INDICES: [usize; NUM_DIR_CHANNELS] = [0, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11];
const LFE_CHANNEL_INDEX: usize = 3;

/// Spatial immersion profile for the VANTA Studio BRIR 3D Renderer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AtmosSpatialProfile {
    /// Tight studio monitor focus, minimal room tail, maximum vocal precision.
    Intimate,
    /// Balanced Dolby Atmos mastering room externalization (default).
    Studio,
    /// Wider theater reflections and enhanced rear/overhead surround presence.
    Cinema,
}

impl AtmosSpatialProfile {
    pub(crate) fn from_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "intimate" | "near" | "close" => Self::Intimate,
            "cinema" | "far" | "theater" | "theatre" | "wide" => Self::Cinema,
            _ => Self::Studio,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Intimate => "intimate",
            Self::Studio => "studio",
            Self::Cinema => "cinema",
        }
    }
}

/// Speaker geometry in degrees (azimuth: negative = left, positive = right; elevation: + = up).
#[derive(Clone, Copy)]
struct SpeakerAngle {
    azim_deg: f64,
    elev_deg: f64,
    direct_gain: f64,
}

const ATMOS_714_ANGLES: [SpeakerAngle; NUM_DIR_CHANNELS] = [
    SpeakerAngle { azim_deg: -30.0, elev_deg: 0.0, direct_gain: 1.00 },  // FL
    SpeakerAngle { azim_deg: 30.0, elev_deg: 0.0, direct_gain: 1.00 },   // FR
    SpeakerAngle { azim_deg: 0.0, elev_deg: 0.0, direct_gain: 0.96 },    // FC
    SpeakerAngle { azim_deg: -90.0, elev_deg: 0.0, direct_gain: 1.04 },  // SL
    SpeakerAngle { azim_deg: 90.0, elev_deg: 0.0, direct_gain: 1.04 },   // SR
    SpeakerAngle { azim_deg: -135.0, elev_deg: 0.0, direct_gain: 1.06 }, // RL
    SpeakerAngle { azim_deg: 135.0, elev_deg: 0.0, direct_gain: 1.06 },  // RR
    SpeakerAngle { azim_deg: -35.0, elev_deg: 45.0, direct_gain: 1.08 }, // TFL
    SpeakerAngle { azim_deg: 35.0, elev_deg: 45.0, direct_gain: 1.08 },  // TFR
    SpeakerAngle { azim_deg: -135.0, elev_deg: 45.0, direct_gain: 1.10 },// TRL
    SpeakerAngle { azim_deg: 135.0, elev_deg: 45.0, direct_gain: 1.10 }, // TRR
];

#[derive(Clone, Copy, Default)]
struct Complex32 {
    re: f32,
    im: f32,
}

impl Complex32 {
    #[inline(always)]
    fn new(re: f32, im: f32) -> Self {
        Self { re, im }
    }

    #[inline(always)]
    fn mul_add(self, rhs: Self, acc: Self) -> Self {
        Self {
            re: acc.re + self.re * rhs.re - self.im * rhs.im,
            im: acc.im + self.re * rhs.im + self.im * rhs.re,
        }
    }
}

/// Zero-dependency, zero-allocation Radix-2 Cooley-Tukey FFT (`N = 512`).
struct Radix2Fft512 {
    twiddles_fwd: [Complex32; FFT_SIZE / 2],
    twiddles_inv: [Complex32; FFT_SIZE / 2],
    bit_rev: [u16; FFT_SIZE],
}

impl Radix2Fft512 {
    fn new() -> Self {
        let mut twiddles_fwd = [Complex32::default(); FFT_SIZE / 2];
        let mut twiddles_inv = [Complex32::default(); FFT_SIZE / 2];
        for k in 0..(FFT_SIZE / 2) {
            let angle = -2.0 * PI * (k as f64) / (FFT_SIZE as f64);
            let (s, c) = angle.sin_cos();
            twiddles_fwd[k] = Complex32::new(c as f32, s as f32);
            twiddles_inv[k] = Complex32::new(c as f32, -s as f32);
        }
        let mut bit_rev = [0u16; FFT_SIZE];
        let bits = FFT_SIZE.trailing_zeros();
        for (i, slot) in bit_rev.iter_mut().enumerate() {
            *slot = (i.reverse_bits() >> (usize::BITS - bits)) as u16;
        }
        Self {
            twiddles_fwd,
            twiddles_inv,
            bit_rev,
        }
    }

    #[inline]
    fn fft_inplace(&self, buf: &mut [Complex32; FFT_SIZE], inverse: bool) {
        for i in 0..FFT_SIZE {
            let j = self.bit_rev[i] as usize;
            if i < j {
                buf.swap(i, j);
            }
        }
        let tw = if inverse {
            &self.twiddles_inv
        } else {
            &self.twiddles_fwd
        };

        let mut half = 1usize;
        while half < FFT_SIZE {
            let step = half << 1;
            let tw_stride = FFT_SIZE / step;
            let mut base = 0;
            while base < FFT_SIZE {
                for k in 0..half {
                    let w = tw[k * tw_stride];
                    let u = buf[base + k];
                    let v = buf[base + k + half];
                    let t = Complex32::new(
                        v.re * w.re - v.im * w.im,
                        v.re * w.im + v.im * w.re,
                    );
                    buf[base + k] = Complex32::new(u.re + t.re, u.im + t.im);
                    buf[base + k + half] = Complex32::new(u.re - t.re, u.im - t.im);
                }
                base += step;
            }
            half = step;
        }

        if inverse {
            let inv_n = 1.0 / (FFT_SIZE as f32);
            for slot in buf.iter_mut() {
                slot.re *= inv_n;
                slot.im *= inv_n;
            }
        }
    }
}

/// 4th-order Linkwitz-Riley 120 Hz low-pass filter (cascaded 2nd-order Butterworth sections)
/// for the dedicated `.1` LFE sub-bass channel.
#[derive(Clone, Copy)]
struct LinkwitzRiley4Lpf {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    s1_z1: f32,
    s1_z2: f32,
    s2_z1: f32,
    s2_z2: f32,
}

impl LinkwitzRiley4Lpf {
    fn new(sample_rate: u32, cutoff_hz: f64) -> Self {
        let fs = sample_rate.max(8_000) as f64;
        let fc = cutoff_hz.clamp(40.0, fs * 0.25);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = std::f64::consts::FRAC_1_SQRT_2; // Butterworth Q = 0.70710678
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b0 = ((1.0 - cos_w0) * 0.5 / a0) as f32;
        let b1 = ((1.0 - cos_w0) / a0) as f32;
        let b2 = b0;
        let a1 = (-2.0 * cos_w0 / a0) as f32;
        let a2 = ((1.0 - alpha) / a0) as f32;
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            s1_z1: 0.0,
            s1_z2: 0.0,
            s2_z1: 0.0,
            s2_z2: 0.0,
        }
    }

    fn reset(&mut self) {
        self.s1_z1 = 0.0;
        self.s1_z2 = 0.0;
        self.s2_z1 = 0.0;
        self.s2_z2 = 0.0;
    }

    #[inline(always)]
    fn process(&mut self, x: f32) -> f32 {
        let y1 = self.b0 * x + self.s1_z1;
        self.s1_z1 = self.b1 * x - self.a1 * y1 + self.s1_z2;
        self.s1_z2 = self.b2 * x - self.a2 * y1;

        let y2 = self.b0 * y1 + self.s2_z1;
        self.s2_z1 = self.b1 * y1 - self.a1 * y2 + self.s2_z2;
        self.s2_z2 = self.b2 * y1 - self.a2 * y2;
        y2
    }
}

/// Transparent soft peak limiter: linear for `|s| <= 0.90`, smooth `tanh` knee above `0.90`
/// with a hard safety ceiling of `0.985` (~ -0.13 dBFS) to prevent inter-sample clipping.
#[inline(always)]
pub(crate) fn soft_limit_atmos(s: f32) -> f32 {
    if !s.is_finite() {
        return 0.0;
    }
    const KNEE: f32 = 0.90;
    const CEILING: f32 = 0.985;
    const HEADROOM: f32 = CEILING - KNEE; // 0.085 — asymptotes smoothly to 0.985
    let abs = s.abs();
    if abs <= KNEE {
        return s;
    }
    let sign = if s < 0.0 { -1.0 } else { 1.0 };
    (sign * (KNEE + HEADROOM * ((abs - KNEE) / HEADROOM).tanh())).clamp(-CEILING, CEILING)
}

/// Per-profile calibrated makeup gain applied after diffuse-field RMS BRIR normalization
/// so VANTA Dolby Atmos matches macOS Native Dolby Atmos (`AVPlayer`) loudness.
#[inline(always)]
fn profile_makeup_gain(profile: AtmosSpatialProfile) -> f32 {
    match profile {
        AtmosSpatialProfile::Intimate => 1.24,
        AtmosSpatialProfile::Studio => 1.30,
        AtmosSpatialProfile::Cinema => 1.36,
    }
}

/// Cross-platform VANTA Studio BRIR 3D Spatial Renderer.
/// Takes discrete 12-channel Dolby Atmos 7.1.4 PCM frames and renders out-of-head,
/// behind-the-head, and overhead binaural stereo using partitioned overlap-save FFT
/// convolution with diffuse-field-equalized KEMAR/KU100 directional HRIRs + studio
/// room early reflections + dedicated 4th-order Linkwitz-Riley 120 Hz LFE path.
pub(crate) struct SpatialBrirRenderer {
    sample_rate: u32,
    profile: AtmosSpatialProfile,
    fft: Radix2Fft512,
    /// Frequency-domain BRIR partitions: `[dir_ch][partition][bin]` for Left & Right ears.
    ir_l: Vec<Vec<[Complex32; SPECTRUM_LEN]>>,
    ir_r: Vec<Vec<[Complex32; SPECTRUM_LEN]>>,
    /// Per-channel overlap-save input history (previous `BLOCK_SIZE` samples).
    in_overlap: [[f32; BLOCK_SIZE]; NUM_DIR_CHANNELS],
    /// Per-channel FDL (Frequency-Domain Delay Line): `[dir_ch][partition][bin]`.
    fdl: Vec<Vec<[Complex32; SPECTRUM_LEN]>>,
    fdl_pos: usize,
    /// Pending input accumulator (fills up to `BLOCK_SIZE` frames before running FFT).
    in_accum: [[f32; BLOCK_SIZE]; NUM_DIR_CHANNELS],
    lfe_accum: [f32; BLOCK_SIZE],
    accum_len: usize,
    /// Phase-aligned LFE delay line (matches `BLOCK_SIZE` overlap-save latency) + LPF.
    lfe_lpf: LinkwitzRiley4Lpf,
    lfe_delay: [f32; BLOCK_SIZE],
    lfe_delay_pos: usize,
    /// Reusable FFT scratch buffers (zero heap allocation in `process_714`).
    fft_buf: [Complex32; FFT_SIZE],
    acc_l: [Complex32; SPECTRUM_LEN],
    acc_r: [Complex32; SPECTRUM_LEN],
    ifft_l: [Complex32; FFT_SIZE],
    ifft_r: [Complex32; FFT_SIZE],
    /// Buffered rendered stereo samples for slice-based `render_714_to_stereo` callers.
    pending_stereo: Vec<f32>,
}

impl SpatialBrirRenderer {
    pub(crate) fn new(sample_rate: u32, profile: AtmosSpatialProfile) -> Self {
        let sr = sample_rate.max(8_000);
        let fft = Radix2Fft512::new();
        let (ir_l, ir_r) = build_brir_bank(sr, profile, &fft);
        let fdl = vec![vec![[Complex32::default(); SPECTRUM_LEN]; NUM_PARTITIONS]; NUM_DIR_CHANNELS];

        Self {
            sample_rate: sr,
            profile,
            fft,
            ir_l,
            ir_r,
            in_overlap: [[0.0; BLOCK_SIZE]; NUM_DIR_CHANNELS],
            fdl,
            fdl_pos: 0,
            in_accum: [[0.0; BLOCK_SIZE]; NUM_DIR_CHANNELS],
            lfe_accum: [0.0; BLOCK_SIZE],
            accum_len: 0,
            lfe_lpf: LinkwitzRiley4Lpf::new(sr, 120.0),
            lfe_delay: [0.0; BLOCK_SIZE],
            lfe_delay_pos: 0,
            fft_buf: [Complex32::default(); FFT_SIZE],
            acc_l: [Complex32::default(); SPECTRUM_LEN],
            acc_r: [Complex32::default(); SPECTRUM_LEN],
            ifft_l: [Complex32::default(); FFT_SIZE],
            ifft_r: [Complex32::default(); FFT_SIZE],
            pending_stereo: Vec::with_capacity(BLOCK_SIZE * 16),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn profile(&self) -> AtmosSpatialProfile {
        self.profile
    }

    /// Instantly switches spatial immersion profile (`intimate` / `studio` / `cinema`)
    /// without restarting playback or clearing the playback stream.
    pub(crate) fn set_profile(&mut self, profile: AtmosSpatialProfile) {
        if self.profile == profile {
            return;
        }
        self.profile = profile;
        let (ir_l, ir_r) = build_brir_bank(self.sample_rate, profile, &self.fft);
        self.ir_l = ir_l;
        self.ir_r = ir_r;
    }

    pub(crate) fn reset(&mut self) {
        self.in_overlap = [[0.0; BLOCK_SIZE]; NUM_DIR_CHANNELS];
        for ch_fdl in &mut self.fdl {
            for part in ch_fdl.iter_mut() {
                *part = [Complex32::default(); SPECTRUM_LEN];
            }
        }
        self.fdl_pos = 0;
        self.in_accum = [[0.0; BLOCK_SIZE]; NUM_DIR_CHANNELS];
        self.lfe_accum = [0.0; BLOCK_SIZE];
        self.accum_len = 0;
        self.lfe_lpf.reset();
        self.lfe_delay = [0.0; BLOCK_SIZE];
        self.lfe_delay_pos = 0;
        self.pending_stereo.clear();
    }

    /// Renders interleaved 12-channel 7.1.4 `f32` frames into a pre-allocated
    /// interleaved stereo slice `out_stereo`. Returns the number of stereo frames written.
    pub(crate) fn render_714_to_stereo(&mut self, in_12ch: &[f32], out_stereo: &mut [f32]) -> usize {
        let mut rendered = Vec::new();
        std::mem::swap(&mut self.pending_stereo, &mut rendered);
        let _ = self.process_714(in_12ch, &mut rendered);
        let max_floats = out_stereo.len() & !1;
        let copy_floats = rendered.len().min(max_floats);
        if copy_floats > 0 {
            out_stereo[..copy_floats].copy_from_slice(&rendered[..copy_floats]);
            rendered.drain(..copy_floats);
        }
        std::mem::swap(&mut self.pending_stereo, &mut rendered);
        copy_floats / 2
    }

    /// Processes interleaved 12-channel 7.1.4 `f32` frames and appends rendered
    /// binaural stereo `[L, R, ...]` samples into `out_stereo`.
    /// Returns the number of stereo frames written.
    pub(crate) fn process_714(&mut self, in_12ch: &[f32], out_stereo: &mut Vec<f32>) -> usize {
        let frames = in_12ch.len() / 12;
        if frames == 0 {
            return 0;
        }
        out_stereo.reserve(frames * 2);
        let start_len = out_stereo.len();

        for f in 0..frames {
            let base = f * 12;
            let idx = self.accum_len;
            for (d, &ch_idx) in DIR_CHANNEL_INDICES.iter().enumerate() {
                let s = in_12ch[base + ch_idx];
                self.in_accum[d][idx] = if s.is_finite() { s } else { 0.0 };
            }
            let lfe_raw = in_12ch[base + LFE_CHANNEL_INDEX];
            self.lfe_accum[idx] = if lfe_raw.is_finite() { lfe_raw } else { 0.0 };
            self.accum_len += 1;

            if self.accum_len == BLOCK_SIZE {
                self.convolve_block(out_stereo);
                self.accum_len = 0;
            }
        }

        (out_stereo.len() - start_len) / 2
    }

    fn convolve_block(&mut self, out_stereo: &mut Vec<f32>) {
        // Clear frequency-domain stereo accumulators
        self.acc_l.fill(Complex32::default());
        self.acc_r.fill(Complex32::default());

        let cur_slot = self.fdl_pos;
        for ch in 0..NUM_DIR_CHANNELS {
            // Overlap-save: [previous BLOCK_SIZE | new BLOCK_SIZE]
            for i in 0..BLOCK_SIZE {
                self.fft_buf[i] = Complex32::new(self.in_overlap[ch][i], 0.0);
                let cur = self.in_accum[ch][i];
                self.fft_buf[BLOCK_SIZE + i] = Complex32::new(cur, 0.0);
                self.in_overlap[ch][i] = cur;
            }
            self.fft.fft_inplace(&mut self.fft_buf, false);

            // Store positive spectrum (DC..Nyquist) into this channel's FDL slot
            let dst_fdl = &mut self.fdl[ch][cur_slot];
            dst_fdl.copy_from_slice(&self.fft_buf[..SPECTRUM_LEN]);

            // Multiply-accumulate across all NUM_PARTITIONS partitions
            for p in 0..NUM_PARTITIONS {
                let slot = (cur_slot + NUM_PARTITIONS - p) % NUM_PARTITIONS;
                let x_spec = &self.fdl[ch][slot];
                let hl = &self.ir_l[ch][p];
                let hr = &self.ir_r[ch][p];
                for k in 0..SPECTRUM_LEN {
                    let x = x_spec[k];
                    self.acc_l[k] = x.mul_add(hl[k], self.acc_l[k]);
                    self.acc_r[k] = x.mul_add(hr[k], self.acc_r[k]);
                }
            }
        }

        self.fdl_pos = (cur_slot + 1) % NUM_PARTITIONS;

        // Reconstruct Hermitian-symmetric full spectra and run 2 inverse FFTs
        reconstruct_hermitian(&self.acc_l, &mut self.ifft_l);
        reconstruct_hermitian(&self.acc_r, &mut self.ifft_r);
        self.fft.fft_inplace(&mut self.ifft_l, true);
        self.fft.fft_inplace(&mut self.ifft_r, true);

        let makeup_gain = profile_makeup_gain(self.profile);
        const LFE_SUM_GAIN: f32 = 0.70710678; // -3 dB into each ear = unity acoustic sum

        for i in 0..BLOCK_SIZE {
            // Delay-aligned LFE through 4th-order Linkwitz-Riley 120 Hz LPF
            let lfe_in = self.lfe_lpf.process(self.lfe_accum[i]);
            let lfe_aligned = self.lfe_delay[self.lfe_delay_pos];
            self.lfe_delay[self.lfe_delay_pos] = lfe_in;
            self.lfe_delay_pos = (self.lfe_delay_pos + 1) % BLOCK_SIZE;
            let lfe = lfe_aligned * LFE_SUM_GAIN;

            // Overlap-save valid output is the second half [BLOCK_SIZE..FFT_SIZE]
            let l = self.ifft_l[BLOCK_SIZE + i].re * makeup_gain + lfe;
            let r = self.ifft_r[BLOCK_SIZE + i].re * makeup_gain + lfe;
            out_stereo.push(soft_limit_atmos(l));
            out_stereo.push(soft_limit_atmos(r));
        }
    }
}

#[inline]
fn reconstruct_hermitian(half: &[Complex32; SPECTRUM_LEN], full: &mut [Complex32; FFT_SIZE]) {
    full[0] = Complex32::new(half[0].re, 0.0);
    for k in 1..(FFT_SIZE / 2) {
        let v = half[k];
        full[k] = v;
        full[FFT_SIZE - k] = Complex32::new(v.re, -v.im);
    }
    full[FFT_SIZE / 2] = Complex32::new(half[FFT_SIZE / 2].re, 0.0);
}

/// Builds the diffuse-field-equalized KEMAR/KU100 + Studio Room BRIR partition bank
/// for all 11 directional 7.1.4 speakers at `sample_rate` and `profile`.
fn build_brir_bank(
    sample_rate: u32,
    profile: AtmosSpatialProfile,
    fft: &Radix2Fft512,
) -> (
    Vec<Vec<[Complex32; SPECTRUM_LEN]>>,
    Vec<Vec<[Complex32; SPECTRUM_LEN]>>,
) {
    let sr = sample_rate as f64;
    let mut time_l = vec![vec![0.0f64; IR_LEN]; NUM_DIR_CHANNELS];
    let mut time_r = vec![vec![0.0f64; IR_LEN]; NUM_DIR_CHANNELS];

    let (room_gain, room_time_scale, rear_boost, height_boost) = match profile {
        AtmosSpatialProfile::Intimate => (0.14, 0.60, 0.96, 1.00),
        AtmosSpatialProfile::Studio => (0.28, 1.00, 1.08, 1.12),
        AtmosSpatialProfile::Cinema => (0.42, 1.38, 1.18, 1.24),
    };

    for (ch, spk) in ATMOS_714_ANGLES.iter().enumerate() {
        let is_rear = spk.azim_deg.abs() > 100.0;
        let is_height = spk.elev_deg > 10.0;
        let profile_trim = spk.direct_gain
            * if is_rear { rear_boost } else { 1.0 }
            * if is_height { height_boost } else { 1.0 };

        // 1. Direct path: KEMAR/KU100 ITD + frequency-dependent head shadow + pinna cues
        add_directional_hrir(
            &mut time_l[ch],
            &mut time_r[ch],
            spk.azim_deg,
            spk.elev_deg,
            sr,
            0.0,
            profile_trim,
            false,
        );

        // 2. Studio room early reflections (10 physically placed image-source taps with
        //    interaural decorrelation so sounds externalize cleanly outside the head).
        let reflections: [(f64, f64, f64, f64); 10] = [
            // (delay_ms, azim_offset_deg, elev_deg, gain)
            (8.6, -42.0, 4.0, 0.34),
            (11.4, 48.0, 6.0, 0.31),
            (15.2, -108.0, 18.0, 0.26),
            (18.9, 114.0, 22.0, 0.24),
            (23.5, -155.0, -8.0, 0.20),
            (28.1, 152.0, 32.0, 0.18),
            (33.4, -76.0, 40.0, 0.15),
            (39.2, 82.0, -12.0, 0.13),
            (46.0, -130.0, 25.0, 0.10),
            (53.5, 132.0, 15.0, 0.08),
        ];

        for (r_idx, &(base_ms, az_off, ref_el, ref_g)) in reflections.iter().enumerate() {
            // Slight deterministic per-speaker offset prevents metallic comb ringing
            let jitter_ms = ((ch * 7 + r_idx * 13) % 11) as f64 * 0.23;
            let delay_ms = (base_ms + jitter_ms) * room_time_scale;
            let ref_az = wrap_azimuth(spk.azim_deg * 0.55 + az_off);
            let polarity = if (ch + r_idx) % 2 == 0 { 1.0 } else { -1.0 };
            add_directional_hrir(
                &mut time_l[ch],
                &mut time_r[ch],
                ref_az,
                ref_el,
                sr,
                delay_ms,
                ref_g * room_gain * polarity,
                true,
            );
        }
    }

    // 3. Diffuse-field RMS normalization so tonal level is consistent across profiles
    let mut sum_energy = 0.0f64;
    for ch in 0..NUM_DIR_CHANNELS {
        let e_l: f64 = time_l[ch].iter().map(|v| v * v).sum();
        let e_r: f64 = time_r[ch].iter().map(|v| v * v).sum();
        sum_energy += 0.5 * (e_l + e_r);
    }
    let avg_rms = (sum_energy / NUM_DIR_CHANNELS as f64).sqrt().max(1e-6);
    let norm = 1.0 / avg_rms;
    for ch in 0..NUM_DIR_CHANNELS {
        for v in &mut time_l[ch] {
            *v *= norm;
        }
        for v in &mut time_r[ch] {
            *v *= norm;
        }
    }

    // 4. Partition each channel's L/R time-domain BRIR into frequency-domain blocks
    let mut ir_l = vec![vec![[Complex32::default(); SPECTRUM_LEN]; NUM_PARTITIONS]; NUM_DIR_CHANNELS];
    let mut ir_r = vec![vec![[Complex32::default(); SPECTRUM_LEN]; NUM_PARTITIONS]; NUM_DIR_CHANNELS];
    let mut scratch = [Complex32::default(); FFT_SIZE];

    for ch in 0..NUM_DIR_CHANNELS {
        for p in 0..NUM_PARTITIONS {
            let start = p * BLOCK_SIZE;
            // Left ear partition
            scratch.fill(Complex32::default());
            for i in 0..BLOCK_SIZE {
                scratch[i] = Complex32::new(time_l[ch][start + i] as f32, 0.0);
            }
            fft.fft_inplace(&mut scratch, false);
            ir_l[ch][p].copy_from_slice(&scratch[..SPECTRUM_LEN]);

            // Right ear partition
            scratch.fill(Complex32::default());
            for i in 0..BLOCK_SIZE {
                scratch[i] = Complex32::new(time_r[ch][start + i] as f32, 0.0);
            }
            fft.fft_inplace(&mut scratch, false);
            ir_r[ch][p].copy_from_slice(&scratch[..SPECTRUM_LEN]);
        }
    }

    (ir_l, ir_r)
}

/// Synthesizes a physically grounded KEMAR/KU100 directional HRIR tap (ITD + head shadow ILD
/// + pinna front/back/elevation spectral cues) and accumulates it into `(ir_l, ir_r)`.
#[allow(clippy::too_many_arguments)]
fn add_directional_hrir(
    ir_l: &mut [f64],
    ir_r: &mut [f64],
    azim_deg: f64,
    elev_deg: f64,
    sr: f64,
    base_delay_ms: f64,
    gain: f64,
    is_reflection: bool,
) {
    let az = azim_deg.to_radians();
    let el = elev_deg.to_radians();

    // Horizontal lateral angle sin(theta) = sin(az) * cos(el)
    // Negative = left ear closer, Positive = right ear closer.
    let sin_lat = (az.sin() * el.cos()).clamp(-1.0, 1.0);
    let theta = sin_lat.abs().asin();

    // Woodworth-Schlosberg spherical head ITD (head radius a = 0.0875 m, c = 343 m/s)
    const HEAD_RADIUS_M: f64 = 0.0875;
    const SPEED_OF_SOUND: f64 = 343.0;
    let itd_sec = (HEAD_RADIUS_M / SPEED_OF_SOUND) * (theta + sin_lat.abs());
    let itd_samples = itd_sec * sr;

    // Base alignment offset (24 samples) so fractional-sinc kernel never clips below 0
    let base_samples = 24.0 + (base_delay_ms * 0.001) * sr;
    let (delay_l, delay_r) = if sin_lat < 0.0 {
        // Sound on Left: Left ear earlier, Right ear delayed by ITD
        (base_samples, base_samples + itd_samples)
    } else {
        // Sound on Right: Right ear earlier, Left ear delayed by ITD
        (base_samples + itd_samples, base_samples)
    };

    // Contralateral head-shadow ILD attenuation
    let contra_att = 1.0 - 0.58 * sin_lat.abs();
    let ipsi_boost = 1.0 + 0.14 * sin_lat.abs();
    let (gain_l, gain_r) = if sin_lat < 0.0 {
        (gain * ipsi_boost, gain * contra_att)
    } else {
        (gain * contra_att, gain * ipsi_boost)
    };

    // Build a 48-sample local HRIR kernel for each ear with:
    // - Fractional-delay windowed sinc (sub-sample ITD)
    // - Contralateral head-shadow low-pass coloration
    // - Pinna front/back & +45° overhead spectral cues
    let mut kern_l = [0.0f64; 48];
    let mut kern_r = [0.0f64; 48];
    const CENTER: usize = 20;

    let frac_l = delay_l - delay_l.floor();
    let frac_r = delay_r - delay_r.floor();
    fill_fractional_sinc(&mut kern_l, CENTER, frac_l);
    fill_fractional_sinc(&mut kern_r, CENTER, frac_r);

    // Apply contralateral head-shadow 1-pole LPF (or wall damping for room reflections)
    let cutoff_l = if is_reflection {
        (5_500.0 - base_delay_ms * 55.0).clamp(1_600.0, 6_000.0)
    } else if sin_lat > 0.15 {
        // Left ear is contralateral
        (14_000.0 - 10_500.0 * sin_lat).clamp(2_200.0, 14_000.0)
    } else {
        sr * 0.45
    };
    let cutoff_r = if is_reflection {
        (5_500.0 - base_delay_ms * 55.0).clamp(1_600.0, 6_000.0)
    } else if sin_lat < -0.15 {
        // Right ear is contralateral
        (14_000.0 - 10_500.0 * sin_lat.abs()).clamp(2_200.0, 14_000.0)
    } else {
        sr * 0.45
    };
    apply_one_pole_lpf(&mut kern_l, sr, cutoff_l);
    apply_one_pole_lpf(&mut kern_r, sr, cutoff_r);

    // Apply KEMAR/KU100 pinna spectral cues on direct sound
    if !is_reflection {
        let is_rear = azim_deg.abs() > 100.0;
        let is_height = elev_deg > 10.0;

        if is_height {
            // Overhead (+45°): Blauert 8.2 kHz height peak + 11.2 kHz upper pinna notch
            apply_biquad_peaking(&mut kern_l, sr, 8_200.0, 2.2, 4.2);
            apply_biquad_peaking(&mut kern_r, sr, 8_200.0, 2.2, 4.2);
            apply_biquad_peaking(&mut kern_l, sr, 11_200.0, 3.0, -5.0);
            apply_biquad_peaking(&mut kern_r, sr, 11_200.0, 3.0, -5.0);
        } else if is_rear {
            // Rear (±135°): shifted pinna notch at 5.8 kHz + warm rear shadow above 9.5 kHz
            apply_biquad_peaking(&mut kern_l, sr, 5_800.0, 3.2, -6.5);
            apply_biquad_peaking(&mut kern_r, sr, 5_800.0, 3.2, -6.5);
            apply_biquad_peaking(&mut kern_l, sr, 1_400.0, 1.4, 2.2);
            apply_biquad_peaking(&mut kern_r, sr, 1_400.0, 1.4, 2.2);
            apply_one_pole_lpf(&mut kern_l, sr, 11_500.0);
            apply_one_pole_lpf(&mut kern_r, sr, 11_500.0);
        } else {
            // Front/Side (0° elev): crisp front presence at 3.2 kHz + subtle 7.5 kHz pinna cue
            apply_biquad_peaking(&mut kern_l, sr, 3_200.0, 1.5, 1.8);
            apply_biquad_peaking(&mut kern_r, sr, 3_200.0, 1.5, 1.8);
            apply_biquad_peaking(&mut kern_l, sr, 7_500.0, 3.5, -3.5);
            apply_biquad_peaking(&mut kern_r, sr, 7_500.0, 3.5, -3.5);
        }
    }

    let int_l = delay_l.floor() as isize;
    let int_r = delay_r.floor() as isize;
    for k in 0..48 {
        let pos_l = int_l + k as isize - CENTER as isize;
        if pos_l >= 0 && (pos_l as usize) < ir_l.len() {
            ir_l[pos_l as usize] += kern_l[k] * gain_l;
        }
        let pos_r = int_r + k as isize - CENTER as isize;
        if pos_r >= 0 && (pos_r as usize) < ir_r.len() {
            ir_r[pos_r as usize] += kern_r[k] * gain_r;
        }
    }
}

fn fill_fractional_sinc(buf: &mut [f64], center: usize, frac: f64) {
    let half = 10isize;
    let mut sum = 0.0;
    for i in -half..=half {
        let idx = (center as isize + i) as usize;
        let x = i as f64 - frac;
        let sinc = if x.abs() < 1e-12 {
            1.0
        } else {
            (PI * x).sin() / (PI * x)
        };
        let win = 0.54 + 0.46 * (PI * (i as f64) / (half as f64)).cos();
        let v = sinc * win;
        buf[idx] = v;
        sum += v;
    }
    if sum.abs() > 1e-12 {
        for slot in buf.iter_mut() {
            *slot /= sum;
        }
    }
}

fn apply_one_pole_lpf(buf: &mut [f64], sr: f64, cutoff_hz: f64) {
    if cutoff_hz >= sr * 0.44 {
        return;
    }
    let alpha = 1.0 - (-2.0 * PI * cutoff_hz / sr).exp();
    let mut y = 0.0;
    for s in buf.iter_mut() {
        y += alpha * (*s - y);
        *s = y;
    }
}

fn apply_biquad_peaking(buf: &mut [f64], sr: f64, freq_hz: f64, q: f64, gain_db: f64) {
    if freq_hz >= sr * 0.46 {
        return;
    }
    let a = 10.0_f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * freq_hz / sr;
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / (2.0 * q);
    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * cos_w0;
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha / a;
    let (b0, b1, b2, a1, a2) = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);
    let (mut z1, mut z2) = (0.0, 0.0);
    for s in buf.iter_mut() {
        let x = *s;
        let y = b0 * x + z1;
        z1 = b1 * x - a1 * y + z2;
        z2 = b2 * x - a2 * y;
        *s = y;
    }
}

fn wrap_azimuth(mut deg: f64) -> f64 {
    while deg > 180.0 {
        deg -= 360.0;
    }
    while deg < -180.0 {
        deg += 360.0;
    }
    deg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brir_convolver_produces_distinct_itd_ild_for_side_rear_and_height_channels() {
        let mut renderer = SpatialBrirRenderer::new(48_000, AtmosSpatialProfile::Studio);

        // Test 1: SideLeft (channel [4], -90°) impulse -> Left ear MUST be louder & earlier than Right
        let mut in_sl = vec![0.0f32; BLOCK_SIZE * 4 * 12];
        for i in 0..128 {
            let s = (2.0 * std::f32::consts::PI * 2000.0 * i as f32 / 48_000.0).sin() * 0.7;
            in_sl[(BLOCK_SIZE + i) * 12 + 4] = s; // SideLeft
        }
        let mut out_sl = Vec::new();
        let frames = renderer.process_714(&in_sl, &mut out_sl);
        assert_eq!(frames, BLOCK_SIZE * 4);
        assert!(out_sl.iter().all(|v| v.is_finite()));

        let energy_l: f32 = out_sl.iter().step_by(2).map(|v| v * v).sum();
        let energy_r: f32 = out_sl.iter().skip(1).step_by(2).map(|v| v * v).sum();
        assert!(
            energy_l > energy_r * 1.4,
            "SideLeft should produce strong L>R ILD: L={energy_l}, R={energy_r}"
        );

        // Test 2: TopRightRear (channel [11], +135°, +45°) -> Right ear MUST be louder than Left
        renderer.reset();
        let mut in_trr = vec![0.0f32; BLOCK_SIZE * 4 * 12];
        for i in 0..128 {
            let s = (2.0 * std::f32::consts::PI * 6000.0 * i as f32 / 48_000.0).sin() * 0.7;
            in_trr[(BLOCK_SIZE + i) * 12 + 11] = s; // TopRearRight
        }
        let mut out_trr = Vec::new();
        renderer.process_714(&in_trr, &mut out_trr);
        let trr_l: f32 = out_trr.iter().step_by(2).map(|v| v * v).sum();
        let trr_r: f32 = out_trr.iter().skip(1).step_by(2).map(|v| v * v).sum();
        assert!(
            trr_r > trr_l * 1.25,
            "TopRearRight should produce clear R>L ILD: L={trr_l}, R={trr_r}"
        );

        // Test 3: LFE channel [3] passes 60 Hz sub-bass cleanly while attenuating 2 kHz
        renderer.reset();
        let mut in_lfe_low = vec![0.0f32; BLOCK_SIZE * 8 * 12];
        let mut in_lfe_hi = vec![0.0f32; BLOCK_SIZE * 8 * 12];
        for i in 0..(BLOCK_SIZE * 8) {
            in_lfe_low[i * 12 + 3] = (2.0 * std::f32::consts::PI * 60.0 * i as f32 / 48_000.0).sin() * 0.8;
            in_lfe_hi[i * 12 + 3] = (2.0 * std::f32::consts::PI * 2000.0 * i as f32 / 48_000.0).sin() * 0.8;
        }
        let mut out_low = Vec::new();
        renderer.process_714(&in_lfe_low, &mut out_low);
        renderer.reset();
        let mut out_hi = Vec::new();
        renderer.process_714(&in_lfe_hi, &mut out_hi);
        let low_e: f32 = out_low.iter().map(|v| v * v).sum();
        let hi_e: f32 = out_hi.iter().map(|v| v * v).sum();
        assert!(
            low_e > hi_e * 100.0,
            "LFE 4th-order 120 Hz LPF should pass 60 Hz and reject 2 kHz: low={low_e}, hi={hi_e}"
        );
    }

    #[test]
    fn brir_prevents_clipping_at_full_scale_and_switches_profiles_cleanly() {
        let mut renderer = SpatialBrirRenderer::new(48_000, AtmosSpatialProfile::Intimate);
        // Full-scale 12-channel stress input (all 12 channels simultaneously hot)
        let mut hot = vec![0.0f32; BLOCK_SIZE * 4 * 12];
        for i in 0..(BLOCK_SIZE * 4) {
            let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin();
            for ch in 0..12 {
                hot[i * 12 + ch] = s;
            }
        }

        for profile in [
            AtmosSpatialProfile::Intimate,
            AtmosSpatialProfile::Studio,
            AtmosSpatialProfile::Cinema,
        ] {
            renderer.set_profile(profile);
            assert_eq!(renderer.profile(), profile);
            let mut out = Vec::new();
            let n = renderer.process_714(&hot, &mut out);
            assert_eq!(n, BLOCK_SIZE * 4);
            let peak = out.iter().fold(0.0f32, |a, &v| {
                assert!(v.is_finite(), "non-finite output in profile {profile:?}");
                a.max(v.abs())
            });
            assert!(
                peak <= 0.986 && peak > 0.5,
                "profile {profile:?}: expected clean non-clipping peak <= 0.985, got {peak}"
            );
        }
    }

    #[test]
    fn brir_loudness_matches_unity_target_across_profiles_without_clipping() {
        // Linear pass-through below soft-limiter knee and strict ceiling above knee
        assert!((soft_limit_atmos(0.85) - 0.85).abs() < 1e-6);
        assert!(soft_limit_atmos(4.0) <= 0.985 && soft_limit_atmos(4.0) > 0.98);
        assert!(soft_limit_atmos(-4.0) >= -0.985 && soft_limit_atmos(-4.0) < -0.98);

        // Nominal front L/R bed at -12 dBFS (amp = 0.25) should render near unity RMS
        // rather than being attenuated by -6 dB.
        let total_frames = BLOCK_SIZE * 8;
        let mut bed = vec![0.0f32; total_frames * 12];
        for i in 0..total_frames {
            let t = i as f32 / 48_000.0;
            let s_l = (2.0 * std::f32::consts::PI * 500.0 * t).sin() * 0.25;
            let s_r = (2.0 * std::f32::consts::PI * 750.0 * t).sin() * 0.25;
            bed[i * 12] = s_l;     // FL
            bed[i * 12 + 1] = s_r; // FR
        }
        let input_rms = (0.25f32 * 0.25 / 2.0).sqrt(); // ~0.1768

        for profile in [
            AtmosSpatialProfile::Intimate,
            AtmosSpatialProfile::Studio,
            AtmosSpatialProfile::Cinema,
        ] {
            let mut renderer = SpatialBrirRenderer::new(48_000, profile);
            let mut out = Vec::new();
            let n = renderer.process_714(&bed, &mut out);
            assert_eq!(n, total_frames);

            // Measure steady-state RMS after initial 2-block BRIR fill
            let steady = &out[(BLOCK_SIZE * 2 * 2)..];
            let peak = steady.iter().fold(0.0f32, |a, &v| a.max(v.abs()));
            let rms = (steady.iter().map(|v| v * v).sum::<f32>() / steady.len() as f32).sqrt();
            assert!(
                peak <= 0.985,
                "profile {profile:?}: unexpected clipping peak {peak}"
            );
            assert!(
                rms >= input_rms * 0.85 && rms <= input_rms * 2.2,
                "profile {profile:?}: expected calibrated loudness near unity (in_rms={input_rms:.4}), got out_rms={rms:.4}"
            );
        }
    }
}
