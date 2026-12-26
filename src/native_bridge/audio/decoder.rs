use super::{
    dsd::{probe_dsd, DsdDecoder, DsdInfo, DsdOutputMode},
    sidecar::{AtmosMetadata, AtmosRenderMode, CavernSupervisor},
    spatial_brir::{AtmosSpatialProfile, SpatialBrirRenderer},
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
        CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL, CODEC_TYPE_OPUS,
        CODEC_TYPE_PCM_F32BE, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64LE,
        CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE, CODEC_TYPE_PCM_S32LE,
        CODEC_TYPE_PCM_U24BE, CODEC_TYPE_PCM_U24LE, CODEC_TYPE_PCM_U32BE, CODEC_TYPE_PCM_U32LE,
        CODEC_TYPE_VORBIS,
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
        atmos_profile: AtmosSpatialProfile,
        prefer_714: bool,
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

        // 2. Check Dolby Atmos (E-AC-3 JOC or Lossless TrueHD/MLP in raw, MP4, or Matroska)
        if let Some(atmos_kind) = detect_atmos(&mut stream, &lower)? {
            let supervisor = CavernSupervisor::global();
            // Use discrete 12-channel 7.1.4 output from Cavern for Binaural (VANTA Studio BRIR)
            // and for Native 7.1.4 OS Spatial Audio, preserving full 16+ object trajectories.
            let requested_sidecar_mode = if prefer_714
                || matches!(atmos_mode, AtmosRenderMode::Binaural | AtmosRenderMode::Layout714)
            {
                AtmosRenderMode::Layout714
            } else {
                atmos_mode
            };
            let meta = if !spec.is_remote() {
                let normalized = normalize_local_source(&spec.source)?;
                let normalized_str = normalized.to_string_lossy();
                supervisor.open_path_with_mode(&normalized_str, requested_sidecar_mode, 1.0, 1.0)?
            } else {
                stream.seek(SeekFrom::Start(0))?;
                let expected = stream.len().unwrap_or(0) as i64;
                supervisor.open_stream_chunks_with_mode(
                    &mut stream,
                    expected,
                    requested_sidecar_mode,
                    1.0,
                    1.0,
                )?
            };
            let duration_sec = if meta.total_samples > 0 && meta.sample_rate > 0 {
                Some(meta.total_samples as f64 / meta.sample_rate as f64)
            } else {
                None
            };
            let is_714 = meta.channels == 12;
            let brir = if is_714 {
                eprintln!(
                    "[void-audio] Atmos 12ch 7.1.4 active (profile={}, preferNative714={}, sr={}Hz, objects={})",
                    atmos_profile.as_str(),
                    prefer_714,
                    meta.sample_rate,
                    meta.object_count
                );
                Some(SpatialBrirRenderer::new(meta.sample_rate, atmos_profile))
            } else {
                eprintln!(
                    "[void-audio] Atmos 2ch fallback active (requested={:?}, channels={}, sr={}Hz)",
                    requested_sidecar_mode,
                    meta.channels,
                    meta.sample_rate
                );
                None
            };
            let codec_badge =
                atmos_codec_badge(atmos_kind, meta.sample_rate, meta.has_objects).to_string();
            let info = DecodedTrackInfo {
                codec_badge,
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
                    is_714,
                    brir,
                    scratch: Vec::with_capacity(if is_714 { 4096 * 12 } else { 4096 * 2 }),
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

    pub(crate) fn decode_frames_714(&mut self, out_12ch: &mut [f32]) -> io::Result<usize> {
        match self {
            Self::Atmos(dec) => dec.decode_frames_714(out_12ch),
            _ => Ok(0),
        }
    }

    pub(crate) fn is_atmos_714(&self) -> bool {
        matches!(self, Self::Atmos(dec) if dec.is_714)
    }

    pub(crate) fn set_atmos_profile(&mut self, profile: AtmosSpatialProfile) {
        if let Self::Atmos(dec) = self {
            dec.set_spatial_profile(profile);
        }
    }

    pub(crate) fn stop_if_atmos(&self) {
        if matches!(self, Self::Atmos(_)) {
            CavernSupervisor::global().stop_stream();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AtmosContainerKind {
    /// Streaming Dolby Atmos / E-AC-3 JOC (.ec3, .eac3, .ac3, MP4 ec-3/dec3, Matroska A_EAC3)
    Eac3,
    /// Lossless Dolby Atmos / TrueHD / MLP (.thd, .mlp, Matroska A_TRUEHD, MP4 mlpa)
    TrueHd,
}

/// Classifies Dolby Atmos badge matching VANTA's UI tiers:
/// - TrueHD Atmos > 48 kHz (e.g., 96/192 kHz) -> `"DOLBY ATMOS HI-RES"`
/// - TrueHD Atmos <= 48 kHz (e.g., 48 kHz) -> `"DOLBY ATMOS LOSSLESS"`
/// - Streaming E-AC-3 JOC Atmos -> `"DOLBY ATMOS"`
pub(crate) fn atmos_codec_badge(
    kind: AtmosContainerKind,
    sample_rate: u32,
    has_objects: bool,
) -> &'static str {
    match (kind, has_objects) {
        (AtmosContainerKind::TrueHd, true) if sample_rate > 48_000 => "DOLBY ATMOS HI-RES",
        (AtmosContainerKind::TrueHd, true) => "DOLBY ATMOS LOSSLESS",
        (AtmosContainerKind::TrueHd, false) => "DOLBY TRUEHD",
        (AtmosContainerKind::Eac3, true) => "DOLBY ATMOS",
        (AtmosContainerKind::Eac3, false) => "E-AC-3",
    }
}

/// Detects Dolby Atmos / E-AC-3 JOC / Lossless TrueHD streams without false-positiving
/// on plain FLAC/Opus/PCM Matroska (`.mka`/`.mkv`) or plain ALAC/AAC MP4 containers.
pub(crate) fn detect_atmos(
    stream: &mut AudioStream,
    lower_source: &str,
) -> io::Result<Option<AtmosContainerKind>> {
    if lower_source.ends_with(".thd") || lower_source.ends_with(".mlp") {
        return Ok(Some(AtmosContainerKind::TrueHd));
    }
    if lower_source.ends_with(".ec3")
        || lower_source.ends_with(".eac3")
        || lower_source.ends_with(".ac3")
    {
        return Ok(Some(AtmosContainerKind::Eac3));
    }

    let mut head = [0u8; 64 * 1024];
    let n = stream.read_range_at(0, &mut head)?;
    if n < 12 {
        return Ok(None);
    }

    if let Some(kind) = detect_atmos_in_bytes(&head[..n], None, lower_source) {
        return Ok(Some(kind));
    }

    // For non-faststart MP4 or Matroska with trailing track headers, probe the last 64 KiB.
    let is_mp4 = &head[4..8] == b"ftyp";
    let is_ebml = head[0..4] == [0x1A, 0x45, 0xDF, 0xA3];
    if is_mp4 || is_ebml {
        if let Some(total) = stream.len() {
            if total > 64 * 1024 {
                let mut tail = [0u8; 64 * 1024];
                let tail_start = total - 64 * 1024;
                let tn = stream.read_range_at(tail_start, &mut tail)?;
                return Ok(detect_atmos_in_bytes(&head[..n], Some(&tail[..tn]), lower_source));
            }
        }
    }

    Ok(None)
}

/// Pure header/tail byte classifier for Atmos containers (used by both live probing and unit tests).
pub(crate) fn detect_atmos_in_bytes(
    head: &[u8],
    tail: Option<&[u8]>,
    lower_source: &str,
) -> Option<AtmosContainerKind> {
    if lower_source.ends_with(".thd") || lower_source.ends_with(".mlp") {
        return Some(AtmosContainerKind::TrueHd);
    }
    if lower_source.ends_with(".ec3")
        || lower_source.ends_with(".eac3")
        || lower_source.ends_with(".ac3")
    {
        return Some(AtmosContainerKind::Eac3);
    }
    if head.len() < 8 {
        return None;
    }

    // Raw TrueHD (0xF8 0x72 0x6F 0xBA) or MLP (0xF8 0x72 0x6F 0xBB) major syncword at offset 4
    if is_truehd_or_mlp_sync(head) {
        return Some(AtmosContainerKind::TrueHd);
    }

    // Raw AC-3 / E-AC-3 syncword: 0x0B 0x77
    if head[0] == 0x0B && head[1] == 0x77 {
        return Some(AtmosContainerKind::Eac3);
    }

    // Matroska / WebM EBML header (0x1A 0x45 0xDF 0xA3): ONLY route to Cavern when
    // CodecID explicitly declares A_TRUEHD or A_EAC3 (never plain A_FLAC / A_OPUS / A_PCM).
    if head[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        if contains_subslice(head, b"A_TRUEHD")
            || tail.is_some_and(|t| contains_subslice(t, b"A_TRUEHD"))
        {
            return Some(AtmosContainerKind::TrueHd);
        }
        if contains_subslice(head, b"A_EAC3")
            || tail.is_some_and(|t| contains_subslice(t, b"A_EAC3"))
        {
            return Some(AtmosContainerKind::Eac3);
        }
        return None;
    }

    // ISO-BMFF MP4/M4A: check 'ftyp' box and scan moov/stsd for 'mlpa', 'ec-3', or 'dec3'.
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        if contains_subslice(head, b"mlpa")
            || tail.is_some_and(|t| contains_subslice(t, b"mlpa"))
        {
            return Some(AtmosContainerKind::TrueHd);
        }
        if contains_subslice(head, b"ec-3")
            || contains_subslice(head, b"dec3")
            || tail.is_some_and(|t| contains_subslice(t, b"ec-3") || contains_subslice(t, b"dec3"))
        {
            return Some(AtmosContainerKind::Eac3);
        }
    }

    None
}

/// Extracts the native TrueHD/MLP sample rate (48/96/192 kHz or 44.1/88.2/176.4 kHz)
/// from a raw major syncframe header (`0xF8 0x72 0x6F 0xBA/BB` at offset 4).
pub(crate) fn parse_truehd_sample_rate(head: &[u8]) -> Option<u32> {
    if head.len() < 10 || !is_truehd_or_mlp_sync(head) {
        return None;
    }
    let rate_bits = (head[8] >> 4) & 0x0F;
    match rate_bits {
        0 => Some(48_000),
        1 => Some(96_000),
        2 => Some(192_000),
        8 => Some(44_100),
        9 => Some(88_200),
        10 => Some(176_400),
        _ => None,
    }
}

fn is_truehd_or_mlp_sync(data: &[u8]) -> bool {
    data.len() >= 8
        && data[4] == 0xF8
        && data[5] == 0x72
        && data[6] == 0x6F
        && (data[7] == 0xBA || data[7] == 0xBB)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub(crate) struct AtmosSidecarDecoder {
    meta: AtmosMetadata,
    samples_decoded: i64,
    is_714: bool,
    brir: Option<SpatialBrirRenderer>,
    scratch: Vec<f32>,
}

impl AtmosSidecarDecoder {
    fn decode_frames(&mut self, out_stereo: &mut [f32]) -> io::Result<usize> {
        let max_frames = (out_stereo.len() / 2) as u32;
        if max_frames == 0 {
            return Ok(0);
        }
        if self.is_714 {
            loop {
                let has_more = CavernSupervisor::global().read_pcm_frames_channels(
                    max_frames,
                    12,
                    false,
                    &mut self.scratch,
                )?;
                if !has_more || self.scratch.is_empty() {
                    return Ok(0);
                }
                let frames = (self.scratch.len() / 12).min(out_stereo.len() / 2);
                if frames == 0 {
                    return Ok(0);
                }
                let written_frames = if let Some(brir) = self.brir.as_mut() {
                    brir.render_714_to_stereo(
                        &self.scratch[..frames * 12],
                        &mut out_stereo[..frames * 2],
                    )
                } else {
                    out_stereo[..frames * 2].fill(0.0);
                    frames
                };
                if written_frames > 0 {
                    self.samples_decoded += written_frames as i64;
                    return Ok(written_frames);
                }
            }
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

    fn decode_frames_714(&mut self, out_12ch: &mut [f32]) -> io::Result<usize> {
        if !self.is_714 {
            return Ok(0);
        }
        let max_frames = (out_12ch.len() / 12) as u32;
        if max_frames == 0 {
            return Ok(0);
        }
        let has_more = CavernSupervisor::global().read_pcm_frames_channels(
            max_frames,
            12,
            false,
            &mut self.scratch,
        )?;
        if !has_more || self.scratch.is_empty() {
            return Ok(0);
        }
        let frames = (self.scratch.len() / 12).min(out_12ch.len() / 12);
        let floats = frames * 12;
        out_12ch[..floats].copy_from_slice(&self.scratch[..floats]);
        self.samples_decoded += frames as i64;
        Ok(frames)
    }

    fn set_spatial_profile(&mut self, profile: AtmosSpatialProfile) {
        if let Some(brir) = self.brir.as_mut() {
            brir.set_profile(profile);
        }
    }

    fn seek_sec(&mut self, sec: f64) -> io::Result<()> {
        let sr = self.meta.sample_rate.max(48_000) as f64;
        let sample = (sec.max(0.0) * sr) as i64;
        CavernSupervisor::global().seek(sample)?;
        if let Some(brir) = self.brir.as_mut() {
            brir.reset();
        }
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
        let bit_depth = resolved_bit_depth(&params);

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
        let make_seek_to = || {
            if valid_tb.is_some() {
                SeekTo::Time {
                    time: Time::new(secs, frac),
                    track_id: Some(self.track_id),
                }
            } else {
                SeekTo::TimeStamp {
                    ts: (clamped * self.sample_rate as f64).round() as u64,
                    track_id: self.track_id,
                }
            }
        };
        let seeked = self
            .format
            .seek(SeekMode::Accurate, make_seek_to())
            .or_else(|_| self.format.seek(SeekMode::Coarse, make_seek_to()))
            .map_err(|e| io::Error::other(format!("Seek failed: {e}")))?;
        self.decoder.reset();
        self.leftover.clear();
        self.leftover_pos = 0;
        self.decoded_frames = if clamped <= 0.001 && seeked.actual_ts == 0 {
            0
        } else if let Some(tb) = valid_tb {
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

/// Resolves true PCM bit depth across 20-bit, 24-bit, 32-bit integer, and 32-bit/64-bit IEEE float
/// WAV, AIFF, FLAC, and ALAC streams (Symphonia may populate `bits_per_coded_sample` instead of
/// `bits_per_sample` for IEEE float and some uncompressed PCM containers).
pub(crate) fn resolved_bit_depth(params: &CodecParameters) -> u16 {
    if let Some(bits) = params.bits_per_sample.filter(|&b| b > 0) {
        return bits as u16;
    }
    if let Some(bits) = params.bits_per_coded_sample.filter(|&b| b > 0) {
        return bits as u16;
    }
    match params.codec {
        CODEC_TYPE_PCM_F64LE | CODEC_TYPE_PCM_F64BE => 64,
        CODEC_TYPE_PCM_F32LE
        | CODEC_TYPE_PCM_F32BE
        | CODEC_TYPE_PCM_S32LE
        | CODEC_TYPE_PCM_S32BE
        | CODEC_TYPE_PCM_U32LE
        | CODEC_TYPE_PCM_U32BE => 32,
        CODEC_TYPE_PCM_S24LE
        | CODEC_TYPE_PCM_S24BE
        | CODEC_TYPE_PCM_U24LE
        | CODEC_TYPE_PCM_U24BE => 24,
        _ => 16,
    }
}

#[inline(always)]
fn sanitize_finite(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

#[inline(always)]
fn sanitize_pcm_sample(s: f32) -> f32 {
    sanitize_finite(s).clamp(-1.0, 1.0)
}

/// Converts Mono (1ch), Stereo (2ch), or Multichannel (3ch, 4ch, 5.1, 7.1) interleaved PCM
/// into sanitized stereo `[L, R, ...]` using standard ITU-R BS.775 downmix coefficients with
/// safe normalization scaling so Center vocals are preserved and loud mixes never clip.
pub(crate) fn push_interleaved_to_stereo(
    samples: &[f32],
    ch: usize,
    frames: usize,
    out: &mut Vec<f32>,
) {
    const INV_SQRT_2: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match ch {
        0 => {}
        1 => {
            out.reserve(frames * 2);
            for &s in samples.iter().take(frames) {
                let v = sanitize_pcm_sample(s);
                out.push(v);
                out.push(v);
            }
        }
        2 => {
            out.reserve(frames * 2);
            for &s in samples.iter().take(frames * 2) {
                out.push(sanitize_pcm_sample(s));
            }
        }
        3 => {
            // 3.0: FL, FR, FC
            let norm = 1.0 / (1.0 + INV_SQRT_2);
            out.reserve(frames * 2);
            for frame in samples.chunks_exact(3).take(frames) {
                let fl = sanitize_finite(frame[0]);
                let fr = sanitize_finite(frame[1]);
                let fc = sanitize_finite(frame[2]) * INV_SQRT_2;
                out.push(((fl + fc) * norm).clamp(-1.0, 1.0));
                out.push(((fr + fc) * norm).clamp(-1.0, 1.0));
            }
        }
        4 => {
            // Quad: FL, FR, BL, BR
            let norm = 1.0 / (1.0 + INV_SQRT_2);
            out.reserve(frames * 2);
            for frame in samples.chunks_exact(4).take(frames) {
                let fl = sanitize_finite(frame[0]);
                let fr = sanitize_finite(frame[1]);
                let bl = sanitize_finite(frame[2]) * INV_SQRT_2;
                let br = sanitize_finite(frame[3]) * INV_SQRT_2;
                out.push(((fl + bl) * norm).clamp(-1.0, 1.0));
                out.push(((fr + br) * norm).clamp(-1.0, 1.0));
            }
        }
        5 => {
            // 5.0: FL, FR, FC, BL, BR
            let norm = 1.0 / (1.0 + 2.0 * INV_SQRT_2);
            out.reserve(frames * 2);
            for frame in samples.chunks_exact(5).take(frames) {
                let fl = sanitize_finite(frame[0]);
                let fr = sanitize_finite(frame[1]);
                let fc = sanitize_finite(frame[2]) * INV_SQRT_2;
                let bl = sanitize_finite(frame[3]) * INV_SQRT_2;
                let br = sanitize_finite(frame[4]) * INV_SQRT_2;
                out.push(((fl + fc + bl) * norm).clamp(-1.0, 1.0));
                out.push(((fr + fc + br) * norm).clamp(-1.0, 1.0));
            }
        }
        6 => {
            // 5.1: FL, FR, FC, LFE, BL, BR (ITU-R BS.775)
            let norm = 1.0 / (1.0 + 2.0 * INV_SQRT_2);
            out.reserve(frames * 2);
            for frame in samples.chunks_exact(6).take(frames) {
                let fl = sanitize_finite(frame[0]);
                let fr = sanitize_finite(frame[1]);
                let fc = sanitize_finite(frame[2]) * INV_SQRT_2;
                let bl = sanitize_finite(frame[4]) * INV_SQRT_2;
                let br = sanitize_finite(frame[5]) * INV_SQRT_2;
                out.push(((fl + fc + bl) * norm).clamp(-1.0, 1.0));
                out.push(((fr + fc + br) * norm).clamp(-1.0, 1.0));
            }
        }
        _ => {
            // 7.1 (8ch+): FL, FR, FC, LFE, BL, BR, SL, SR (ITU-R BS.775)
            let norm = 1.0 / (1.0 + 3.0 * INV_SQRT_2);
            out.reserve(frames * 2);
            for frame in samples.chunks_exact(ch).take(frames) {
                let fl = sanitize_finite(frame[0]);
                let fr = sanitize_finite(frame[1]);
                let fc = sanitize_finite(frame[2]) * INV_SQRT_2;
                let bl = sanitize_finite(frame[4]) * INV_SQRT_2;
                let br = sanitize_finite(frame[5]) * INV_SQRT_2;
                let sl = sanitize_finite(frame[6]) * INV_SQRT_2;
                let sr = if ch >= 8 {
                    sanitize_finite(frame[7]) * INV_SQRT_2
                } else {
                    sl
                };
                out.push(((fl + fc + bl + sl) * norm).clamp(-1.0, 1.0));
                out.push(((fr + fc + br + sr) * norm).clamp(-1.0, 1.0));
            }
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

    #[test]
    fn downmixes_mono_51_and_71_preserving_center_without_clipping() {
        // 1. Mono (1ch) -> identical L/R + NaN/over-1.0 sanitization
        let mut mono_out = Vec::new();
        push_interleaved_to_stereo(&[0.5, -0.25, f32::NAN, 1.25], 1, 4, &mut mono_out);
        assert_eq!(mono_out, vec![0.5, 0.5, -0.25, -0.25, 0.0, 0.0, 1.0, 1.0]);

        // 2. 5.1 (6ch: FL, FR, FC, LFE, BL, BR) with active Center vocal tone only
        let mut center_only_51 = Vec::new();
        push_interleaved_to_stereo(&[0.0, 0.0, 0.8, 0.0, 0.0, 0.0], 6, 1, &mut center_only_51);
        assert!((center_only_51[0] - center_only_51[1]).abs() < 1e-6);
        assert!(center_only_51[0] > 0.2, "Center vocal dropped: {:?}", center_only_51);

        // 5.1 full-scale stress test must not clip above 1.0
        let mut hot_51 = Vec::new();
        push_interleaved_to_stereo(&[1.0, 1.0, 1.0, 1.0, 1.0, 1.0], 6, 1, &mut hot_51);
        assert!(hot_51[0] <= 1.0 && hot_51[0] > 0.99);
        assert!(hot_51[1] <= 1.0 && hot_51[1] > 0.99);

        // 3. 7.1 (8ch: FL, FR, FC, LFE, BL, BR, SL, SR) preserves Center + Surrounds without clipping
        let mut out_71 = Vec::new();
        push_interleaved_to_stereo(
            &[0.0, 0.0, 0.8, 0.0, 0.4, 0.0, 0.4, 0.0],
            8,
            1,
            &mut out_71,
        );
        assert!(out_71[0] > out_71[1], "Left surrounds should weight L > R: {out_71:?}");
        assert!(out_71[1] > 0.15, "Center vocal should remain audible on R: {out_71:?}");

        let mut hot_71 = Vec::new();
        push_interleaved_to_stereo(&[1.0; 8], 8, 1, &mut hot_71);
        assert!(hot_71[0] <= 1.0 && hot_71[0] > 0.99);
        assert!(hot_71[1] <= 1.0 && hot_71[1] > 0.99);
    }

    #[test]
    fn detects_truehd_and_matroska_atmos_without_false_positives() {
        // Positive: raw .thd / .mlp extensions and raw TrueHD major syncword (96 kHz)
        let raw_thd_96k = [0x00, 0x10, 0x00, 0x00, 0xF8, 0x72, 0x6F, 0xBA, 0x10, 0x00, 0x00, 0x00];
        assert_eq!(
            detect_atmos_in_bytes(&raw_thd_96k, None, "movie.bin"),
            Some(AtmosContainerKind::TrueHd)
        );
        assert_eq!(parse_truehd_sample_rate(&raw_thd_96k), Some(96_000));
        assert_eq!(
            detect_atmos_in_bytes(&[], None, "album/01.thd"),
            Some(AtmosContainerKind::TrueHd)
        );
        assert_eq!(
            detect_atmos_in_bytes(&[], None, "album/01.mlp"),
            Some(AtmosContainerKind::TrueHd)
        );

        // Positive: Matroska EBML header with A_TRUEHD or A_EAC3
        let mut mkv_truehd = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81];
        mkv_truehd.extend_from_slice(b"...matroska...A_TRUEHD...");
        assert_eq!(
            detect_atmos_in_bytes(&mkv_truehd, None, "concert.mkv"),
            Some(AtmosContainerKind::TrueHd)
        );

        let mut mka_eac3 = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81];
        mka_eac3.extend_from_slice(b"...matroska...A_EAC3...");
        assert_eq!(
            detect_atmos_in_bytes(&mka_eac3, None, "track.mka"),
            Some(AtmosContainerKind::Eac3)
        );

        // Negative: plain FLAC or Opus inside Matroska MUST NOT route to Cavern
        let mut mkv_flac = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81];
        mkv_flac.extend_from_slice(b"...matroska...A_FLAC...");
        assert_eq!(detect_atmos_in_bytes(&mkv_flac, None, "album.mka"), None);

        let mut mkv_opus = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81];
        mkv_opus.extend_from_slice(b"...matroska...A_OPUS...");
        assert_eq!(detect_atmos_in_bytes(&mkv_opus, None, "podcast.mkv"), None);

        // Badge tier classification: TrueHD 48 kHz vs 96 kHz/192 kHz vs E-AC-3
        assert_eq!(
            atmos_codec_badge(AtmosContainerKind::TrueHd, 48_000, true),
            "DOLBY ATMOS LOSSLESS"
        );
        assert_eq!(
            atmos_codec_badge(AtmosContainerKind::TrueHd, 96_000, true),
            "DOLBY ATMOS HI-RES"
        );
        assert_eq!(
            atmos_codec_badge(AtmosContainerKind::TrueHd, 192_000, true),
            "DOLBY ATMOS HI-RES"
        );
        assert_eq!(
            atmos_codec_badge(AtmosContainerKind::Eac3, 48_000, true),
            "DOLBY ATMOS"
        );
    }

    #[test]
    fn decodes_32bit_float_wav_96khz_and_384khz_without_nan_or_clipping() {
        for sr in [96_000u32, 384_000u32] {
            let frames = 256usize;
            let mut samples = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                let s = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / sr as f32).sin() * 0.5;
                samples.push(s);
                samples.push(-s);
            }
            // Inject an over-full-scale float (+1.15) and a NaN to confirm safe sanitization
            samples[4] = 1.15;
            samples[5] = f32::NAN;

            let wav = build_ieee_float32_wav(sr, 2, &samples);
            let tmp = std::env::temp_dir().join(format!(
                "void-f32wav-{sr}-{}.wav",
                std::process::id()
            ));
            std::fs::write(&tmp, &wav).unwrap();

            let spec = StreamSpec {
                source: tmp.to_string_lossy().into_owned(),
                headers: std::collections::HashMap::new(),
                cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
            };
            let stream = AudioStream::open(&spec, None).unwrap();
            let (mut dec, info) = SymphoniaDecoder::open(stream, &spec.source).unwrap();
            assert_eq!(info.codec_badge, "WAV");
            assert_eq!(info.sample_rate, sr);
            assert_eq!(info.bit_depth, 32);
            assert_eq!(info.channels, 2);
            let dur = info.duration_sec.expect("WAV duration");
            assert!((dur - frames as f64 / sr as f64).abs() < 1e-4);

            let mut decoded = vec![0.0f32; frames * 2];
            let n = dec.decode_frames(&mut decoded).unwrap();
            assert_eq!(n, frames);
            for &v in &decoded[..n * 2] {
                assert!(v.is_finite(), "non-finite sample in 32-bit float WAV output");
                assert!(v >= -1.0 && v <= 1.0, "unclamped sample {v} in 32-bit float WAV output");
            }
            assert_eq!(decoded[4], 1.0);
            assert_eq!(decoded[5], 0.0);

            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn build_ieee_float32_wav(sample_rate: u32, channels: u16, interleaved: &[f32]) -> Vec<u8> {
        let data_bytes = (interleaved.len() * 4) as u32;
        let block_align = channels * 4;
        let byte_rate = sample_rate * block_align as u32;
        let riff_size = 4 + (8 + 16) + (8 + data_bytes);
        let mut buf = Vec::with_capacity((riff_size + 8) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&32u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for &s in interleaved {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        buf
    }

    fn build_pcm_int_wav(sample_rate: u32, channels: u16, bits: u16, raw_data: &[u8]) -> Vec<u8> {
        let data_bytes = raw_data.len() as u32;
        let block_align = channels * (bits / 8);
        let byte_rate = sample_rate * block_align as u32;
        let riff_size = 4 + (8 + 16) + (8 + data_bytes);
        let mut buf = Vec::with_capacity((riff_size + 8) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        buf.extend_from_slice(raw_data);
        buf
    }

    #[test]
    fn seek_to_zero_from_mid_track_flushes_and_resets_position_accurately() {
        let sr = 44_100u32;
        let total_frames = sr as usize * 2; // 2.0 seconds
        let mut raw = Vec::with_capacity(total_frames * 4);
        for i in 0..total_frames {
            // Distinct amplitude in first half (+0.25) vs second half (+0.75)
            let sample: i16 = if i < sr as usize { 8_192 } else { 24_576 };
            raw.extend_from_slice(&sample.to_le_bytes());
            raw.extend_from_slice(&(-sample).to_le_bytes());
        }

        let wav = build_pcm_int_wav(sr, 2, 16, &raw);
        let tmp = std::env::temp_dir().join(format!("void-seek0-{}.wav", std::process::id()));
        std::fs::write(&tmp, &wav).unwrap();

        let spec = StreamSpec {
            source: tmp.to_string_lossy().into_owned(),
            headers: std::collections::HashMap::new(),
            cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
        };
        let stream = AudioStream::open(&spec, None).unwrap();
        let (mut dec, _) = SymphoniaDecoder::open(stream, &spec.source).unwrap();

        // Advance well past 1.0s into the second half (+0.75 region)
        let mut buf = vec![0.0f32; 4096 * 2];
        while dec.position_sec() < 1.2 {
            let n = dec.decode_frames(&mut buf).unwrap();
            assert!(n > 0);
        }
        assert!(dec.position_sec() >= 1.2);
        assert!((buf[0] - 0.75).abs() < 0.01, "expected mid-track sample ~0.75, got {}", buf[0]);

        // Seek back to 0.0s: position_sec must reset to 0.0 and next audio must be first-half (+0.25)
        dec.seek_sec(0.0).unwrap();
        assert!(dec.position_sec() < 1e-4, "expected position_sec == 0.0, got {}", dec.position_sec());

        let mut after_seek = vec![0.0f32; 512 * 2];
        let n = dec.decode_frames(&mut after_seek).unwrap();
        assert_eq!(n, 512);
        assert!(
            (after_seek[0] - 0.25).abs() < 0.001,
            "expected beginning-of-track sample ~0.25 after seek(0.0), got {}",
            after_seek[0]
        );
        assert!(
            (after_seek[1] + 0.25).abs() < 0.001,
            "expected beginning-of-track R sample ~-0.25 after seek(0.0), got {}",
            after_seek[1]
        );

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn lossless_16bit_and_24bit_passthrough_preserves_exact_amplitude_without_resampling() {
        use crate::native_bridge::audio::dsp::{DspChain, StereoResampler};

        // 1. 16-bit / 44.1 kHz Lossless stereo WAV
        let sr16 = 44_100u32;
        let expected16: [(i16, i16); 4] = [
            (0, 0),
            (16_384, -16_384),   // +0.5 / -0.5
            (32_767, -32_768),   // full scale without clipping
            (24_576, -8_192),    // +0.75 / -0.25
        ];
        let mut raw16 = Vec::new();
        for &(l, r) in &expected16 {
            raw16.extend_from_slice(&l.to_le_bytes());
            raw16.extend_from_slice(&r.to_le_bytes());
        }
        let wav16 = build_pcm_int_wav(sr16, 2, 16, &raw16);
        let tmp16 = std::env::temp_dir().join(format!("void-pcm16-{}.wav", std::process::id()));
        std::fs::write(&tmp16, &wav16).unwrap();

        let spec16 = StreamSpec {
            source: tmp16.to_string_lossy().into_owned(),
            headers: std::collections::HashMap::new(),
            cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
        };
        let (mut dec16, info16) =
            SymphoniaDecoder::open(AudioStream::open(&spec16, None).unwrap(), &spec16.source)
                .unwrap();
        assert_eq!(info16.sample_rate, sr16);
        assert_eq!(info16.bit_depth, 16);
        let resampler16 = StereoResampler::new(info16.output_sample_rate, sr16);
        assert!(!resampler16.is_active(), "16-bit/44.1k should bypass resampler when rates match");
        let mut dsp16 = DspChain::new(sr16);
        let mut out16 = vec![0.0f32; expected16.len() * 2];
        assert_eq!(dec16.decode_frames(&mut out16).unwrap(), expected16.len());
        dsp16.process_interleaved_stereo(&mut out16);
        for (i, &(l_i, r_i)) in expected16.iter().enumerate() {
            let exp_l = l_i as f32 / 32_768.0;
            let exp_r = r_i as f32 / 32_768.0;
            assert!(
                (out16[i * 2] - exp_l).abs() < 1e-4,
                "16-bit L frame {i}: expected {exp_l}, got {}",
                out16[i * 2]
            );
            assert!(
                (out16[i * 2 + 1] - exp_r).abs() < 1e-4,
                "16-bit R frame {i}: expected {exp_r}, got {}",
                out16[i * 2 + 1]
            );
        }
        let _ = std::fs::remove_file(&tmp16);

        // 2. 24-bit / 96 kHz Hi-Res Lossless stereo WAV
        let sr24 = 96_000u32;
        let expected24: [(i32, i32); 4] = [
            (0, 0),
            (4_194_304, -4_194_304),   // +0.5 / -0.5
            (8_388_607, -8_388_608),   // full-scale 24-bit without limiter compression
            (6_291_456, -2_097_152),   // +0.75 / -0.25
        ];
        let mut raw24 = Vec::new();
        for &(l, r) in &expected24 {
            let lb = l.to_le_bytes();
            let rb = r.to_le_bytes();
            raw24.extend_from_slice(&lb[0..3]);
            raw24.extend_from_slice(&rb[0..3]);
        }
        let wav24 = build_pcm_int_wav(sr24, 2, 24, &raw24);
        let tmp24 = std::env::temp_dir().join(format!("void-pcm24-{}.wav", std::process::id()));
        std::fs::write(&tmp24, &wav24).unwrap();

        let spec24 = StreamSpec {
            source: tmp24.to_string_lossy().into_owned(),
            headers: std::collections::HashMap::new(),
            cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
        };
        let (mut dec24, info24) =
            SymphoniaDecoder::open(AudioStream::open(&spec24, None).unwrap(), &spec24.source)
                .unwrap();
        assert_eq!(info24.sample_rate, sr24);
        assert_eq!(info24.bit_depth, 24);
        let resampler24 = StereoResampler::new(info24.output_sample_rate, sr24);
        assert!(!resampler24.is_active(), "24-bit/96k should bypass resampler when rates match");
        let mut dsp24 = DspChain::new(sr24);
        let mut out24 = vec![0.0f32; expected24.len() * 2];
        assert_eq!(dec24.decode_frames(&mut out24).unwrap(), expected24.len());
        dsp24.process_interleaved_stereo(&mut out24);
        for (i, &(l_i, r_i)) in expected24.iter().enumerate() {
            let exp_l = l_i as f32 / 8_388_608.0;
            let exp_r = r_i as f32 / 8_388_608.0;
            assert!(
                (out24[i * 2] - exp_l).abs() < 1e-6,
                "24-bit L frame {i}: expected {exp_l}, got {}",
                out24[i * 2]
            );
            assert!(
                (out24[i * 2 + 1] - exp_r).abs() < 1e-6,
                "24-bit R frame {i}: expected {exp_r}, got {}",
                out24[i * 2 + 1]
            );
        }
        let _ = std::fs::remove_file(&tmp24);
    }
}
