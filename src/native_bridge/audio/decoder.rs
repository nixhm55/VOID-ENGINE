use super::{
    dsd::{probe_dsd, DsdDecoder, DsdInfo, DsdOutputMode},
    sidecar::{AtmosMetadata, AtmosRenderMode, CavernSupervisor},
    stream::{
        normalize_local_source, AudioStream, BufferMetrics, StreamSpec, DEFAULT_STREAM_CACHE_BYTES,
        DSD_STREAM_CACHE_BYTES,
    },
};
use std::{
    io::{self, Seek, SeekFrom},
    sync::Arc,
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{
        CodecParameters, Decoder, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_ALAC,
        CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL, CODEC_TYPE_OPUS, CODEC_TYPE_VORBIS,
    },
    errors::Error as SymphoniaError,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
    units::{Time, TimeBase},
};

#[derive(Clone, Debug)]
pub(crate) struct DecodedTrackInfo {
    pub(crate) codec_badge: String,
    pub(crate) sample_rate: u32,
    pub(crate) output_sample_rate: u32,
    pub(crate) bit_depth: u16,
    pub(crate) channels: u16,
    pub(crate) duration_sec: Option<f64>,
    pub(crate) is_dop: bool,
    pub(crate) is_atmos: bool,
    pub(crate) atmos_object_count: u16,
    pub(crate) default_track_lufs: f32,
}

pub(crate) enum ActiveDecoder {
    Symphonia(SymphoniaDecoder),
    Dsd(DsdDecoder),
    Atmos(AtmosSidecarDecoder),
}

impl ActiveDecoder {
    /// Opens a local file or remote HTTP Range stream, auto-detecting:
    /// 1. Native DSD (`.dsf` / `.dff`) -> `DsdDecoder` (DoP or DSD-to-PCM)
    /// 2. Dolby Atmos / E-AC-3 JOC (`.ec3` or MP4 with `ec-3`/`dec3`) -> lazy `Cavern` sidecar
    /// 3. ALAC / FLAC / MP4 / WAV / MP3 / AAC -> `symphonia`
    pub(crate) fn open(
        spec: &StreamSpec,
        metrics: Option<Arc<BufferMetrics>>,
        bit_perfect: bool,
        supported_device_rates: &[u32],
        atmos_mode: AtmosRenderMode,
    ) -> io::Result<(Self, DecodedTrackInfo)> {
        let mut probe_spec = spec.clone();
        let lower = spec.source.to_ascii_lowercase();
        if lower.ends_with(".dsf") || lower.ends_with(".dff") {
            probe_spec.cache_limit_bytes = DSD_STREAM_CACHE_BYTES;
        } else if probe_spec.cache_limit_bytes == 0 {
            probe_spec.cache_limit_bytes = DEFAULT_STREAM_CACHE_BYTES;
        }

        let mut stream = AudioStream::open(&probe_spec, metrics)?;

        // 1. Check DSD (.dsf / .dff) by header magic (reads only 92 bytes)
        if let Some(dsd_info) = probe_dsd(&mut stream)? {
            // DoP (0x05/0xFA markers) must NEVER be sent over shared-mode OS mixers
            // (such as macOS built-in speakers) or when DSP/volume/EQ is active,
            // because non-DoP endpoints play raw DoP markers as loud static.
            // Default safely to clean 2-stage Kaiser-sinc PCM decimation.
            let _ = (bit_perfect, supported_device_rates);
            let use_dop = false;
            let mode = DsdOutputMode::Pcm {
                target_rate: dsd_info.default_pcm_rate(),
            };
            let out_sr = dsd_info.default_pcm_rate();
            let info = DecodedTrackInfo {
                codec_badge: dsd_info.format_badge().to_string(),
                sample_rate: dsd_info.sample_rate_hz,
                output_sample_rate: out_sr,
                bit_depth: 1,
                channels: dsd_info.channels,
                duration_sec: Some(dsd_info.duration_sec()),
                is_dop: use_dop,
                is_atmos: false,
                atmos_object_count: 0,
                default_track_lufs: -16.0,
            };
            let dec = DsdDecoder::new(stream, dsd_info, mode)?;
            return Ok((Self::Dsd(dec), info));
        }

        // 2. Check Dolby Atmos / E-AC-3 JOC (raw .ec3 syncword or MP4 ec-3/dec3 atom)
        if detect_eac3_atmos(&mut stream, &lower)? {
            let supervisor = CavernSupervisor::global();
            supervisor.set_mode(atmos_mode, 1.0, 1.0)?;
            let meta = if !spec.is_remote() {
                let normalized = normalize_local_source(&spec.source)?;
                let normalized_str = normalized.to_string_lossy();
                supervisor.open_path(&normalized_str)?
            } else {
                stream.seek(SeekFrom::Start(0))?;
                let expected = stream.len().unwrap_or(0) as i64;
                supervisor.open_stream_chunks(&mut stream, expected)?
            };
            let duration_sec = if meta.total_samples > 0 && meta.sample_rate > 0 {
                Some(meta.total_samples as f64 / meta.sample_rate as f64)
            } else {
                None
            };
            let info = DecodedTrackInfo {
                codec_badge: if meta.has_objects {
                    "DOLBY ATMOS".to_string()
                } else {
                    "E-AC-3".to_string()
                },
                sample_rate: meta.sample_rate,
                output_sample_rate: meta.sample_rate,
                bit_depth: 24,
                channels: meta.channels,
                duration_sec,
                is_dop: false,
                is_atmos: true,
                atmos_object_count: meta.object_count,
                // Atmos / E-AC-3 JOC mixes target ~-24/-25 LKFS dialnorm
                default_track_lufs: -24.0,
            };
            return Ok((
                Self::Atmos(AtmosSidecarDecoder {
                    meta,
                    samples_decoded: 0,
                    scratch: Vec::with_capacity(4096 * 2),
                }),
                info,
            ));
        }

        // 3. Standard lossless/lossy formats via Symphonia (ALAC, FLAC, MP4/AAC, WAV, MP3)
        stream.seek(SeekFrom::Start(0))?;
        let (sym_dec, info) = SymphoniaDecoder::open(stream, &spec.source)?;
        Ok((Self::Symphonia(sym_dec), info))
    }

    /// Decodes stereo interleaved `f32` PCM into `out_stereo`.
    /// Returns the number of stereo frames written (`0` = EOF).
    pub(crate) fn decode_frames(&mut self, out_stereo: &mut [f32]) -> io::Result<usize> {
        match self {
            Self::Symphonia(dec) => dec.decode_frames(out_stereo),
            Self::Dsd(dec) => dec.decode_frames(out_stereo),
            Self::Atmos(dec) => dec.decode_frames(out_stereo),
        }
    }

    pub(crate) fn seek_sec(&mut self, sec: f64) -> io::Result<()> {
        match self {
            Self::Symphonia(dec) => dec.seek_sec(sec),
            Self::Dsd(dec) => dec.seek_sec(sec),
            Self::Atmos(dec) => dec.seek_sec(sec),
        }
    }

    pub(crate) fn position_sec(&self) -> f64 {
        match self {
            Self::Symphonia(dec) => dec.position_sec(),
            Self::Dsd(dec) => dec.position_sec(),
            Self::Atmos(dec) => dec.position_sec(),
        }
    }

    pub(crate) fn stop_if_atmos(&self) {
        if matches!(self, Self::Atmos(_)) {
            CavernSupervisor::global().stop_stream();
        }
    }
}

/// Checks if a stream is raw E-AC-3 (`0x0B 0x77` syncword) or an MP4/M4A
/// container declaring an `ec-3` / `dec3` / `dac3` audio sample entry.
pub(crate) fn detect_eac3_atmos(stream: &mut AudioStream, lower_source: &str) -> io::Result<bool> {
    if lower_source.ends_with(".ec3") || lower_source.ends_with(".eac3") || lower_source.ends_with(".ac3") {
        return Ok(true);
    }

    let mut head = [0u8; 64 * 1024];
    let n = stream.read_range_at(0, &mut head)?;
    if n < 12 {
        return Ok(false);
    }

    // Raw AC-3 / E-AC-3 syncword: 0x0B 0x77
    if head[0] == 0x0B && head[1] == 0x77 {
        return Ok(true);
    }

    // ISO-BMFF MP4/M4A: check if 'ftyp' box is present and scan initial moov/stsd
    // for 'ec-3' or 'dec3' sample entries (never touches mdat).
    if &head[4..8] == b"ftyp" {
        let slice = &head[..n];
        if contains_fourcc(slice, b"ec-3") || contains_fourcc(slice, b"dec3") {
            return Ok(true);
        }
        // If moov is at the tail of the file (non-faststart MP4), probe last 64 KiB.
        if let Some(total) = stream.len() {
            if total > 64 * 1024 {
                let tail_start = total - 64 * 1024;
                let tn = stream.read_range_at(tail_start, &mut head)?;
                let tail = &head[..tn];
                if contains_fourcc(tail, b"ec-3") || contains_fourcc(tail, b"dec3") {
                    return Ok(true);
                }
            }
        }
    }

    Ok(false)
}

fn contains_fourcc(haystack: &[u8], needle: &[u8; 4]) -> bool {
    haystack.windows(4).any(|w| w == needle)
}

pub(crate) struct AtmosSidecarDecoder {
    meta: AtmosMetadata,
    samples_decoded: i64,
    scratch: Vec<f32>,
}

impl AtmosSidecarDecoder {
    fn decode_frames(&mut self, out_stereo: &mut [f32]) -> io::Result<usize> {
        let max_frames = (out_stereo.len() / 2) as u32;
        if max_frames == 0 {
            return Ok(0);
        }
        let has_more = CavernSupervisor::global().read_pcm_frames(max_frames, &mut self.scratch)?;
        if !has_more || self.scratch.is_empty() {
            return Ok(0);
        }
        let floats = self.scratch.len().min(out_stereo.len() & !1);
        out_stereo[..floats].copy_from_slice(&self.scratch[..floats]);
        let frames = floats / 2;
        self.samples_decoded += frames as i64;
        Ok(frames)
    }

    fn seek_sec(&mut self, sec: f64) -> io::Result<()> {
        let sr = self.meta.sample_rate.max(48_000) as f64;
        let sample = (sec.max(0.0) * sr) as i64;
        CavernSupervisor::global().seek(sample)?;
        self.samples_decoded = sample;
        Ok(())
    }

    fn position_sec(&self) -> f64 {
        let sr = self.meta.sample_rate.max(48_000) as f64;
        self.samples_decoded as f64 / sr
    }
}

pub(crate) struct SymphoniaDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    container_time_base: Option<TimeBase>,
    sample_rate: u32,
    channels: usize,
    decoded_frames: u64,
    leftover: Vec<f32>,
    leftover_pos: usize,
    sample_buf: Option<SampleBuffer<f32>>,
}

impl SymphoniaDecoder {
    fn open(stream: AudioStream, source_hint: &str) -> io::Result<(Self, DecodedTrackInfo)> {
        let mss = MediaSourceStream::new(Box::new(stream), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = extension_from_source(source_hint) {
            hint.with_extension(ext);
        }

        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("Probe failed: {e}")))?;

        let mut format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "No supported audio track"))?;

        let track_id = track.id;
        let container_time_base = track.codec_params.time_base;
        let mut params = track.codec_params.clone();
        let alac_cfg = fixup_codec_params(&mut params);

        let mut sample_rate = params.sample_rate.unwrap_or(0);
        let mut channels = alac_cfg
            .map(|c| c.channels as usize)
            .or_else(|| params.channels.map(|c| c.count()))
            .unwrap_or(2);
        let bit_depth = params.bits_per_sample.unwrap_or(16) as u16;

        let ext_lower = extension_from_source(source_hint)
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let codec_badge = match params.codec {
            CODEC_TYPE_ALAC => "ALAC",
            CODEC_TYPE_FLAC => "FLAC",
            CODEC_TYPE_AAC => "AAC",
            CODEC_TYPE_MP3 => "MP3",
            CODEC_TYPE_VORBIS => "VORBIS",
            CODEC_TYPE_OPUS => "OPUS",
            _ if ext_lower == "aiff" || ext_lower == "aif" => "AIFF",
            _ if ext_lower == "wav" => "WAV",
            _ => "PCM",
        }
        .to_string();

        let mut decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| io::Error::other(format!("Codec init failed: {e}")))?;

        let mut leftover = Vec::with_capacity(8192);
        let mut sample_buf: Option<SampleBuffer<f32>> = None;

        // Guard against invalid container sample rates (< 8000 Hz, e.g., MP4 stsd overflow)
        // by probing the first decoded packet spec before initializing AudioOutput/Resampler.
        if sample_rate < 8_000 {
            for _ in 0..8 {
                let Ok(packet) = format.next_packet() else {
                    break;
                };
                if packet.track_id() != track_id {
                    continue;
                }
                if let Ok(decoded) = decoder.decode(&packet) {
                    let spec = *decoded.spec();
                    if spec.rate >= 8_000 {
                        sample_rate = spec.rate;
                    }
                    let ch = spec.channels.count().max(1);
                    channels = ch;
                    let frames = decoded.frames();
                    let sbuf = sample_buf.get_or_insert_with(|| {
                        SampleBuffer::<f32>::new(decoded.capacity() as u64, spec)
                    });
                    sbuf.copy_interleaved_ref(decoded);
                    push_interleaved_to_stereo(sbuf.samples(), ch, frames, &mut leftover);
                    break;
                }
            }
            if sample_rate < 8_000 {
                sample_rate = 44_100;
            }
        }

        // Guard against corrupted/absurd fragmented HLS MP4 header durations (> 24h).
        let duration_sec = params.n_frames.and_then(|frames| {
            if sample_rate < 8_000 || frames == 0 {
                return None;
            }
            let secs = frames as f64 / sample_rate as f64;
            if secs.is_finite() && secs > 0.0 && secs < 86_400.0 {
                Some(secs)
            } else {
                None
            }
        });

        let info = DecodedTrackInfo {
            codec_badge,
            sample_rate,
            output_sample_rate: sample_rate,
            bit_depth,
            channels: channels as u16,
            duration_sec,
            is_dop: false,
            is_atmos: false,
            atmos_object_count: 0,
            default_track_lufs: -14.0,
        };

        Ok((
            Self {
                format,
                decoder,
                track_id,
                container_time_base,
                sample_rate,
                channels,
                decoded_frames: 0,
                leftover,
                leftover_pos: 0,
                sample_buf,
            },
            info,
        ))
    }

    fn decode_frames(&mut self, out_stereo: &mut [f32]) -> io::Result<usize> {
        let max_floats = out_stereo.len() & !1;
        let mut written_floats = 0;

        while written_floats < max_floats {
            if self.leftover_pos < self.leftover.len() {
                let avail = self.leftover.len() - self.leftover_pos;
                let to_copy = avail.min(max_floats - written_floats);
                out_stereo[written_floats..written_floats + to_copy]
                    .copy_from_slice(&self.leftover[self.leftover_pos..self.leftover_pos + to_copy]);
                self.leftover_pos += to_copy;
                written_floats += to_copy;
                continue;
            }

            self.leftover.clear();
            self.leftover_pos = 0;

            let packet = match self.format.next_packet() {
                Ok(pkt) => pkt,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => {
                    return Err(io::Error::other(format!("Demux error: {err}")));
                }
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(err) => return Err(io::Error::other(format!("Decode error: {err}"))),
            };

            let spec = *decoded.spec();
            let frames = decoded.frames();
            let ch = spec.channels.count().max(1);
            self.channels = ch;

            let sbuf = self
                .sample_buf
                .get_or_insert_with(|| SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
            if sbuf.capacity() < frames * ch {
                *sbuf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
            }
            sbuf.copy_interleaved_ref(decoded);
            push_interleaved_to_stereo(sbuf.samples(), ch, frames, &mut self.leftover);
        }

        let frames = written_floats / 2;
        self.decoded_frames += frames as u64;
        Ok(frames)
    }

    fn seek_sec(&mut self, sec: f64) -> io::Result<()> {
        let clamped = sec.max(0.0);
        let secs = clamped.trunc() as u64;
        let frac = clamped.fract();
        let valid_tb = self.container_time_base.filter(|tb| tb.denom >= 1_000);
        let seek_to = if valid_tb.is_some() {
            SeekTo::Time {
                time: Time::new(secs, frac),
                track_id: Some(self.track_id),
            }
        } else {
            SeekTo::TimeStamp {
                ts: (clamped * self.sample_rate as f64).round() as u64,
                track_id: self.track_id,
            }
        };
        let seeked = self
            .format
            .seek(SeekMode::Coarse, seek_to)
            .map_err(|e| io::Error::other(format!("Seek failed: {e}")))?;
        self.decoder.reset();
        self.leftover.clear();
        self.leftover_pos = 0;
        self.decoded_frames = if let Some(tb) = valid_tb {
            let actual_time = tb.calc_time(seeked.actual_ts);
            let actual_sec = actual_time.seconds as f64 + actual_time.frac;
            (actual_sec * self.sample_rate as f64).round() as u64
        } else {
            seeked.actual_ts
        };
        Ok(())
    }

    fn position_sec(&self) -> f64 {
        if self.sample_rate < 8_000 {
            return 0.0;
        }
        self.decoded_frames as f64 / self.sample_rate as f64
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AlacSpecificConfig {
    pub(crate) bit_depth: u8,
    pub(crate) channels: u8,
    pub(crate) sample_rate: u32,
}

/// Parses Apple Lossless (`ALACSpecificConfig`) from `codec_params.extra_data`.
/// Supports raw 24-byte `ALACSpecificConfig`, 28-byte version/flags + config, and
/// 36-byte MP4 `alac` atom wrapper (`size(4) + "alac"(4) + ver/flags(4) + cfg(24)`).
pub(crate) fn parse_alac_specific_config(extra_data: &[u8]) -> Option<AlacSpecificConfig> {
    let cfg = if extra_data.len() >= 36 && &extra_data[4..8] == b"alac" {
        &extra_data[12..36]
    } else if extra_data.len() == 28 && extra_data[0..4] == [0, 0, 0, 0] {
        &extra_data[4..28]
    } else if extra_data.len() >= 24 {
        &extra_data[0..24]
    } else {
        return None;
    };

    let bit_depth = cfg[5];
    let channels = cfg[9];
    let sample_rate = u32::from_be_bytes([cfg[20], cfg[21], cfg[22], cfg[23]]);
    if !(8..=32).contains(&bit_depth)
        || !(1..=8).contains(&channels)
        || !(8_000..=768_000).contains(&sample_rate)
    {
        return None;
    }
    Some(AlacSpecificConfig {
        bit_depth,
        channels,
        sample_rate,
    })
}

/// Fixes Hi-Res Apple Music ALAC MP4 `CodecParameters` where the 16-bit `stsd`
/// sample rate field overflows (>65,535 Hz) and reports `1 Hz` / `16-bit` instead
/// of the true `ALACSpecificConfig` values (e.g., 192 kHz / 24-bit).
pub(crate) fn fixup_codec_params(params: &mut CodecParameters) -> Option<AlacSpecificConfig> {
    if params.codec != CODEC_TYPE_ALAC {
        return None;
    }
    let alac = params
        .extra_data
        .as_deref()
        .and_then(parse_alac_specific_config)?;
    let existing_sr = params.sample_rate.unwrap_or(0);
    if existing_sr < 8_000 || existing_sr != alac.sample_rate {
        params.sample_rate = Some(alac.sample_rate);
        params.bits_per_sample = Some(alac.bit_depth as u32);
        params.time_base = Some(TimeBase::new(1, alac.sample_rate));
    } else if params.bits_per_sample.unwrap_or(0) != alac.bit_depth as u32 {
        params.bits_per_sample = Some(alac.bit_depth as u32);
    }
    Some(alac)
}

fn push_interleaved_to_stereo(samples: &[f32], ch: usize, frames: usize, out: &mut Vec<f32>) {
    if ch == 2 {
        out.extend_from_slice(samples);
    } else if ch == 1 {
        out.reserve(frames * 2);
        for &s in samples {
            out.push(s);
            out.push(s);
        }
    } else {
        out.reserve(frames * 2);
        for frame in samples.chunks_exact(ch) {
            let c = if ch >= 3 { frame[2] * 0.7071 } else { 0.0 };
            out.push((frame[0] + c).clamp(-1.0, 1.0));
            out.push((frame[1] + c).clamp(-1.0, 1.0));
        }
    }
}

fn extension_from_source(source: &str) -> Option<&str> {
    let trimmed = source.split(['?', '#']).next().unwrap_or(source);
    let (_, ext) = trimmed.rsplit_once('.')?;
    if ext.len() <= 5 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

#[allow(dead_code)]
pub(crate) fn dsd_info_summary(info: &DsdInfo) -> String {
    format!("{} ({} Hz)", info.format_badge(), info.sample_rate_hz)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_bridge::audio::output::select_optimal_sample_rate;

    #[test]
    fn parses_hires_alac_specific_config_24byte_and_36byte_atoms() {
        // Synthetic 24-byte ALACSpecificConfig: frameLength=4096, bitDepth=24, channels=2, sampleRate=192000
        let mut raw_cfg = [0u8; 24];
        raw_cfg[0..4].copy_from_slice(&4096u32.to_be_bytes());
        raw_cfg[5] = 24;
        raw_cfg[9] = 2;
        raw_cfg[20..24].copy_from_slice(&192_000u32.to_be_bytes());

        let parsed_raw = parse_alac_specific_config(&raw_cfg).expect("24-byte ALAC config");
        assert_eq!(parsed_raw.sample_rate, 192_000);
        assert_eq!(parsed_raw.bit_depth, 24);
        assert_eq!(parsed_raw.channels, 2);

        // Synthetic 36-byte MP4 'alac' atom wrapper
        let mut atom = Vec::with_capacity(36);
        atom.extend_from_slice(&36u32.to_be_bytes());
        atom.extend_from_slice(b"alac");
        atom.extend_from_slice(&0u32.to_be_bytes());
        atom.extend_from_slice(&raw_cfg);

        let parsed_atom = parse_alac_specific_config(&atom).expect("36-byte MP4 alac atom");
        assert_eq!(parsed_atom, parsed_raw);

        // Verify fixup_codec_params overrides bogus MP4 stsd 1 Hz / 16-bit values
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_ALAC)
            .with_sample_rate(1)
            .with_bits_per_sample(16)
            .with_time_base(TimeBase::new(1, 1))
            .with_extra_data(atom.into_boxed_slice());

        let fixed = fixup_codec_params(&mut params).expect("ALAC fixup");
        assert_eq!(fixed.sample_rate, 192_000);
        assert_eq!(params.sample_rate, Some(192_000));
        assert_eq!(params.bits_per_sample, Some(24));
        assert_eq!(params.time_base, Some(TimeBase::new(1, 192_000)));

        // Verify 192 kHz ALAC picks 96 kHz on a 96 kHz MacBook
        assert_eq!(
            select_optimal_sample_rate(fixed.sample_rate, &[44_100, 48_000, 88_200, 96_000]),
            96_000
        );
    }
}
