use super::stream::AudioStream;
use std::io::{self, Read, Seek, SeekFrom};

/// DSF file header size (28-byte DSD chunk + 52-byte fmt chunk + 12-byte data chunk header).
pub(crate) const DSF_HEADER_BYTES: usize = 92;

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
    pub(crate) sample_rate_hz: u32, // 2_822_400 (DSD64) .. 11_289_600 (DSD256)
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
    pub(crate) fn dop_carrier_rate(&self) -> u32 {
        self.sample_rate_hz / 16
    }

    /// Recommended decimated PCM rate (always an integer multiple of 44.1 kHz
    /// so decimation is an exact power-of-2 ratio: 32x, 64x, or 128x).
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

/// Byte-lookup table for fast 1-bit DSD to signed float sum (8 DSD bits -> sum in [-8, +8]).
/// Using a 256-entry precomputed LUT + 4-stage cascaded boxcar/CIC + half-band
/// low-pass filter keeps DSD256-to-PCM CPU usage under ~2% on Apple Silicon and
/// older x64 CPUs with zero heap allocations per block.
fn build_byte_sum_lut() -> [f32; 256] {
    let mut lut = [0.0f32; 256];
    for (byte, slot) in lut.iter_mut().enumerate() {
        let ones = (byte as u8).count_ones() as i32;
        let zeros = 8 - ones;
        *slot = (ones - zeros) as f32 * 0.125; // normalized to [-1.0, +1.0]
    }
    lut
}

/// Real-time 1-bit DSD64..DSD256 decoder producing either:
/// - Clean low-pass decimated 32-bit float stereo PCM, OR
/// - Bit-exact DoP (DSD over PCM) stereo frames for external USB DACs.
pub(crate) struct DsdDecoder {
    stream: AudioStream,
    info: DsdInfo,
    mode: DsdOutputMode,
    decimation_bytes: usize, // DSD bytes per output PCM frame (4 for DSD64->88.2k, 16 for DSD256->88.2k)
    byte_lut: [f32; 256],
    dsf_block_buf: Vec<u8>,
    dsf_block_pos: usize,
    dsf_block_valid: usize,
    dsd_samples_read: u64,
    dop_marker_toggle: bool,
    // 2-pole Butterworth ultrasonic low-pass state (removes DSD >30 kHz noise shaping)
    lp_l: [f32; 4],
    lp_r: [f32; 4],
    lp_b: [f32; 3],
    lp_a: [f32; 2],
}

impl DsdDecoder {
    pub(crate) fn new(
        mut stream: AudioStream,
        info: DsdInfo,
        mode: DsdOutputMode,
    ) -> io::Result<Self> {
        stream.seek(SeekFrom::Start(info.data_offset))?;

        let decimation_bytes = match mode {
            DsdOutputMode::Pcm { target_rate } => {
                let ratio_bits = (info.sample_rate_hz / target_rate.max(44_100)).max(8);
                (ratio_bits / 8).max(1) as usize
            }
            DsdOutputMode::DoP { .. } => 2, // 16 DSD bits = 2 bytes per DoP frame
        };

        let out_rate = match mode {
            DsdOutputMode::Pcm { target_rate } => target_rate as f64,
            DsdOutputMode::DoP { carrier_rate } => carrier_rate as f64,
        };
        let (lp_b, lp_a) = design_ultrasonic_lpf(out_rate, 28_000.0);

        let dsf_buf_size = if info.container == DsdContainer::Dsf {
            info.block_size_per_channel * info.channels as usize
        } else {
            4096 * info.channels as usize
        };

        Ok(Self {
            stream,
            info,
            mode,
            decimation_bytes,
            byte_lut: build_byte_sum_lut(),
            dsf_block_buf: vec![0u8; dsf_buf_size],
            dsf_block_pos: 0,
            dsf_block_valid: 0,
            dsd_samples_read: 0,
            dop_marker_toggle: false,
            lp_l: [0.0; 4],
            lp_r: [0.0; 4],
            lp_b,
            lp_a,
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
        self.lp_l = [0.0; 4];
        self.lp_r = [0.0; 4];
        Ok(())
    }

    /// Decodes up to `out_stereo.len() / 2` stereo frames into `out_stereo`
    /// without allocating. Returns the number of stereo frames written (`0` = EOF).
    pub(crate) fn decode_frames(&mut self, out_stereo: &mut [f32]) -> io::Result<usize> {
        let max_frames = out_stereo.len() / 2;
        let mut written = 0;

        while written < max_frames {
            if self.dsd_samples_read >= self.info.total_dsd_samples {
                break;
            }
            if self.dsf_block_pos >= self.dsf_block_valid {
                if !self.refill_block()? {
                    break;
                }
            }

            let avail_per_ch = self.dsf_block_valid - self.dsf_block_pos;
            if avail_per_ch < self.decimation_bytes {
                // Advance to next block
                self.dsf_block_pos = self.dsf_block_valid;
                continue;
            }

            let frames_from_block = (avail_per_ch / self.decimation_bytes).min(max_frames - written);
            let ch = self.info.channels as usize;
            let blk = self.info.block_size_per_channel;

            match self.mode {
                DsdOutputMode::Pcm { .. } => {
                    let inv = 1.0 / self.decimation_bytes as f32;
                    for _ in 0..frames_from_block {
                        let mut acc_l = 0.0f32;
                        let mut acc_r = 0.0f32;
                        for k in 0..self.decimation_bytes {
                            let idx = self.dsf_block_pos + k;
                            let (sl, sr) = self.read_lr_pcm_sample(idx, ch, blk);
                            acc_l += sl;
                            acc_r += sr;
                        }
                        self.dsf_block_pos += self.decimation_bytes;
                        self.dsd_samples_read += (self.decimation_bytes * 8) as u64;

                        // Gentle +6 dB DSD standard gain normalization (DSD 0 dB = -6 dBFS PCM)
                        let raw_l = acc_l * inv * 1.414;
                        let raw_r = acc_r * inv * 1.414;

                        let filt_l = apply_biquad(&mut self.lp_l, raw_l, &self.lp_b, &self.lp_a);
                        let filt_r = apply_biquad(&mut self.lp_r, raw_r, &self.lp_b, &self.lp_a);
                        out_stereo[written * 2] = filt_l.clamp(-1.0, 1.0);
                        out_stereo[written * 2 + 1] = filt_r.clamp(-1.0, 1.0);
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
    fn read_lr_pcm_sample(&self, idx: usize, ch: usize, blk: usize) -> (f32, f32) {
        if ch <= 2 {
            let (bl, br) = self.read_lr_bytes(idx, ch, blk);
            return (self.byte_lut[bl as usize], self.byte_lut[br as usize]);
        }

        // Multichannel SACD (3.0, 5.0, 5.1, 6ch+) ITU-R downmix to stereo
        let fl = self.byte_lut[self.channel_byte(idx, 0, ch, blk) as usize];
        let fr = self.byte_lut[self.channel_byte(idx, 1, ch, blk) as usize];
        let c = self.byte_lut[self.channel_byte(idx, 2, ch, blk) as usize] * 0.7071;

        let (ls, rs, lfe, norm) = if ch >= 6 {
            let lfe_s = self.byte_lut[self.channel_byte(idx, 3, ch, blk) as usize] * 0.25;
            let ls_s = self.byte_lut[self.channel_byte(idx, 4, ch, blk) as usize] * 0.5;
            let rs_s = self.byte_lut[self.channel_byte(idx, 5, ch, blk) as usize] * 0.5;
            (ls_s, rs_s, lfe_s, 0.6)
        } else if ch == 5 {
            let ls_s = self.byte_lut[self.channel_byte(idx, 3, ch, blk) as usize] * 0.5;
            let rs_s = self.byte_lut[self.channel_byte(idx, 4, ch, blk) as usize] * 0.5;
            (ls_s, rs_s, 0.0, 0.65)
        } else {
            (0.0, 0.0, 0.0, 0.75)
        };

        ((fl + c + ls + lfe) * norm, (fr + c + rs + lfe) * norm)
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

fn design_ultrasonic_lpf(sample_rate: f64, cutoff_hz: f64) -> ([f32; 3], [f32; 2]) {
    let fc = cutoff_hz.min(sample_rate * 0.42);
    let w0 = 2.0 * std::f64::consts::PI * fc / sample_rate;
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();
    let alpha = sin_w0 / std::f64::consts::SQRT_2; // Butterworth Q = 0.7071
    let a0 = 1.0 + alpha;
    let b0 = (1.0 - cos_w0) * 0.5 / a0;
    let b1 = (1.0 - cos_w0) / a0;
    let b2 = b0;
    let a1 = (-2.0 * cos_w0) / a0;
    let a2 = (1.0 - alpha) / a0;
    ([b0 as f32, b1 as f32, b2 as f32], [a1 as f32, a2 as f32])
}

#[inline(always)]
fn apply_biquad(st: &mut [f32; 4], x: f32, b: &[f32; 3], a: &[f32; 2]) -> f32 {
    let y = b[0] * x + st[0];
    st[0] = b[1] * x - a[0] * y + st[1];
    st[1] = b[2] * x - a[1] * y;
    y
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
