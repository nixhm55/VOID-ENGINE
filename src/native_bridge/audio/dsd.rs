use super::stream::AudioStream;
use std::io::{self, Read, Seek, SeekFrom};

/// DSF file header size (28-byte DSD chunk + 52-byte fmt chunk + 12-byte data chunk header).
pub(crate) const DSF_HEADER_BYTES: usize = 92;

/// DSD idle/silence byte (alternating 1/0 pattern = 0.0 DC).
const DSD_SILENCE_BYTE: u8 = 0x69;

/// Stage-2 FIR length (odd, linear-phase symmetric) at 352.8 kHz -> 88.2 kHz (4x decimation).
/// With Kaiser beta = 11.0 (~110 dB stopband) and fc = 26.0 kHz:
/// - Passband is flat 0..20 kHz
/// - Ultrasonic stopband reaches >110 dB attenuation by ~33 kHz (well below 44.1 kHz Nyquist).
const STAGE2_TAPS: usize = 191;
const STAGE2_DECIM: usize = 4;

/// Maximum channels decoded simultaneously for multichannel SACD downmix.
const MAX_SACD_CHANNELS: usize = 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DsdContainer {
    Dsf,
    Dff,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DsdOutputMode {
    /// Decimate 1-bit DSD to 32-bit float PCM (works on all speakers/headphones/PCs).
    Pcm { target_rate: u32 },
    /// Pack 16 DSD bits + 8-bit DoP marker (`0x05`/`0xFA`) into 24-bit PCM-in-f32
    /// at `dsd_rate / 16` (176.4 kHz for DSD64, 352.8 kHz for DSD128).
    DoP { carrier_rate: u32 },
}

#[derive(Clone, Debug)]
pub(crate) struct DsdInfo {
    pub(crate) container: DsdContainer,
    pub(crate) sample_rate_hz: u32, // 2_822_400 (DSD64) .. 22_579_200 (DSD512)
    pub(crate) channels: u16,
    pub(crate) total_dsd_samples: u64,
    pub(crate) data_offset: u64,
    pub(crate) data_bytes: u64,
    pub(crate) block_size_per_channel: usize, // 4096 for DSF, 1 for DFF
    pub(crate) lsb_first: bool,               // true for DSF (bits_per_sample == 1), false for DFF
    pub(crate) metadata_pointer: u64,         // DSF tail ID3v2 offset (0 if none)
}

impl DsdInfo {
    pub(crate) fn format_badge(&self) -> &'static str {
        match self.sample_rate_hz {
            0..=3_500_000 => "DSD64",
            3_500_001..=7_000_000 => "DSD128",
            7_000_001..=14_000_000 => "DSD256",
            _ => "DSD512",
        }
    }

    pub(crate) fn duration_sec(&self) -> f64 {
        if self.sample_rate_hz == 0 {
            return 0.0;
        }
        self.total_dsd_samples as f64 / self.sample_rate_hz as f64
    }

    /// Required PCM carrier rate for DoP (DSD over PCM): DSD64 -> 176.4 kHz, DSD128 -> 352.8 kHz.
    #[allow(dead_code)]
    pub(crate) fn dop_carrier_rate(&self) -> u32 {
        self.sample_rate_hz / 16
    }

    /// Recommended decimated PCM rate (always an integer multiple of 44.1 kHz
    /// so decimation is an exact power-of-2 ratio: 32x, 64x, 128x, or 256x).
    pub(crate) fn default_pcm_rate(&self) -> u32 {
        // 88.2 kHz preserves ultrasonic smoothness while keeping CPU minimal on
        // 8 GB Apple Silicon & older x64 Windows machines.
        88_200
    }
}

/// Parses a 92-byte `.dsf` header without reading any audio payload.
pub(crate) fn parse_dsf_header(header: &[u8]) -> io::Result<DsdInfo> {
    if header.len() < DSF_HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "DSF header shorter than 92 bytes",
        ));
    }
    if &header[0..4] != b"DSD " || &header[28..32] != b"fmt " || &header[80..84] != b"data" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid DSF chunk signatures",
        ));
    }

    let metadata_pointer = u64::from_le_bytes(header[20..28].try_into().unwrap());
    let channels = u32::from_le_bytes(header[52..56].try_into().unwrap()) as u16;
    let sample_rate_hz = u32::from_le_bytes(header[56..60].try_into().unwrap());
    let bits_per_sample = u32::from_le_bytes(header[60..64].try_into().unwrap());
    let total_dsd_samples = u64::from_le_bytes(header[64..72].try_into().unwrap());
    let block_size = u32::from_le_bytes(header[72..76].try_into().unwrap()) as usize;
    let data_chunk_size = u64::from_le_bytes(header[84..92].try_into().unwrap());

    if channels == 0 || sample_rate_hz == 0 || block_size == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid DSF format parameters",
        ));
    }

    Ok(DsdInfo {
        container: DsdContainer::Dsf,
        sample_rate_hz,
        channels,
        total_dsd_samples,
        data_offset: DSF_HEADER_BYTES as u64,
        data_bytes: data_chunk_size.saturating_sub(12),
        block_size_per_channel: block_size,
        lsb_first: bits_per_sample == 1,
        metadata_pointer,
    })
}

/// Parses a `.dff` (DSDIFF Big-Endian) header from `stream`.
pub(crate) fn parse_dff_header(stream: &mut AudioStream) -> io::Result<DsdInfo> {
    stream.seek(SeekFrom::Start(0))?;
    let mut head = [0u8; 16];
    stream.read_exact(&mut head)?;
    if &head[0..4] != b"FRM8" || &head[12..16] != b"DSD " {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid DFF (DSDIFF) signature",
        ));
    }

    let form_end = 12 + u64::from_be_bytes(head[4..12].try_into().unwrap());
    let mut sample_rate_hz = 2_822_400u32;
    let mut channels = 2u16;
    let mut data_offset = 0u64;
    let mut data_bytes = 0u64;

    while stream.position() + 12 <= form_end {
        let mut chunk = [0u8; 12];
        if stream.read_exact(&mut chunk).is_err() {
            break;
        }
        let id = &chunk[0..4];
        let size = u64::from_be_bytes(chunk[4..12].try_into().unwrap());
        let body_start = stream.position();

        match id {
            b"PROP" => {
                let mut prop_type = [0u8; 4];
                stream.read_exact(&mut prop_type)?;
                let prop_end = body_start + size;
                while stream.position() + 12 <= prop_end {
                    let mut sub = [0u8; 12];
                    if stream.read_exact(&mut sub).is_err() {
                        break;
                    }
                    let sub_id = &sub[0..4];
                    let sub_size = u64::from_be_bytes(sub[4..12].try_into().unwrap());
                    let sub_body = stream.position();
                    if sub_id == b"FS  " && sub_size >= 4 {
                        let mut b = [0u8; 4];
                        stream.read_exact(&mut b)?;
                        sample_rate_hz = u32::from_be_bytes(b);
                    } else if sub_id == b"CHNL" && sub_size >= 2 {
                        let mut b = [0u8; 2];
                        stream.read_exact(&mut b)?;
                        channels = u16::from_be_bytes(b);
                    }
                    stream.seek(SeekFrom::Start(sub_body + sub_size + (sub_size & 1)))?;
                }
            }
            b"DSD " => {
                data_offset = body_start;
                data_bytes = size;
                break;
            }
            _ => {}
        }

        stream.seek(SeekFrom::Start(body_start + size + (size & 1)))?;
    }

    if data_offset == 0 || data_bytes == 0 || channels == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DFF file is missing uncompressed DSD audio data chunk",
        ));
    }

    let total_dsd_samples = (data_bytes / channels as u64) * 8;
    Ok(DsdInfo {
        container: DsdContainer::Dff,
        sample_rate_hz,
        channels,
        total_dsd_samples,
        data_offset,
        data_bytes,
        block_size_per_channel: 1,
        lsb_first: false,
        metadata_pointer: 0,
    })
}

/// Probes whether `stream` is a `.dsf` or `.dff` file using only the header.
pub(crate) fn probe_dsd(stream: &mut AudioStream) -> io::Result<Option<DsdInfo>> {
    let mut magic = [0u8; 92];
    let n = stream.read_range_at(0, &mut magic)?;
    if n >= DSF_HEADER_BYTES && &magic[0..4] == b"DSD " {
        return Ok(Some(parse_dsf_header(&magic)?));
    }
    if n >= 16 && &magic[0..4] == b"FRM8" && &magic[12..16] == b"DSD " {
        return Ok(Some(parse_dff_header(stream)?));
    }
    Ok(None)
}

/// Zero-waste `.dsf` tail ID3v2 reader: follows `metadata_pointer` directly via
/// HTTP Range / file seek without ever touching the audio payload.
pub(crate) fn read_dsf_id3v2_tail(
    stream: &mut AudioStream,
    info: &DsdInfo,
) -> io::Result<Option<Vec<u8>>> {
    if info.container != DsdContainer::Dsf || info.metadata_pointer == 0 {
        return Ok(None);
    }
    let Some(total_len) = stream.len() else {
        return Ok(None);
    };
    if info.metadata_pointer >= total_len {
        return Ok(None);
    }
    // Cap metadata tail read at 12 MiB (covers even 6.6 MiB 4K cover art).
    let tail_len = (total_len - info.metadata_pointer).min(12 * 1024 * 1024) as usize;
    let mut buf = vec![0u8; tail_len];
    let read = stream.read_range_at(info.metadata_pointer, &mut buf)?;
    buf.truncate(read);
    if buf.len() >= 10 && &buf[0..3] == b"ID3" {
        Ok(Some(buf))
    } else {
        Ok(None)
    }
}

/// Zero-order modified Bessel function of the first kind $I_0(x)$ for Kaiser windowing.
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

/// Designs a normalized linear-phase Kaiser-windowed sinc low-pass FIR filter.
fn design_kaiser_sinc_lpf(num_taps: usize, sample_rate: f64, cutoff_hz: f64, beta: f64) -> Vec<f64> {
    let mut taps = vec![0.0f64; num_taps];
    let fc = (cutoff_hz / sample_rate).clamp(0.001, 0.49);
    let m = (num_taps - 1) as f64;
    let half_m = m * 0.5;
    let inv_i0_beta = 1.0 / bessel_i0(beta);
    let mut sum = 0.0;

    for (i, slot) in taps.iter_mut().enumerate() {
        let n = i as f64 - half_m;
        let sinc = if n.abs() < 1e-12 {
            2.0 * fc
        } else {
            let x = 2.0 * std::f64::consts::PI * fc * n;
            x.sin() / (std::f64::consts::PI * n)
        };
        let norm = (2.0 * i as f64 / m) - 1.0;
        let rad = (1.0 - norm * norm).max(0.0).sqrt();
        let win = bessel_i0(beta * rad) * inv_i0_beta;
        let val = sinc * win;
        *slot = val;
        sum += val;
    }

    if sum.abs() > 1e-12 {
        for slot in &mut taps {
            *slot /= sum;
        }
    }
    taps
}

/// Precomputed byte-LUT FIR for Stage 1 (full 1-bit DSD rate -> 352.8 kHz).
/// Each byte slot `k` maps any 8-bit DSD byte (respecting `lsb_first` for DSF
/// or MSB-first for DFF) directly to the exact dot product with the 8 FIR taps
/// `h[8*k .. 8*k+8]`.
struct Stage1ByteFir {
    tables: Vec<[f32; 256]>,
    bytes_per_sample: usize,
    hist: Vec<Vec<u8>>,
    hist_pos: usize,
}

impl Stage1ByteFir {
    fn new(dsd_rate: u32, intermediate_rate: u32, lsb_first: bool, channels: usize) -> Self {
        let ratio_bits = (dsd_rate / intermediate_rate.max(88_200)).max(8);
        let bytes_per_sample = (ratio_bits / 8).max(1) as usize;
        // 12 * bytes_per_sample bytes = 96 taps for DSD64, 192 for DSD128,
        // 384 for DSD256, 768 for DSD512 -> >110 dB stopband rejection above 290 kHz.
        let tap_bytes = (12 * bytes_per_sample).max(12);
        let num_taps = tap_bytes * 8;
        let cutoff_hz = (intermediate_rate as f64 * 0.17).clamp(45_000.0, 65_000.0);
        let taps = design_kaiser_sinc_lpf(num_taps, dsd_rate as f64, cutoff_hz, 11.0);

        let mut tables = vec![[0.0f32; 256]; tap_bytes];
        for (byte_idx, table) in tables.iter_mut().enumerate() {
            let base = byte_idx * 8;
            for (byte_val, slot) in table.iter_mut().enumerate() {
                let mut acc = 0.0f64;
                for bit in 0..8 {
                    let is_one = if lsb_first {
                        ((byte_val >> bit) & 1) != 0
                    } else {
                        ((byte_val >> (7 - bit)) & 1) != 0
                    };
                    let sample = if is_one { 1.0 } else { -1.0 };
                    acc += sample * taps[base + bit];
                }
                *slot = acc as f32;
            }
        }

        let active_ch = channels.clamp(1, MAX_SACD_CHANNELS);
        Self {
            tables,
            bytes_per_sample,
            hist: vec![vec![DSD_SILENCE_BYTE; tap_bytes]; active_ch],
            hist_pos: 0,
        }
    }

    fn reset(&mut self) {
        for ch_hist in &mut self.hist {
            ch_hist.fill(DSD_SILENCE_BYTE);
        }
        self.hist_pos = 0;
    }

    #[inline(always)]
    fn push_and_decimate(&mut self, channel_bytes: &[u8]) -> (f32, f32) {
        let len = self.tables.len();
        let active_ch = self.hist.len();
        let stride = self.bytes_per_sample;

        for b in 0..stride {
            let write_idx = self.hist_pos;
            for ch in 0..active_ch {
                self.hist[ch][write_idx] = channel_bytes[ch * stride + b];
            }
            self.hist_pos = if write_idx + 1 == len { 0 } else { write_idx + 1 };
        }

        // `self.hist_pos` now points to the oldest byte in the ring buffer.
        let oldest = self.hist_pos;
        if active_ch == 1 {
            let v = self.convolve_channel(0, oldest);
            return (v, v);
        }
        if active_ch == 2 {
            let l = self.convolve_channel(0, oldest);
            let r = self.convolve_channel(1, oldest);
            return (l, r);
        }

        // Multichannel SACD (3.0, 5.0, 5.1, 6ch) ITU-R downmix to stereo
        let fl = self.convolve_channel(0, oldest);
        let fr = self.convolve_channel(1, oldest);
        let c = self.convolve_channel(2, oldest) * 0.7071;
        let (ls, rs, lfe, norm) = if active_ch >= 6 {
            let lfe_s = self.convolve_channel(3, oldest) * 0.25;
            let ls_s = self.convolve_channel(4, oldest) * 0.5;
            let rs_s = self.convolve_channel(5, oldest) * 0.5;
            (ls_s, rs_s, lfe_s, 0.6)
        } else if active_ch == 5 {
            let ls_s = self.convolve_channel(3, oldest) * 0.5;
            let rs_s = self.convolve_channel(4, oldest) * 0.5;
            (ls_s, rs_s, 0.0, 0.65)
        } else {
            (0.0, 0.0, 0.0, 0.75)
        };
        ((fl + c + ls + lfe) * norm, (fr + c + rs + lfe) * norm)
    }

    #[inline(always)]
    fn convolve_channel(&self, ch: usize, oldest: usize) -> f32 {
        let len = self.tables.len();
        let hist = &self.hist[ch];
        let mut acc = 0.0f32;
        let first_part = len - oldest;
        for k in 0..first_part {
            acc += self.tables[k][hist[oldest + k] as usize];
        }
        for k in 0..oldest {
            acc += self.tables[first_part + k][hist[k] as usize];
        }
        acc
    }
}

/// Stage-2 steep Kaiser-windowed sinc FIR decimator (352.8 kHz -> 88.2 kHz, 4x).
struct Stage2StereoFir {
    taps: [f32; STAGE2_TAPS],
    hist_l: [f32; STAGE2_TAPS],
    hist_r: [f32; STAGE2_TAPS],
    pos: usize,
}

impl Stage2StereoFir {
    fn new(intermediate_rate: u32, output_rate: u32) -> Self {
        let cutoff_hz = (output_rate as f64 * 0.295).clamp(22_000.0, 26_500.0);
        let taps_f64 = design_kaiser_sinc_lpf(STAGE2_TAPS, intermediate_rate as f64, cutoff_hz, 11.0);
        let mut taps = [0.0f32; STAGE2_TAPS];
        for (dst, &src) in taps.iter_mut().zip(taps_f64.iter()) {
            *dst = src as f32;
        }
        Self {
            taps,
            hist_l: [0.0; STAGE2_TAPS],
            hist_r: [0.0; STAGE2_TAPS],
            pos: 0,
        }
    }

    fn reset(&mut self) {
        self.hist_l.fill(0.0);
        self.hist_r.fill(0.0);
        self.pos = 0;
    }

    #[inline(always)]
    fn push(&mut self, l: f32, r: f32) {
        self.hist_l[self.pos] = l;
        self.hist_r[self.pos] = r;
        self.pos += 1;
        if self.pos == STAGE2_TAPS {
            self.pos = 0;
        }
    }

    #[inline(always)]
    fn compute(&self) -> (f32, f32) {
        let oldest = self.pos;
        let first_part = STAGE2_TAPS - oldest;
        let mut acc_l = 0.0f32;
        let mut acc_r = 0.0f32;
        for k in 0..first_part {
            let h = self.taps[k];
            let idx = oldest + k;
            acc_l += h * self.hist_l[idx];
            acc_r += h * self.hist_r[idx];
        }
        for k in 0..oldest {
            let h = self.taps[first_part + k];
            acc_l += h * self.hist_l[k];
            acc_r += h * self.hist_r[k];
        }
        (acc_l, acc_r)
    }
}

/// Real-time 1-bit DSD64..DSD512 decoder producing either:
/// - Clean multi-stage Kaiser-sinc FIR decimated 32-bit float stereo PCM (>110 dB ultrasonic rejection), OR
/// - Bit-exact DoP (DSD over PCM) stereo frames for explicitly capable external USB DACs.
pub(crate) struct DsdDecoder {
    stream: AudioStream,
    info: DsdInfo,
    mode: DsdOutputMode,
    decimation_bytes: usize, // DSD bytes per output PCM frame (4 for DSD64->88.2k, 16 for DSD256->88.2k)
    stage1: Stage1ByteFir,
    stage2: Stage2StereoFir,
    stage1_scratch: Vec<u8>,
    dsf_block_buf: Vec<u8>,
    dsf_block_pos: usize,
    dsf_block_valid: usize,
    dsd_samples_read: u64,
    dop_marker_toggle: bool,
}

impl DsdDecoder {
    pub(crate) fn new(
        mut stream: AudioStream,
        info: DsdInfo,
        mode: DsdOutputMode,
    ) -> io::Result<Self> {
        stream.seek(SeekFrom::Start(info.data_offset))?;

        let target_rate = match mode {
            DsdOutputMode::Pcm { target_rate } => target_rate.max(44_100),
            DsdOutputMode::DoP { carrier_rate } => carrier_rate.max(44_100),
        };
        let intermediate_rate = target_rate.saturating_mul(STAGE2_DECIM as u32);
        let stage1 = Stage1ByteFir::new(
            info.sample_rate_hz,
            intermediate_rate,
            info.lsb_first,
            info.channels as usize,
        );
        let stage2 = Stage2StereoFir::new(intermediate_rate, target_rate);

        let decimation_bytes = match mode {
            DsdOutputMode::Pcm { .. } => stage1.bytes_per_sample * STAGE2_DECIM,
            DsdOutputMode::DoP { .. } => 2, // 16 DSD bits = 2 bytes per DoP frame
        };

        let dsf_buf_size = if info.container == DsdContainer::Dsf {
            info.block_size_per_channel * info.channels as usize
        } else {
            4096 * info.channels as usize
        };
        let active_ch = (info.channels as usize).clamp(1, MAX_SACD_CHANNELS);
        let stage1_scratch = vec![DSD_SILENCE_BYTE; active_ch * stage1.bytes_per_sample];

        Ok(Self {
            stream,
            info,
            mode,
            decimation_bytes,
            stage1,
            stage2,
            stage1_scratch,
            dsf_block_buf: vec![0u8; dsf_buf_size],
            dsf_block_pos: 0,
            dsf_block_valid: 0,
            dsd_samples_read: 0,
            dop_marker_toggle: false,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn info(&self) -> &DsdInfo {
        &self.info
    }

    #[allow(dead_code)]
    pub(crate) fn output_sample_rate(&self) -> u32 {
        match self.mode {
            DsdOutputMode::Pcm { target_rate } => target_rate,
            DsdOutputMode::DoP { carrier_rate } => carrier_rate,
        }
    }

    pub(crate) fn position_sec(&self) -> f64 {
        if self.info.sample_rate_hz == 0 {
            return 0.0;
        }
        self.dsd_samples_read as f64 / self.info.sample_rate_hz as f64
    }

    pub(crate) fn seek_sec(&mut self, sec: f64) -> io::Result<()> {
        let clamped_sec = sec.clamp(0.0, self.info.duration_sec());
        let target_dsd_sample = (clamped_sec * self.info.sample_rate_hz as f64) as u64;
        let bytes_per_ch = target_dsd_sample / 8;

        let byte_offset = match self.info.container {
            DsdContainer::Dsf => {
                let blk = self.info.block_size_per_channel as u64;
                let block_idx = bytes_per_ch / blk;
                block_idx * blk * self.info.channels as u64
            }
            DsdContainer::Dff => {
                let aligned = (bytes_per_ch / 2) * 2;
                aligned * self.info.channels as u64
            }
        };

        let clamped_offset = byte_offset.min(self.info.data_bytes);
        self.stream
            .seek(SeekFrom::Start(self.info.data_offset + clamped_offset))?;
        self.dsf_block_pos = 0;
        self.dsf_block_valid = 0;
        self.dsd_samples_read = (clamped_offset / self.info.channels as u64) * 8;
        self.dop_marker_toggle = false;
        self.stage1.reset();
        self.stage2.reset();
        Ok(())
    }

    /// Decodes up to `out_stereo.len() / 2` stereo frames into `out_stereo`
    /// without allocating. Returns the number of stereo frames written (`0` = EOF).
    pub(crate) fn decode_frames(&mut self, out_stereo: &mut [f32]) -> io::Result<usize> {
        let max_frames = out_stereo.len() / 2;
        let mut written = 0;

        while written < max_frames {
            let remaining_bits = self
                .info
                .total_dsd_samples
                .saturating_sub(self.dsd_samples_read);
            let remaining_bytes = (remaining_bits / 8) as usize;
            if remaining_bytes < self.decimation_bytes {
                break;
            }
            if self.dsf_block_pos >= self.dsf_block_valid {
                if !self.refill_block()? {
                    break;
                }
            }

            // Strictly clamp available bytes so trailing DSF block padding is never decoded.
            let avail_per_ch = (self.dsf_block_valid - self.dsf_block_pos).min(remaining_bytes);
            if avail_per_ch < self.decimation_bytes {
                // Advance to next block
                self.dsf_block_pos = self.dsf_block_valid;
                continue;
            }

            let frames_from_block = (avail_per_ch / self.decimation_bytes).min(max_frames - written);
            let ch = self.info.channels as usize;
            let active_ch = ch.clamp(1, MAX_SACD_CHANNELS);
            let blk = self.info.block_size_per_channel;

            match self.mode {
                DsdOutputMode::Pcm { .. } => {
                    let s1_stride = self.stage1.bytes_per_sample;
                    for _ in 0..frames_from_block {
                        for _ in 0..STAGE2_DECIM {
                            for c in 0..active_ch {
                                for b in 0..s1_stride {
                                    let idx = self.dsf_block_pos + b;
                                    self.stage1_scratch[c * s1_stride + b] =
                                        self.channel_byte(idx, c, ch, blk);
                                }
                            }
                            self.dsf_block_pos += s1_stride;
                            let (s1_l, s1_r) = self.stage1.push_and_decimate(&self.stage1_scratch);
                            self.stage2.push(s1_l, s1_r);
                        }
                        self.dsd_samples_read += (self.decimation_bytes * 8) as u64;

                        let (filt_l, filt_r) = self.stage2.compute();
                        // Standard +3 dB..+6 dB SACD gain alignment (DSD 0 dB = -6 dBFS PCM).
                        // Using 1.4142 (+3 dB) preserves headroom while matching PCM loudness.
                        out_stereo[written * 2] = (filt_l * 1.41421356).clamp(-1.0, 1.0);
                        out_stereo[written * 2 + 1] = (filt_r * 1.41421356).clamp(-1.0, 1.0);
                        written += 1;
                    }
                }
                DsdOutputMode::DoP { .. } => {
                    for _ in 0..frames_from_block {
                        let idx0 = self.dsf_block_pos;
                        let idx1 = self.dsf_block_pos + 1;
                        let (mut l0, mut r0) = self.read_lr_bytes(idx0, ch, blk);
                        let (mut l1, mut r1) = self.read_lr_bytes(idx1, ch, blk);
                        if self.info.lsb_first {
                            l0 = l0.reverse_bits();
                            l1 = l1.reverse_bits();
                            r0 = r0.reverse_bits();
                            r1 = r1.reverse_bits();
                        }
                        let marker: u8 = if self.dop_marker_toggle { 0xFA } else { 0x05 };
                        self.dop_marker_toggle = !self.dop_marker_toggle;

                        // Pack 24-bit DoP word [marker, msb_dsd, lsb_dsd] into signed 24-bit -> f32
                        let word_l = pack_dop_24(marker, l0, l1);
                        let word_r = pack_dop_24(marker, r0, r1);
                        out_stereo[written * 2] = word_l;
                        out_stereo[written * 2 + 1] = word_r;

                        self.dsf_block_pos += 2;
                        self.dsd_samples_read += 16;
                        written += 1;
                    }
                }
            }
        }

        Ok(written)
    }

    #[inline(always)]
    fn channel_byte(&self, idx: usize, channel: usize, ch: usize, blk: usize) -> u8 {
        match self.info.container {
            DsdContainer::Dsf => self.dsf_block_buf[channel * blk + idx],
            DsdContainer::Dff => self.dsf_block_buf[idx * ch + channel],
        }
    }

    #[inline(always)]
    fn read_lr_bytes(&self, idx: usize, ch: usize, blk: usize) -> (u8, u8) {
        match self.info.container {
            DsdContainer::Dsf => {
                let l = self.dsf_block_buf[idx];
                let r = if ch >= 2 {
                    self.dsf_block_buf[blk + idx]
                } else {
                    l
                };
                (l, r)
            }
            DsdContainer::Dff => {
                let base = idx * ch;
                let l = self.dsf_block_buf[base];
                let r = if ch >= 2 {
                    self.dsf_block_buf[base + 1]
                } else {
                    l
                };
                (l, r)
            }
        }
    }

    fn refill_block(&mut self) -> io::Result<bool> {
        let mut total = 0;
        while total < self.dsf_block_buf.len() {
            match self.stream.read(&mut self.dsf_block_buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if total == 0 {
            return Ok(false);
        }
        self.dsf_block_pos = 0;
        self.dsf_block_valid = match self.info.container {
            DsdContainer::Dsf => {
                if total >= self.info.block_size_per_channel * self.info.channels as usize {
                    self.info.block_size_per_channel
                } else {
                    total / self.info.channels as usize
                }
            }
            DsdContainer::Dff => total / self.info.channels as usize,
        };
        Ok(self.dsf_block_valid > 0)
    }
}

#[inline(always)]
fn pack_dop_24(marker: u8, dsd_hi: u8, dsd_lo: u8) -> f32 {
    let u24 = ((marker as u32) << 16) | ((dsd_hi as u32) << 8) | (dsd_lo as u32);
    // Sign-extend 24-bit integer to i32 and scale by 1 / 2^23
    let signed = ((u24 << 8) as i32) >> 8;
    signed as f32 / 8_388_608.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_bridge::audio::stream::StreamSpec;
    use std::collections::HashMap;

    fn make_synthetic_dsf(sample_rate: u32, block_size: usize) -> Vec<u8> {
        let channels = 2u32;
        let data_bytes = (block_size * channels as usize) as u64;
        let id3_offset = DSF_HEADER_BYTES as u64 + data_bytes;
        let id3 = b"ID3\x03\x00\x00\x00\x00\x00\x00";
        let total_size = id3_offset + id3.len() as u64;

        let mut out = Vec::with_capacity(total_size as usize);
        // DSD chunk (28 bytes)
        out.extend_from_slice(b"DSD ");
        out.extend_from_slice(&28u64.to_le_bytes());
        out.extend_from_slice(&total_size.to_le_bytes());
        out.extend_from_slice(&id3_offset.to_le_bytes());
        // fmt chunk (52 bytes)
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&52u64.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // version
        out.extend_from_slice(&0u32.to_le_bytes()); // format id (DSD raw)
        out.extend_from_slice(&2u32.to_le_bytes()); // stereo
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // bits_per_sample (LSB first)
        out.extend_from_slice(&((block_size as u64) * 8).to_le_bytes()); // sample count
        out.extend_from_slice(&(block_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved
        // data chunk header (12 bytes)
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(12 + data_bytes).to_le_bytes());
        // Audio payload: alternating high/low DSD density
        for ch in 0..2 {
            for i in 0..block_size {
                let byte = if (i / 16 + ch) % 2 == 0 { 0xFF } else { 0x00 };
                out.push(byte);
            }
        }
        out.extend_from_slice(id3);
        out
    }

    /// Generates a real 2nd-order sigma-delta modulated 1-bit LSB-first stereo `.dsf`
    /// containing a pure sine wave at `freq_hz`.
    fn make_sigma_delta_sine_dsf(
        sample_rate: u32,
        freq_hz: f64,
        amplitude: f64,
        num_blocks: usize,
    ) -> Vec<u8> {
        let channels = 2u32;
        let block_size = 4096usize;
        let total_bytes_per_ch = block_size * num_blocks;
        let total_samples_per_ch = (total_bytes_per_ch as u64) * 8;
        let data_bytes = (total_bytes_per_ch * channels as usize) as u64;
        let total_size = DSF_HEADER_BYTES as u64 + data_bytes;

        let mut out = Vec::with_capacity(total_size as usize);
        out.extend_from_slice(b"DSD ");
        out.extend_from_slice(&28u64.to_le_bytes());
        out.extend_from_slice(&total_size.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&52u64.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // LSB-first
        out.extend_from_slice(&total_samples_per_ch.to_le_bytes());
        out.extend_from_slice(&(block_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(12 + data_bytes).to_le_bytes());

        // 2nd-order sigma-delta modulator state per channel
        let mut int1 = [0.0f64; 2];
        let mut int2 = [0.0f64; 2];
        let mut sample_idx = 0u64;
        let omega = 2.0 * std::f64::consts::PI * freq_hz / sample_rate as f64;

        for _ in 0..num_blocks {
            let mut ch0 = vec![0u8; block_size];
            let mut ch1 = vec![0u8; block_size];
            for byte_i in 0..block_size {
                let mut b0 = 0u8;
                let mut b1 = 0u8;
                for bit in 0..8 {
                    let x = (omega * sample_idx as f64).sin() * amplitude;
                    sample_idx += 1;

                    for c in 0..2 {
                        let y = if int2[c] >= 0.0 { 1.0 } else { -1.0 };
                        int1[c] += x - y;
                        int2[c] += int1[c] - y;
                        if y > 0.0 {
                            if c == 0 {
                                b0 |= 1 << bit; // LSB-first
                            } else {
                                b1 |= 1 << bit;
                            }
                        }
                    }
                }
                ch0[byte_i] = b0;
                ch1[byte_i] = b1;
            }
            out.extend_from_slice(&ch0);
            out.extend_from_slice(&ch1);
        }

        out
    }

    /// Measures in-band SNR (20 Hz–20 kHz) of a 1 kHz sine wave using a 4-term
    /// Blackman-Harris windowed DFT (-92 dB sidelobes) so out-of-band 20–44 kHz
    /// sigma-delta transition energy does not skew the audible-band measurement.
    fn measure_audible_sine_snr_db(samples_mono: &[f32], sample_rate: f64, freq_hz: f64) -> f64 {
        let n = samples_mono.len().min(2048);
        let nf = n as f64;
        let two_pi = 2.0 * std::f64::consts::PI;

        let mut windowed = Vec::with_capacity(n);
        for (i, &s) in samples_mono[..n].iter().enumerate() {
            let phase = two_pi * i as f64 / nf;
            let w = 0.35875 - 0.48829 * phase.cos() + 0.14128 * (2.0 * phase).cos()
                - 0.01168 * (3.0 * phase).cos();
            windowed.push(s as f64 * w);
        }

        let k_min = (20.0 * nf / sample_rate).ceil().max(1.0) as usize;
        let k_max = ((20_000.0 * nf / sample_rate).floor() as usize).min(n / 2 - 1);
        let k_sig = (freq_hz * nf / sample_rate).round() as usize;

        let mut sig_pow = 0.0f64;
        let mut noise_pow = 0.0f64;
        let mut peak_bin = 0usize;
        let mut peak_mag2 = 0.0f64;
        for k in k_min..=k_max {
            let step = two_pi * k as f64 / nf;
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (i, &x) in windowed.iter().enumerate() {
                let angle = step * i as f64;
                re += x * angle.cos();
                im -= x * angle.sin();
            }
            let mag2 = re * re + im * im;
            if mag2 > peak_mag2 {
                peak_mag2 = mag2;
                peak_bin = k;
            }
            // 4-term Blackman-Harris main lobe spans ±3 bins around the fundamental
            if k.abs_diff(k_sig) <= 3 {
                sig_pow += mag2;
            } else {
                noise_pow += mag2;
            }
        }
        let peak_hz = peak_bin as f64 * sample_rate / nf;
        assert!(
            peak_bin.abs_diff(k_sig) <= 1,
            "expected peak near {freq_hz} Hz (bin {k_sig}), got {peak_hz:.1} Hz (bin {peak_bin})"
        );
        10.0 * (sig_pow / noise_pow.max(1e-18)).log10()
    }

    #[test]
    fn parses_dsf_header_and_metadata_pointer_zero_waste() {
        let dsf = make_synthetic_dsf(11_289_600, 4096);
        let info = parse_dsf_header(&dsf[..DSF_HEADER_BYTES]).unwrap();
        assert_eq!(info.format_badge(), "DSD256");
        assert_eq!(info.channels, 2);
        assert_eq!(info.sample_rate_hz, 11_289_600);
        assert_eq!(info.metadata_pointer, (DSF_HEADER_BYTES + 8192) as u64);
    }

    #[test]
    fn decimates_dsd64_and_dsd256_sigma_delta_sine_with_high_snr() {
        for (label, dsd_rate, blocks) in [
            ("dsd64", 2_822_400u32, 6usize),
            ("dsd256", 11_289_600u32, 24usize),
        ] {
            let path = std::env::temp_dir().join(format!("void_test_snr_{label}.dsf"));
            let dsf = make_sigma_delta_sine_dsf(dsd_rate, 1000.0, 0.45, blocks);
            std::fs::write(&path, dsf).unwrap();

            let spec = StreamSpec {
                source: path.to_string_lossy().into_owned(),
                headers: HashMap::new(),
                cache_limit_bytes: 4 * 1024 * 1024,
            };
            let mut stream = AudioStream::open(&spec, None).unwrap();
            let info = probe_dsd(&mut stream).unwrap().unwrap();
            let expected_frames =
                (info.total_dsd_samples / (dsd_rate / 88_200) as u64) as usize;
            let mut dec = DsdDecoder::new(
                stream,
                info,
                DsdOutputMode::Pcm {
                    target_rate: 88_200,
                },
            )
            .unwrap();

            let mut stereo = Vec::new();
            let mut chunk = vec![0.0f32; 2048];
            loop {
                let n = dec.decode_frames(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                stereo.extend_from_slice(&chunk[..n * 2]);
            }

            let left: Vec<f32> = stereo.iter().step_by(2).copied().collect();
            // Exact 1.000x frame-count check (4 bytes/frame DSD64, 16 bytes/frame DSD256)
            assert_eq!(
                left.len(),
                expected_frames,
                "{label}: expected exact {expected_frames} PCM frames at 88.2 kHz, got {}",
                left.len()
            );
            // Skip initial FIR warm-up transient (~256 samples)
            assert!(left.len() > 2048, "{label}: too few decoded samples");
            let steady = &left[256..left.len() - 64];
            let snr = measure_audible_sine_snr_db(steady, 88_200.0, 1000.0);
            assert!(
                snr > 65.0,
                "{label}: expected clean 1 kHz sine with audible-band SNR > 65 dB, got {snr:.1} dB"
            );

            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn decimates_dsd64_to_clean_pcm_and_packs_dop() {
        let path = std::env::temp_dir().join("void_test_dsd64.dsf");
        std::fs::write(&path, make_synthetic_dsf(2_822_400, 4096)).unwrap();

        let spec = StreamSpec {
            source: path.to_string_lossy().into_owned(),
            headers: HashMap::new(),
            cache_limit_bytes: 1024 * 1024,
        };
        let mut stream = AudioStream::open(&spec, None).unwrap();
        let info = probe_dsd(&mut stream).unwrap().unwrap();
        let tail = read_dsf_id3v2_tail(&mut stream, &info).unwrap();
        assert!(tail.is_some());

        let mut dec = DsdDecoder::new(
            stream,
            info.clone(),
            DsdOutputMode::Pcm {
                target_rate: 88_200,
            },
        )
        .unwrap();
        let mut pcm = vec![0.0f32; 512];
        let frames = dec.decode_frames(&mut pcm).unwrap();
        assert!(frames > 0);
        let peak = pcm.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
        assert!(peak > 0.05 && peak <= 1.0, "Unexpected DSD->PCM peak={peak}");

        // Verify DoP mode
        let stream2 = AudioStream::open(&spec, None).unwrap();
        let mut dop = DsdDecoder::new(
            stream2,
            info,
            DsdOutputMode::DoP {
                carrier_rate: 176_400,
            },
        )
        .unwrap();
        let mut dop_buf = vec![0.0f32; 64];
        let dop_frames = dop.decode_frames(&mut dop_buf).unwrap();
        assert!(dop_frames > 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn supports_dsd512_and_multichannel_downmix() {
        // Build a synthetic 6-channel (5.1) DSD512 DSF file
        let channels = 6u32;
        let block_size = 4096usize;
        let sample_rate = 22_579_200u32; // DSD512
        let data_bytes = (block_size * channels as usize) as u64;
        let total_size = DSF_HEADER_BYTES as u64 + data_bytes;

        let mut out = Vec::with_capacity(total_size as usize);
        out.extend_from_slice(b"DSD ");
        out.extend_from_slice(&28u64.to_le_bytes());
        out.extend_from_slice(&total_size.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&52u64.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&6u32.to_le_bytes()); // 5.1 channel type
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&((block_size as u64) * 8).to_le_bytes());
        out.extend_from_slice(&(block_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(12 + data_bytes).to_le_bytes());
        for ch in 0..channels as usize {
            for i in 0..block_size {
                let byte = if (i / 32 + ch) % 2 == 0 { 0xFF } else { 0x00 };
                out.push(byte);
            }
        }

        let path = std::env::temp_dir().join("void_test_dsd512_51.dsf");
        std::fs::write(&path, &out).unwrap();
        let spec = StreamSpec {
            source: path.to_string_lossy().into_owned(),
            headers: HashMap::new(),
            cache_limit_bytes: 1024 * 1024,
        };
        let mut stream = AudioStream::open(&spec, None).unwrap();
        let info = probe_dsd(&mut stream).unwrap().unwrap();
        assert_eq!(info.format_badge(), "DSD512");
        assert_eq!(info.channels, 6);

        let mut dec = DsdDecoder::new(
            stream,
            info,
            DsdOutputMode::Pcm {
                target_rate: 88_200,
            },
        )
        .unwrap();
        let mut pcm = vec![0.0f32; 256];
        let frames = dec.decode_frames(&mut pcm).unwrap();
        assert!(frames > 0);
        let peak = pcm.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
        assert!(peak > 0.01 && peak <= 1.0, "Unexpected 5.1 DSD512 peak={peak}");
        let _ = std::fs::remove_file(&path);
    }
}
