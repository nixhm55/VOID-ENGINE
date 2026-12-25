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
        Decoder, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3,
        CODEC_TYPE_NULL, CODEC_TYPE_OPUS, CODEC_TYPE_VORBIS,
    },
    errors::Error as SymphoniaError,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
    units::Time,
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
            let dop_rate = dsd_info.dop_carrier_rate();
            let use_dop = bit_perfect && supported_device_rates.contains(&dop_rate);
            let mode = if use_dop {
                DsdOutputMode::DoP {
                    carrier_rate: dop_rate,
                }
            } else {
                DsdOutputMode::Pcm {
                    target_rate: dsd_info.default_pcm_rate(),
                }
            };
            let out_sr = match mode {
                DsdOutputMode::DoP { carrier_rate } => carrier_rate,
                DsdOutputMode::Pcm { target_rate } => target_rate,
            };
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

        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "No supported audio track"))?;

        let track_id = track.id;
        let params = track.codec_params.clone();
        let sample_rate = params.sample_rate.unwrap_or(44_100);
        let channels = params.channels.map(|c| c.count()).unwrap_or(2);
        let bit_depth = params.bits_per_sample.unwrap_or(16) as u16;

        // Guard against corrupted/absurd fragmented HLS MP4 header durations (> 24h).
        let duration_sec = params.n_frames.and_then(|frames| {
            if sample_rate == 0 || frames == 0 {
                return None;
            }
            let secs = frames as f64 / sample_rate as f64;
            if secs.is_finite() && secs > 0.0 && secs < 86_400.0 {
                Some(secs)
            } else {
                None
            }
        });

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

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| io::Error::other(format!("Codec init failed: {e}")))?;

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
                sample_rate,
                channels,
                decoded_frames: 0,
                leftover: Vec::with_capacity(8192),
                leftover_pos: 0,
                sample_buf: None,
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
            let samples = sbuf.samples();

            if ch == 2 {
                self.leftover.extend_from_slice(samples);
            } else if ch == 1 {
                self.leftover.reserve(frames * 2);
                for &s in samples {
                    self.leftover.push(s);
                    self.leftover.push(s);
                }
            } else {
                // Multi-channel fallback folddown to stereo
                self.leftover.reserve(frames * 2);
                for frame in samples.chunks_exact(ch) {
                    let c = if ch >= 3 { frame[2] * 0.7071 } else { 0.0 };
                    self.leftover.push((frame[0] + c).clamp(-1.0, 1.0));
                    self.leftover.push((frame[1] + c).clamp(-1.0, 1.0));
                }
            }
        }

        let frames = written_floats / 2;
        self.decoded_frames += frames as u64;
        Ok(frames)
    }

    fn seek_sec(&mut self, sec: f64) -> io::Result<()> {
        let clamped = sec.max(0.0);
        let secs = clamped.trunc() as u64;
        let frac = clamped.fract();
        let seeked = self
            .format
            .seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time: Time::new(secs, frac),
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| io::Error::other(format!("Seek failed: {e}")))?;
        self.decoder.reset();
        self.leftover.clear();
        self.leftover_pos = 0;
        self.decoded_frames = seeked.actual_ts;
        Ok(())
    }

    fn position_sec(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.decoded_frames as f64 / self.sample_rate as f64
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
