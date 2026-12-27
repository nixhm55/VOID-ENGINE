use super::{
    decoder::{
        atmos_codec_badge, detect_atmos, fixup_codec_params, parse_truehd_sample_rate,
        resolved_bit_depth, AtmosContainerKind,
    },
    dsd::{probe_dsd, read_dsf_id3v2_tail},
    stream::{
        is_remote_source, normalize_local_source, AudioStream, StreamSpec,
        DEFAULT_STREAM_CACHE_BYTES,
    },
};
use image::imageops::FilterType;
use serde::Serialize;
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{self, Cursor, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use symphonia::core::{
    codecs::{
        CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL,
        CODEC_TYPE_OPUS, CODEC_TYPE_VORBIS,
    },
    formats::FormatOptions,
    io::MediaSourceStream,
    meta::{MetadataOptions, StandardTagKey},
    probe::Hint,
};

pub(crate) const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &[
    "dsf", "dff", "m4a", "ec3", "eac3", "thd", "mlp", "mka", "mkv", "flac", "wav", "aiff", "aif",
    "mp3", "mp4", "aac", "ogg", "opus", "alac", "wv",
];

const MAX_SCAN_DEPTH: usize = 16;
const MAX_SCAN_FILES: usize = 20_000;
const MAX_SIDECAR_LYRICS_BYTES: u64 = 512 * 1024;
const MAX_FOLDER_COVER_BYTES: u64 = 15 * 1024 * 1024;
const MAX_MATROSKA_META_ELEM_BYTES: usize = 2 * 1024 * 1024;
const MAX_MATROSKA_ATTACHMENTS_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrackMetadata {
    pub(crate) title: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) codec_badge: String,
    pub(crate) sample_rate: u32,
    pub(crate) bit_depth: u16,
    pub(crate) channels: u16,
    pub(crate) duration_sec: Option<f64>,
    pub(crate) lyrics: Option<String>,
    pub(crate) lyrics_synced: bool,
    pub(crate) cover_data_url: Option<String>,
    pub(crate) cover_thumb_data_url: Option<String>,
}

/// Filters out macOS / Windows junk files and playlists when scanning music folders.
pub(crate) fn is_ignored_os_junk_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    file_name == "Icon\r"
        || file_name.starts_with("._")
        || lower == ".ds_store"
        || lower == "thumbs.db"
        || lower == "desktop.ini"
        || lower.ends_with(".m3u")
        || lower.ends_with(".m3u8")
        || lower.ends_with(".pls")
        || lower.ends_with(".nfo")
        || lower.ends_with(".txt")
}

/// Zero-waste metadata probe:
/// - For `.dsf`, reads ONLY the 92-byte header and jumps directly to `metadata_pointer`
///   for the tail ID3v2 block—never downloads the 850 MiB DSD256 audio body.
/// - Downscales huge embedded covers (up to 4167×4167 px / 6.6 MiB) into disk-cached
///   320×320 thumbnails and 800×800 Now Playing JPEGs.
pub(crate) fn probe_metadata(
    source: &str,
    headers: HashMap<String, String>,
) -> io::Result<TrackMetadata> {
    let local_path = if is_remote_source(source) {
        None
    } else {
        Some(normalize_local_source(source)?)
    };
    let effective_source = local_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| source.to_string());

    let spec = StreamSpec {
        source: effective_source.clone(),
        headers,
        cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
    };
    let mut stream = AudioStream::open(&spec, None)?;
    let lower = effective_source.to_ascii_lowercase();

    // 1. Zero-waste DSD (.dsf / .dff) metadata path
    if let Some(dsd_info) = probe_dsd(&mut stream)? {
        let mut meta = TrackMetadata {
            codec_badge: dsd_info.format_badge().to_string(),
            sample_rate: dsd_info.sample_rate_hz,
            bit_depth: 1,
            channels: dsd_info.channels,
            duration_sec: Some(dsd_info.duration_sec()),
            ..Default::default()
        };
        if let Some(id3_bytes) = read_dsf_id3v2_tail(&mut stream, &dsd_info)? {
            parse_id3v2_into(&id3_bytes, &mut meta);
        }
        maybe_load_sidecar_lyrics(local_path.as_deref(), &mut meta);
        maybe_load_folder_cover(local_path.as_deref(), &mut meta);
        return Ok(meta);
    }

    // 2. Check Dolby Atmos (E-AC-3 JOC or Lossless TrueHD/MLP in raw, MP4, or Matroska)
    let atmos_kind = detect_atmos(&mut stream, &lower)?;
    let mut head_magic = [0u8; 16];
    let head_len = stream.read_range_at(0, &mut head_magic).unwrap_or(0);
    let is_matroska = head_len >= 4 && head_magic[0..4] == [0x1A, 0x45, 0xDF, 0xA3];
    let truehd_sr = if atmos_kind == Some(AtmosContainerKind::TrueHd) {
        parse_truehd_sample_rate(&head_magic[..head_len])
    } else {
        None
    };

    let initial_sr = match atmos_kind {
        Some(AtmosContainerKind::TrueHd) => truehd_sr.unwrap_or(48_000),
        Some(AtmosContainerKind::Eac3) => 48_000,
        None => 44_100,
    };
    let mut meta = TrackMetadata {
        codec_badge: match atmos_kind {
            Some(kind) => atmos_codec_badge(kind, initial_sr, true).to_string(),
            None => "AUDIO".to_string(),
        },
        sample_rate: initial_sr,
        bit_depth: if atmos_kind.is_some() { 24 } else { 16 },
        channels: 2,
        ..Default::default()
    };

    // 2b. Lightweight Matroska (.mka / .mkv) EBML parser for Info, Tracks, Tags & Attachments
    // (handles Blu-ray TrueHD Atmos .mka rips with embedded cover.jpg and SeekHead pointers).
    if is_matroska {
        parse_matroska_metadata(&mut stream, &mut meta);
        if let Some(kind) = atmos_kind {
            meta.codec_badge = atmos_codec_badge(kind, meta.sample_rate, true).to_string();
        }
    }

    // 3. Probe container tags via Symphonia (ALAC, FLAC, MP4/Atmos, WAV, AIFF, MP3, AAC, OGG)
    stream.seek(SeekFrom::Start(0))?;
    let mss = MediaSourceStream::new(Box::new(stream), Default::default());
    let mut hint = Hint::new();
    let ext_lower = effective_source
        .split(['?', '#'])
        .next()
        .and_then(|s| s.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()));
    if let Some(ext) = ext_lower.as_deref() {
        hint.with_extension(ext);
    }

    if let Ok(mut probed) = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) {
        if let Some(track) = probed
            .format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        {
            let mut p = track.codec_params.clone();
            let alac_cfg = fixup_codec_params(&mut p);
            // For Matroska TrueHD/Atmos, trust Matroska's own Tracks/SamplingFrequency
            // rather than letting Symphonia overwrite it from a secondary non-Atmos track.
            if !(is_matroska && atmos_kind.is_some()) {
                if let Some(sr) = p.sample_rate.filter(|&sr| sr >= 8_000) {
                    meta.sample_rate = sr;
                }
            }
            if atmos_kind.is_none() {
                meta.bit_depth = resolved_bit_depth(&p);
            }
            if !(is_matroska && atmos_kind.is_some()) {
                if let Some(ch) = alac_cfg
                    .map(|c| c.channels as u16)
                    .or_else(|| p.channels.map(|c| c.count() as u16))
                {
                    meta.channels = ch;
                }
            }
            if let Some(frames) = p.n_frames {
                if meta.sample_rate >= 8_000 {
                    let secs = frames as f64 / meta.sample_rate as f64;
                    if secs.is_finite() && secs > 0.0 && secs < 86_400.0 {
                        meta.duration_sec = Some(secs);
                    }
                }
            }
            if atmos_kind.is_none() {
                meta.codec_badge = match p.codec {
                    CODEC_TYPE_ALAC => "ALAC",
                    CODEC_TYPE_FLAC => "FLAC",
                    CODEC_TYPE_AAC => "AAC",
                    CODEC_TYPE_MP3 => "MP3",
                    CODEC_TYPE_VORBIS => "VORBIS",
                    CODEC_TYPE_OPUS => "OPUS",
                    _ if matches!(ext_lower.as_deref(), Some("aiff" | "aif")) => "AIFF",
                    _ if matches!(ext_lower.as_deref(), Some("wav")) => "WAV",
                    _ => "PCM",
                }
                .to_string();
            }
        }

        if let Some(rev) = probed.metadata.get().and_then(|m| m.current().cloned()) {
            apply_symphonia_revision(&rev, &mut meta);
        }
        if let Some(rev) = probed.format.metadata().current().cloned() {
            apply_symphonia_revision(&rev, &mut meta);
        }
    }

    if let Some(kind) = atmos_kind {
        meta.codec_badge = atmos_codec_badge(kind, meta.sample_rate, true).to_string();
    }

    maybe_load_sidecar_lyrics(local_path.as_deref(), &mut meta);
    maybe_load_folder_cover(local_path.as_deref(), &mut meta);
    Ok(meta)
}

/// Local folder cover art fallback for ALL audio formats when no embedded artwork is present.
/// Search priority: preferred cover names (`cover.*`, `folder.*`, `front.*`, `album.*`) in the
/// track's directory -> first valid image file directly in the track's directory -> matching
/// images inside an `Artwork` or `Covers` subfolder (all capped at 15 MiB).
pub(crate) fn maybe_load_folder_cover(audio_path: Option<&Path>, meta: &mut TrackMetadata) {
    if meta.cover_data_url.is_some() {
        return;
    }
    let Some(parent) = audio_path.and_then(|p| p.parent()) else {
        return;
    };
    if let Some(img_path) = find_cover_image_in_dir(parent).or_else(|| find_cover_in_artwork_subdirs(parent)) {
        if let Ok(bytes) = fs::read(&img_path) {
            if let Some((cover_url, thumb_url)) = build_cover_data_urls(&bytes) {
                meta.cover_data_url = Some(cover_url);
                meta.cover_thumb_data_url = Some(thumb_url);
            }
        }
    }
}

fn find_cover_in_artwork_subdirs(parent: &Path) -> Option<PathBuf> {
    let Ok(entries) = fs::read_dir(parent) else {
        return None;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| matches!(n.to_ascii_lowercase().as_str(), "artwork" | "covers"))
        })
        .map(|e| e.path())
        .collect();
    subdirs.sort();
    for dir in subdirs {
        if let Some(found) = find_cover_image_in_dir(&dir) {
            return Some(found);
        }
    }
    None
}

fn find_cover_image_in_dir(dir: &Path) -> Option<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return None;
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_meta) = fs::metadata(&path) else {
            continue;
        };
        if !file_meta.is_file() || file_meta.len() == 0 || file_meta.len() > MAX_FOLDER_COVER_BYTES {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || is_ignored_os_junk_file(name) {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if matches!(ext.as_deref(), Some("jpg" | "jpeg" | "png" | "webp")) {
            candidates.push(path);
        }
    }
    candidates.sort();

    // Prefer canonical cover filenames in priority order before generic album images.
    for preferred_stem in ["cover", "folder", "front", "album"] {
        if let Some(found) = candidates.iter().find(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case(preferred_stem))
        }) {
            return Some(found.clone());
        }
    }
    candidates.into_iter().next()
}

// --- Lightweight EBML / Matroska (.mka / .mkv) Metadata & Attachment Parser ---

const EBML_ID_HEADER: u32 = 0x1A45_DFA3;
const EBML_ID_SEGMENT: u32 = 0x1853_8067;
const EBML_ID_SEEK_HEAD: u32 = 0x114D_9B74;
const EBML_ID_SEEK: u32 = 0x4DBB;
const EBML_ID_SEEK_ID: u32 = 0x53AB;
const EBML_ID_SEEK_POSITION: u32 = 0x53AC;
const EBML_ID_INFO: u32 = 0x1549_A966;
const EBML_ID_TIMESTAMP_SCALE: u32 = 0x2AD7_B1;
const EBML_ID_DURATION: u32 = 0x4489;
const EBML_ID_TITLE: u32 = 0x7BA9;
const EBML_ID_TRACKS: u32 = 0x1654_AE6B;
const EBML_ID_TRACK_ENTRY: u32 = 0xAE;
const EBML_ID_CODEC_ID: u32 = 0x86;
const EBML_ID_AUDIO: u32 = 0xE1;
const EBML_ID_SAMPLING_FREQ: u32 = 0xB5;
const EBML_ID_OUTPUT_SAMPLING_FREQ: u32 = 0x78B5;
const EBML_ID_CHANNELS: u32 = 0x9F;
const EBML_ID_BIT_DEPTH: u32 = 0x6264;
const EBML_ID_CLUSTER: u32 = 0x1F43_B675;
const EBML_ID_ATTACHMENTS: u32 = 0x1941_A469;
const EBML_ID_ATTACHED_FILE: u32 = 0x61A7;
const EBML_ID_FILE_NAME: u32 = 0x466E;
const EBML_ID_FILE_MIME: u32 = 0x4660;
const EBML_ID_FILE_DATA: u32 = 0x465C;
const EBML_ID_TAGS: u32 = 0x1254_C367;
const EBML_ID_TAG: u32 = 0x7373;
const EBML_ID_TARGETS: u32 = 0x63C0;
const EBML_ID_TARGET_TYPE_VALUE: u32 = 0x68CA;
const EBML_ID_SIMPLE_TAG: u32 = 0x67C8;
const EBML_ID_TAG_NAME: u32 = 0x45A3;
const EBML_ID_TAG_STRING: u32 = 0x4487;

#[derive(Default)]
struct MatroskaParsedMeta {
    info_title: Option<String>,
    track_title: Option<String>,
    album_title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    lyrics: Option<String>,
    duration_sec: Option<f64>,
    sample_rate: Option<u32>,
    channels: Option<u16>,
    bit_depth: Option<u16>,
    best_cover: Option<(u8, Vec<u8>)>,
}

fn parse_matroska_metadata(stream: &mut AudioStream, meta: &mut TrackMetadata) {
    let file_len = stream.len().unwrap_or(u64::MAX);
    let mut hdr = [0u8; 64];
    let Ok(n) = stream.read_range_at(0, &mut hdr) else {
        return;
    };
    if n < 12 {
        return;
    }
    let Some((ebml_id, ebml_size, ebml_hdr_len)) = read_ebml_elem_header(&hdr[..n]) else {
        return;
    };
    if ebml_id != EBML_ID_HEADER {
        return;
    }
    let Some(ebml_data_len) = ebml_size else {
        return;
    };
    let seg_offset = ebml_hdr_len as u64 + ebml_data_len;

    let mut seg_hdr = [0u8; 24];
    let Ok(sn) = stream.read_range_at(seg_offset, &mut seg_hdr) else {
        return;
    };
    let Some((seg_id, seg_size, seg_hdr_len)) = read_ebml_elem_header(&seg_hdr[..sn]) else {
        return;
    };
    if seg_id != EBML_ID_SEGMENT {
        return;
    }
    let seg_data_start = seg_offset + seg_hdr_len as u64;
    let seg_end = seg_size
        .and_then(|s| seg_data_start.checked_add(s))
        .unwrap_or(file_len)
        .min(file_len);

    let mut parsed = MatroskaParsedMeta::default();
    let mut visited = BTreeSet::<u64>::new();
    let mut seek_targets: Vec<(u32, u64)> = Vec::new();

    // 1. Walk top-level Segment children sequentially until the first Cluster (or 64 elements)
    let mut pos = seg_data_start;
    for _ in 0..64 {
        if pos + 4 >= seg_end {
            break;
        }
        let mut eh = [0u8; 16];
        let Ok(en) = stream.read_range_at(pos, &mut eh) else {
            break;
        };
        let Some((id, size_opt, hlen)) = read_ebml_elem_header(&eh[..en]) else {
            break;
        };
        if id == EBML_ID_CLUSTER {
            // Stop sequential walk at audio Clusters; rely on SeekHead for trailing Tags/Attachments.
            break;
        }
        let Some(size) = size_opt else {
            break;
        };
        let data_pos = pos + hlen as u64;
        let next_pos = data_pos.saturating_add(size);
        if next_pos > seg_end {
            break;
        }
        if visited.insert(pos) {
            handle_matroska_top_level(
                stream,
                id,
                data_pos,
                size,
                seg_data_start,
                &mut seek_targets,
                &mut parsed,
            );
        }
        pos = next_pos;
    }

    // 2. Follow SeekHead pointers (e.g., Attachments/Tags placed at the end of a 200 MiB .mka)
    let mut idx = 0usize;
    while idx < seek_targets.len() && idx < 32 {
        let (target_id, target_pos) = seek_targets[idx];
        idx += 1;
        if !matches!(
            target_id,
            EBML_ID_SEEK_HEAD | EBML_ID_INFO | EBML_ID_TRACKS | EBML_ID_TAGS | EBML_ID_ATTACHMENTS
        ) {
            continue;
        }
        if target_pos + 4 >= seg_end || !visited.insert(target_pos) {
            continue;
        }
        let mut eh = [0u8; 16];
        let Ok(en) = stream.read_range_at(target_pos, &mut eh) else {
            continue;
        };
        let Some((id, Some(size), hlen)) = read_ebml_elem_header(&eh[..en]) else {
            continue;
        };
        if id != target_id {
            continue;
        }
        let data_pos = target_pos + hlen as u64;
        if data_pos.saturating_add(size) > seg_end {
            continue;
        }
        handle_matroska_top_level(
            stream,
            id,
            data_pos,
            size,
            seg_data_start,
            &mut seek_targets,
            &mut parsed,
        );
    }

    // 3. Apply extracted fields to TrackMetadata
    if meta.title.is_none() {
        meta.title = parsed.track_title.or(parsed.info_title);
    }
    if meta.artist.is_none() {
        meta.artist = parsed.artist.or(parsed.album_artist);
    }
    if meta.album.is_none() {
        meta.album = parsed.album_title;
    }
    if meta.lyrics.is_none() {
        if let Some(lyrics) = parsed.lyrics {
            meta.lyrics_synced = looks_like_synced_lrc(&lyrics);
            meta.lyrics = Some(lyrics);
        }
    }
    if let Some(dur) = parsed.duration_sec {
        if dur.is_finite() && dur > 0.0 && dur < 86_400.0 {
            meta.duration_sec = Some(dur);
        }
    }
    if let Some(sr) = parsed.sample_rate.filter(|&sr| sr >= 8_000) {
        meta.sample_rate = sr;
    }
    if let Some(ch) = parsed.channels.filter(|&c| c > 0) {
        meta.channels = ch;
    }
    if let Some(bits) = parsed.bit_depth.filter(|&b| b > 0) {
        meta.bit_depth = bits;
    }
    if meta.cover_data_url.is_none() {
        if let Some((_, cover_bytes)) = parsed.best_cover {
            if let Some((cover_url, thumb_url)) = build_cover_data_urls(&cover_bytes) {
                meta.cover_data_url = Some(cover_url);
                meta.cover_thumb_data_url = Some(thumb_url);
            }
        }
    }
}

fn handle_matroska_top_level(
    stream: &mut AudioStream,
    id: u32,
    data_pos: u64,
    size: u64,
    seg_data_start: u64,
    seek_targets: &mut Vec<(u32, u64)>,
    parsed: &mut MatroskaParsedMeta,
) {
    let cap = if id == EBML_ID_ATTACHMENTS {
        MAX_MATROSKA_ATTACHMENTS_BYTES
    } else {
        MAX_MATROSKA_META_ELEM_BYTES
    };
    if size == 0 || size as usize > cap {
        return;
    }
    let mut buf = vec![0u8; size as usize];
    let Ok(n) = stream.read_range_at(data_pos, &mut buf) else {
        return;
    };
    let data = &buf[..n];
    match id {
        EBML_ID_SEEK_HEAD => parse_mkv_seek_head(data, seg_data_start, seek_targets),
        EBML_ID_INFO => parse_mkv_info(data, parsed),
        EBML_ID_TRACKS => parse_mkv_tracks(data, parsed),
        EBML_ID_TAGS => parse_mkv_tags(data, parsed),
        EBML_ID_ATTACHMENTS => parse_mkv_attachments(data, parsed),
        _ => {}
    }
}

fn parse_mkv_seek_head(data: &[u8], seg_data_start: u64, out: &mut Vec<(u32, u64)>) {
    for (id, body) in iter_ebml_children(data) {
        if id != EBML_ID_SEEK {
            continue;
        }
        let mut seek_id: Option<u32> = None;
        let mut seek_pos: Option<u64> = None;
        for (cid, cbody) in iter_ebml_children(body) {
            match cid {
                EBML_ID_SEEK_ID => seek_id = read_be_u32_var(cbody),
                EBML_ID_SEEK_POSITION => seek_pos = read_be_u64_var(cbody),
                _ => {}
            }
        }
        if let (Some(sid), Some(spos)) = (seek_id, seek_pos) {
            if let Some(abs) = seg_data_start.checked_add(spos) {
                out.push((sid, abs));
            }
        }
    }
}

fn parse_mkv_info(data: &[u8], parsed: &mut MatroskaParsedMeta) {
    let mut timestamp_scale: u64 = 1_000_000;
    let mut raw_duration: Option<f64> = None;
    for (id, body) in iter_ebml_children(data) {
        match id {
            EBML_ID_TIMESTAMP_SCALE => {
                if let Some(v) = read_be_u64_var(body).filter(|&v| v > 0) {
                    timestamp_scale = v;
                }
            }
            EBML_ID_DURATION => raw_duration = read_be_float(body),
            EBML_ID_TITLE => {
                let s = String::from_utf8_lossy(body).trim().to_string();
                if !s.is_empty() && parsed.info_title.is_none() {
                    parsed.info_title = Some(s);
                }
            }
            _ => {}
        }
    }
    if let Some(dur) = raw_duration {
        let secs = dur * (timestamp_scale as f64) / 1_000_000_000.0;
        if secs.is_finite() && secs > 0.0 {
            parsed.duration_sec = Some(secs);
        }
    }
}

fn parse_mkv_tracks(data: &[u8], parsed: &mut MatroskaParsedMeta) {
    let mut best_priority = 0u8;
    for (id, body) in iter_ebml_children(data) {
        if id != EBML_ID_TRACK_ENTRY {
            continue;
        }
        let mut codec_id = String::new();
        let mut audio_body: Option<&[u8]> = None;
        for (cid, cbody) in iter_ebml_children(body) {
            match cid {
                EBML_ID_CODEC_ID => {
                    codec_id = String::from_utf8_lossy(cbody).trim().to_ascii_uppercase();
                }
                EBML_ID_AUDIO => audio_body = Some(cbody),
                _ => {}
            }
        }
        let Some(cbody) = audio_body else {
            continue;
        };
        // Prefer Atmos / TrueHD tracks over any secondary stereo/commentary tracks.
        let priority = if codec_id.starts_with("A_TRUEHD") || codec_id.starts_with("A_MLP") {
            3u8
        } else if codec_id.starts_with("A_EAC3") {
            2u8
        } else {
            1u8
        };
        if priority < best_priority {
            continue;
        }

        let mut sr: Option<u32> = None;
        let mut out_sr: Option<u32> = None;
        let mut ch: Option<u16> = None;
        let mut bits: Option<u16> = None;
        for (aid, abody) in iter_ebml_children(cbody) {
            match aid {
                EBML_ID_SAMPLING_FREQ => {
                    if let Some(v) = read_be_float(abody) {
                        let hz = v.round() as u32;
                        if (8_000..=768_000).contains(&hz) {
                            sr = Some(hz);
                        }
                    }
                }
                EBML_ID_OUTPUT_SAMPLING_FREQ => {
                    if let Some(v) = read_be_float(abody) {
                        let hz = v.round() as u32;
                        if (8_000..=768_000).contains(&hz) {
                            out_sr = Some(hz);
                        }
                    }
                }
                EBML_ID_CHANNELS => {
                    if let Some(v) = read_be_u64_var(abody) {
                        if (1..=32).contains(&v) {
                            ch = Some(v as u16);
                        }
                    }
                }
                EBML_ID_BIT_DEPTH => {
                    if let Some(v) = read_be_u64_var(abody) {
                        if (8..=64).contains(&v) {
                            bits = Some(v as u16);
                        }
                    }
                }
                _ => {}
            }
        }

        let resolved_sr = out_sr.or(sr);
        if priority > best_priority || parsed.sample_rate.is_none() {
            if let Some(hz) = resolved_sr {
                parsed.sample_rate = Some(hz);
            }
            if let Some(c) = ch {
                parsed.channels = Some(c);
            }
            if let Some(b) = bits {
                parsed.bit_depth = Some(b);
            }
            best_priority = priority;
        }
    }
}

fn parse_mkv_tags(data: &[u8], parsed: &mut MatroskaParsedMeta) {
    for (id, body) in iter_ebml_children(data) {
        if id != EBML_ID_TAG {
            continue;
        }
        let mut target_type: Option<u64> = None;
        let mut simple_tags: Vec<(String, String)> = Vec::new();
        for (cid, cbody) in iter_ebml_children(body) {
            match cid {
                EBML_ID_TARGETS => {
                    for (tid, tbody) in iter_ebml_children(cbody) {
                        if tid == EBML_ID_TARGET_TYPE_VALUE {
                            target_type = read_be_u64_var(tbody);
                        }
                    }
                }
                EBML_ID_SIMPLE_TAG => {
                    let mut name: Option<String> = None;
                    let mut value: Option<String> = None;
                    for (sid, sbody) in iter_ebml_children(cbody) {
                        match sid {
                            EBML_ID_TAG_NAME => {
                                name = Some(String::from_utf8_lossy(sbody).trim().to_ascii_uppercase());
                            }
                            EBML_ID_TAG_STRING => {
                                let s = String::from_utf8_lossy(sbody).trim().to_string();
                                if !s.is_empty() {
                                    value = Some(s);
                                }
                            }
                            _ => {}
                        }
                    }
                    if let (Some(k), Some(v)) = (name, value) {
                        simple_tags.push((k, v));
                    }
                }
                _ => {}
            }
        }

        let is_album_scope = target_type == Some(50);
        for (k, v) in simple_tags {
            match k.as_str() {
                "TITLE" => {
                    if is_album_scope {
                        if parsed.album_title.is_none() {
                            parsed.album_title = Some(v);
                        }
                    } else if parsed.track_title.is_none() {
                        parsed.track_title = Some(v);
                    }
                }
                "ALBUM" => {
                    if parsed.album_title.is_none() {
                        parsed.album_title = Some(v);
                    }
                }
                "ARTIST" | "PERFORMER" => {
                    if is_album_scope {
                        if parsed.album_artist.is_none() {
                            parsed.album_artist = Some(v);
                        }
                    } else if parsed.artist.is_none() {
                        parsed.artist = Some(v);
                    }
                }
                "ALBUM_ARTIST" => {
                    if parsed.album_artist.is_none() {
                        parsed.album_artist = Some(v);
                    }
                }
                "LYRICS" => {
                    if parsed.lyrics.is_none() {
                        parsed.lyrics = Some(v);
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse_mkv_attachments(data: &[u8], parsed: &mut MatroskaParsedMeta) {
    for (id, body) in iter_ebml_children(data) {
        if id != EBML_ID_ATTACHED_FILE {
            continue;
        }
        let mut file_name = String::new();
        let mut mime = String::new();
        let mut file_data: Option<&[u8]> = None;
        for (cid, cbody) in iter_ebml_children(body) {
            match cid {
                EBML_ID_FILE_NAME => file_name = String::from_utf8_lossy(cbody).trim().to_ascii_lowercase(),
                EBML_ID_FILE_MIME => mime = String::from_utf8_lossy(cbody).trim().to_ascii_lowercase(),
                EBML_ID_FILE_DATA => file_data = Some(cbody),
                _ => {}
            }
        }
        let Some(bytes) = file_data else {
            continue;
        };
        if bytes.is_empty() || bytes.len() as u64 > MAX_FOLDER_COVER_BYTES {
            continue;
        }
        let is_image = mime.starts_with("image/")
            || file_name.ends_with(".jpg")
            || file_name.ends_with(".jpeg")
            || file_name.ends_with(".png")
            || file_name.ends_with(".webp")
            || detect_image_mime(bytes).is_some();
        if !is_image {
            continue;
        }
        let priority = if file_name.contains("cover") || file_name.contains("front") {
            3u8
        } else if file_name.contains("folder") || file_name.contains("album") {
            2u8
        } else {
            1u8
        };
        if parsed.best_cover.as_ref().map_or(true, |(p, _)| priority > *p) {
            parsed.best_cover = Some((priority, bytes.to_vec()));
        }
    }
}

fn iter_ebml_children(data: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let Some((id, Some(size), hlen)) = read_ebml_elem_header(&data[pos..]) else {
            break;
        };
        let start = pos + hlen;
        let end = start.saturating_add(size as usize);
        if end > data.len() {
            break;
        }
        out.push((id, &data[start..end]));
        pos = end;
    }
    out
}

fn read_ebml_elem_header(data: &[u8]) -> Option<(u32, Option<u64>, usize)> {
    let (id, id_len) = read_ebml_id(data)?;
    let (size, size_len) = read_ebml_size(&data[id_len..])?;
    Some((id, size, id_len + size_len))
}

fn read_ebml_id(data: &[u8]) -> Option<(u32, usize)> {
    let first = *data.first()?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 4 || len > data.len() {
        return None;
    }
    let mut val = 0u32;
    for &b in &data[..len] {
        val = (val << 8) | b as u32;
    }
    Some((val, len))
}

fn read_ebml_size(data: &[u8]) -> Option<(Option<u64>, usize)> {
    let first = *data.first()?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 8 || len > data.len() {
        return None;
    }
    let mask = if len == 8 { 0u8 } else { (1u8 << (8 - len)) - 1 };
    let mut val = (first & mask) as u64;
    for &b in &data[1..len] {
        val = (val << 8) | b as u64;
    }
    let unknown_sentinel = (1u64 << (7 * len)) - 1;
    if val == unknown_sentinel {
        Some((None, len))
    } else {
        Some((Some(val), len))
    }
}

fn read_be_u32_var(data: &[u8]) -> Option<u32> {
    if data.is_empty() || data.len() > 4 {
        return None;
    }
    let mut v = 0u32;
    for &b in data {
        v = (v << 8) | b as u32;
    }
    Some(v)
}

fn read_be_u64_var(data: &[u8]) -> Option<u64> {
    if data.is_empty() || data.len() > 8 {
        return None;
    }
    let mut v = 0u64;
    for &b in data {
        v = (v << 8) | b as u64;
    }
    Some(v)
}

fn read_be_float(data: &[u8]) -> Option<f64> {
    match data.len() {
        4 => Some(f32::from_be_bytes(data.try_into().ok()?) as f64),
        8 => Some(f64::from_be_bytes(data.try_into().ok()?)),
        _ => None,
    }
}

/// Checks for sidecar `.lrc` (preferred, synced) or `.txt` lyrics next to a
/// local audio file (same basename) when embedded lyrics are not present.
pub(crate) fn maybe_load_sidecar_lyrics(audio_path: Option<&Path>, meta: &mut TrackMetadata) {
    if meta.lyrics.is_some() {
        return;
    }
    let Some(path) = audio_path else {
        return;
    };
    for ext in ["lrc", "txt"] {
        let candidate = path.with_extension(ext);
        let Ok(file_meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !file_meta.is_file() || file_meta.len() == 0 || file_meta.len() > MAX_SIDECAR_LYRICS_BYTES
        {
            continue;
        }
        let Ok(bytes) = fs::read(&candidate) else {
            continue;
        };
        let raw = if bytes.len() >= 2
            && ((bytes[0] == 0xFF && bytes[1] == 0xFE) || (bytes[0] == 0xFE && bytes[1] == 0xFF))
        {
            decode_utf16_bom(&bytes)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let cleaned = raw.trim_start_matches('\u{FEFF}').trim().to_string();
        if !cleaned.is_empty() {
            meta.lyrics_synced = looks_like_synced_lrc(&cleaned);
            meta.lyrics = Some(cleaned);
            return;
        }
    }
}

pub(crate) fn is_supported_audio_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|ext| SUPPORTED_AUDIO_EXTENSIONS.contains(&ext.as_str()))
}

/// Expands a list of OS file/directory paths into deduplicated, sorted absolute
/// audio file paths, filtering out OS junk (`.DS_Store`, `Icon\r`, `._*`, etc.),
/// non-audio extensions, symlink loops, and 0-byte files.
pub(crate) fn collect_audio_paths<P: AsRef<Path>>(inputs: &[P]) -> Vec<String> {
    let mut collected = BTreeSet::new();
    let mut visited_dirs = std::collections::HashSet::new();
    for raw in inputs {
        collect_entry(raw.as_ref(), 0, &mut visited_dirs, &mut collected);
        if collected.len() >= MAX_SCAN_FILES {
            break;
        }
    }
    collected.into_iter().collect()
}

fn collect_entry(
    path: &Path,
    depth: usize,
    visited_dirs: &mut std::collections::HashSet<PathBuf>,
    out: &mut BTreeSet<String>,
) {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_SCAN_FILES {
        return;
    }
    let Ok(sym_meta) = fs::symlink_metadata(path) else {
        return;
    };
    // Reject nested symlinks to guarantee zero symlink loops; if the user explicitly
    // picked a symlinked root folder at depth 0, follow it once with canonical cycle tracking.
    if depth > 0 && sym_meta.file_type().is_symlink() {
        return;
    }
    let meta = if sym_meta.file_type().is_symlink() {
        let Ok(target_meta) = fs::metadata(path) else {
            return;
        };
        target_meta
    } else {
        sym_meta
    };
    if meta.is_dir() {
        let canonical_dir = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !visited_dirs.insert(canonical_dir) {
            return;
        }
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        children.sort();
        for child in children {
            collect_entry(&child, depth + 1, visited_dirs, out);
            if out.len() >= MAX_SCAN_FILES {
                break;
            }
        }
    } else if meta.is_file() {
        if meta.len() == 0 {
            return;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        if is_ignored_os_junk_file(name) || !is_supported_audio_extension(path) {
            return;
        }
        let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        out.insert(abs.to_string_lossy().into_owned());
    }
}

fn apply_symphonia_revision(rev: &symphonia::core::meta::MetadataRevision, meta: &mut TrackMetadata) {
    for tag in rev.tags() {
        let val = tag.value.to_string();
        if val.trim().is_empty() {
            continue;
        }
        match tag.std_key {
            Some(StandardTagKey::TrackTitle) if meta.title.is_none() => meta.title = Some(val),
            Some(StandardTagKey::Artist) if meta.artist.is_none() => meta.artist = Some(val),
            Some(StandardTagKey::Album) if meta.album.is_none() => meta.album = Some(val),
            Some(StandardTagKey::Lyrics) if meta.lyrics.is_none() => {
                meta.lyrics_synced = looks_like_synced_lrc(&val);
                meta.lyrics = Some(val);
            }
            _ => {
                let k = tag.key.to_ascii_lowercase();
                if (k == "lyrics" || k == "unsyncedlyrics" || k == "©lyr" || k == "uslt")
                    && meta.lyrics.is_none()
                {
                    meta.lyrics_synced = looks_like_synced_lrc(&val);
                    meta.lyrics = Some(val);
                }
            }
        }
    }

    if meta.cover_data_url.is_none() {
        if let Some(visual) = rev.visuals().first() {
            if let Some((cover_url, thumb_url)) = build_cover_data_urls(&visual.data) {
                meta.cover_data_url = Some(cover_url);
                meta.cover_thumb_data_url = Some(thumb_url);
            }
        }
    }
}

/// Minimal, UTF-8 / UTF-16 / Arabic RTL-safe ID3v2.3 & ID3v2.4 parser for `.dsf` tails.
pub(crate) fn parse_id3v2_into(bytes: &[u8], meta: &mut TrackMetadata) {
    if bytes.len() < 10 || &bytes[0..3] != b"ID3" {
        return;
    }
    let version = bytes[3];
    let tag_size = syncsafe_u32(&bytes[6..10]) as usize;
    let end = (10 + tag_size).min(bytes.len());
    let mut pos = 10usize;

    while pos + 10 <= end {
        let frame_id = &bytes[pos..pos + 4];
        if frame_id == [0, 0, 0, 0] {
            break;
        }
        let frame_size = if version == 4 {
            syncsafe_u32(&bytes[pos + 4..pos + 8]) as usize
        } else {
            u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize
        };
        let flags1 = bytes[pos + 9];
        pos += 10;
        if frame_size == 0 || pos + frame_size > end {
            break;
        }
        let mut body = &bytes[pos..pos + frame_size];
        pos += frame_size;
        // ID3v2.4 Data Length Indicator flag (bit 0) prepends a 4-byte syncsafe length.
        if version == 4 && (flags1 & 0x01) != 0 && body.len() > 4 {
            body = &body[4..];
        }

        match frame_id {
            b"TIT2" if meta.title.is_none() => meta.title = decode_id3_text(body),
            b"TPE1" if meta.artist.is_none() => meta.artist = decode_id3_text(body),
            b"TALB" if meta.album.is_none() => meta.album = decode_id3_text(body),
            b"USLT" if meta.lyrics.is_none() => {
                if let Some(text) = decode_id3_uslt(body) {
                    meta.lyrics_synced = looks_like_synced_lrc(&text);
                    meta.lyrics = Some(text);
                }
            }
            b"APIC" if meta.cover_data_url.is_none() => {
                if let Some(img_bytes) = extract_id3_apic(body) {
                    if let Some((cover_url, thumb_url)) = build_cover_data_urls(img_bytes) {
                        meta.cover_data_url = Some(cover_url);
                        meta.cover_thumb_data_url = Some(thumb_url);
                    }
                }
            }
            _ => {}
        }
    }
}

fn syncsafe_u32(b: &[u8]) -> u32 {
    ((b[0] as u32 & 0x7F) << 21)
        | ((b[1] as u32 & 0x7F) << 14)
        | ((b[2] as u32 & 0x7F) << 7)
        | (b[3] as u32 & 0x7F)
}

fn decode_id3_text(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    let encoding = body[0];
    decode_encoded_bytes(encoding, &body[1..])
}

fn decode_id3_uslt(body: &[u8]) -> Option<String> {
    // [encoding: 1][lang: 3][content descriptor\0][lyrics text]
    if body.len() < 5 {
        return None;
    }
    let encoding = body[0];
    let rest = &body[4..];
    let split_idx = if encoding == 1 || encoding == 2 {
        rest.chunks_exact(2)
            .position(|c| c == [0, 0])
            .map(|p| p * 2 + 2)
    } else {
        rest.iter().position(|&b| b == 0).map(|p| p + 1)
    }?;
    if split_idx >= rest.len() {
        return None;
    }
    decode_encoded_bytes(encoding, &rest[split_idx..])
}

fn decode_encoded_bytes(encoding: u8, data: &[u8]) -> Option<String> {
    let text = match encoding {
        0 => data.iter().map(|&b| b as char).collect::<String>(),
        1 => decode_utf16_bom(data),
        2 => decode_utf16_be(data),
        3 => String::from_utf8_lossy(data).into_owned(),
        _ => String::from_utf8_lossy(data).into_owned(),
    };
    let trimmed = text.trim_matches('\0').trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn decode_utf16_bom(data: &[u8]) -> String {
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xFE {
        let u16s: Vec<u16> = data[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else if data.len() >= 2 && data[0] == 0xFE && data[1] == 0xFF {
        decode_utf16_be(&data[2..])
    } else {
        decode_utf16_be(data)
    }
}

fn decode_utf16_be(data: &[u8]) -> String {
    let u16s: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&u16s)
}

fn extract_id3_apic(body: &[u8]) -> Option<&[u8]> {
    if body.len() < 4 {
        return None;
    }
    let encoding = body[0];
    let mime_end = body[1..].iter().position(|&b| b == 0)? + 1;
    let desc_start = mime_end + 2; // skip null + picture_type byte
    if desc_start >= body.len() {
        return None;
    }
    let rest = &body[desc_start..];
    let img_offset = if encoding == 1 || encoding == 2 {
        rest.chunks_exact(2)
            .position(|c| c == [0, 0])
            .map(|p| p * 2 + 2)?
    } else {
        rest.iter().position(|&b| b == 0)? + 1
    };
    if img_offset >= rest.len() {
        return None;
    }
    Some(&rest[img_offset..])
}

fn looks_like_synced_lrc(lyrics: &str) -> bool {
    lyrics.lines().any(|line| {
        let b = line.trim_start().as_bytes();
        b.len() >= 7 && b[0] == b'[' && b[1].is_ascii_digit() && b[2].is_ascii_digit() && b[3] == b':'
    })
}

/// Downscales embedded cover art to WebView-safe `data:image/jpeg;base64,...` URLs:
/// - `coverDataUrl`: up to 640×640 JPEG (fast IPC, never a blocked `file://` URL)
/// - `coverThumbDataUrl`: up to 320×320 JPEG thumbnail
/// Falls back to direct base64 encoding when raw bytes are already a compact image (<= 1.5 MiB).
fn build_cover_data_urls(raw_bytes: &[u8]) -> Option<(String, String)> {
    if raw_bytes.is_empty() {
        return None;
    }
    let hash = fnv1a_64(raw_bytes);
    let cache_dir = cover_cache_dir();
    let _ = fs::create_dir_all(&cache_dir);
    let thumb_path = cache_dir.join(format!("{hash:016x}_320.jpg"));
    let large_path = cache_dir.join(format!("{hash:016x}_640.jpg"));

    if thumb_path.is_file() && large_path.is_file() {
        if let (Ok(large_bytes), Ok(thumb_bytes)) = (fs::read(&large_path), fs::read(&thumb_path)) {
            return Some((
                format!("data:image/jpeg;base64,{}", encode_base64(&large_bytes)),
                format!("data:image/jpeg;base64,{}", encode_base64(&thumb_bytes)),
            ));
        }
    }

    if let Ok(img) = image::load_from_memory(raw_bytes) {
        let large = if img.width() > 640 || img.height() > 640 {
            img.resize(640, 640, FilterType::Triangle)
        } else {
            img.clone()
        };
        let thumb = if large.width() > 320 || large.height() > 320 {
            large.resize(320, 320, FilterType::Triangle)
        } else {
            large.clone()
        };

        let mut large_buf = Cursor::new(Vec::new());
        let mut thumb_buf = Cursor::new(Vec::new());
        if large
            .to_rgb8()
            .write_to(&mut large_buf, image::ImageFormat::Jpeg)
            .is_ok()
            && thumb
                .to_rgb8()
                .write_to(&mut thumb_buf, image::ImageFormat::Jpeg)
                .is_ok()
        {
            let _ = fs::write(&large_path, large_buf.get_ref());
            let _ = fs::write(&thumb_path, thumb_buf.get_ref());
            return Some((
                format!("data:image/jpeg;base64,{}", encode_base64(large_buf.get_ref())),
                format!("data:image/jpeg;base64,{}", encode_base64(thumb_buf.get_ref())),
            ));
        }
    }

    // Safe fallback for compact embedded covers if image decoding fails
    if raw_bytes.len() <= 1_500_000 {
        let mime = detect_image_mime(raw_bytes)?;
        let url = format!("data:{mime};base64,{}", encode_base64(raw_bytes));
        return Some((url.clone(), url));
    }
    None
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn cover_cache_dir() -> PathBuf {
    std::env::temp_dir().join("void-audio-covers")
}

fn fnv1a_64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[allow(dead_code)]
pub(crate) fn scan_clean_audio_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_ignored_os_junk_file(name_str) {
            continue;
        }
        if entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_macos_and_windows_junk_files() {
        assert!(is_ignored_os_junk_file("Icon\r"));
        assert!(is_ignored_os_junk_file(".DS_Store"));
        assert!(is_ignored_os_junk_file("._track01.flac"));
        assert!(is_ignored_os_junk_file("playlist.m3u"));
        assert!(!is_ignored_os_junk_file("01 - Song.dsf"));
        assert!(!is_ignored_os_junk_file("Atmos Mix.m4a"));
    }

    #[test]
    fn parses_utf8_and_arabic_rtl_id3v2_lyrics() {
        // Build a minimal ID3v2.4 tag with TIT2 and Arabic USLT synced lyrics
        let mut frames = Vec::new();
        let title = b"\x03Habibi";
        frames.extend_from_slice(b"TIT2");
        frames.extend_from_slice(&encode_syncsafe(title.len() as u32));
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(title);

        let arabic_lrc = "[00:12.34] مرحبا بالعالم";
        let mut uslt = vec![3u8, b'a', b'r', b'a', 0u8];
        uslt.extend_from_slice(arabic_lrc.as_bytes());
        frames.extend_from_slice(b"USLT");
        frames.extend_from_slice(&encode_syncsafe(uslt.len() as u32));
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(&uslt);

        let mut tag = Vec::new();
        tag.extend_from_slice(b"ID3\x04\x00\x00");
        tag.extend_from_slice(&encode_syncsafe(frames.len() as u32));
        tag.extend_from_slice(&frames);

        let mut meta = TrackMetadata::default();
        parse_id3v2_into(&tag, &mut meta);
        assert_eq!(meta.title.as_deref(), Some("Habibi"));
        assert_eq!(meta.lyrics.as_deref(), Some(arabic_lrc));
        assert!(meta.lyrics_synced);
    }

    #[test]
    fn collects_audio_paths_recursively_and_filters_junk_and_empty_files() {
        let root = std::env::temp_dir().join(format!(
            "void-audio-collect-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let nested = root.join("Album").join("Disc 1");
        fs::create_dir_all(&nested).unwrap();

        let deep = nested.join("Bonus");
        fs::create_dir_all(&deep).unwrap();
        let valid_files = [
            root.join("01.dsf"),
            root.join("02.ec3"),
            nested.join("03.flac"),
            nested.join("04.m4a"),
            nested.join("05.aiff"),
            nested.join("06.ogg"),
            deep.join("07.mka"),
            deep.join("08.wv"),
            deep.join("09.thd"),
        ];
        for path in &valid_files {
            fs::write(path, b"audio-bytes").unwrap();
        }

        // Empty audio file, artwork, logs, cues, and OS junk must be skipped.
        fs::write(root.join("empty.flac"), b"").unwrap();
        fs::write(root.join(".DS_Store"), b"junk").unwrap();
        fs::write(root.join("Icon\r"), b"junk").unwrap();
        fs::write(root.join("cover.jpg"), b"img").unwrap();
        fs::write(nested.join("front.png"), b"img").unwrap();
        fs::write(nested.join("banner.webp"), b"img").unwrap();
        fs::write(nested.join("._03.flac"), b"junk").unwrap();
        fs::write(nested.join("album.cue"), b"REM").unwrap();
        fs::write(nested.join("rip.log"), b"log").unwrap();
        fs::write(nested.join("info.nfo"), b"nfo").unwrap();
        fs::write(nested.join("playlist.m3u"), b"#EXTM3U").unwrap();
        fs::write(nested.join("readme.txt"), b"notes").unwrap();

        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(&root, deep.join("loop-back"));
        }

        let collected = collect_audio_paths(&[root.clone(), valid_files[0].clone()]);
        assert_eq!(collected.len(), valid_files.len());
        assert!(collected.iter().any(|p| p.ends_with("01.dsf")));
        assert!(collected.iter().any(|p| p.ends_with("02.ec3")));
        assert!(collected.iter().any(|p| p.ends_with("03.flac")));
        assert!(collected.iter().any(|p| p.ends_with("04.m4a")));
        assert!(collected.iter().any(|p| p.ends_with("05.aiff")));
        assert!(collected.iter().any(|p| p.ends_with("06.ogg")));
        assert!(collected.iter().any(|p| p.ends_with("07.mka")));
        assert!(collected.iter().any(|p| p.ends_with("08.wv")));
        assert!(collected.iter().any(|p| p.ends_with("09.thd")));
        assert!(!collected.iter().any(|p| p.ends_with("empty.flac")));
        assert!(!collected.iter().any(|p| p.contains(".DS_Store")));
        assert!(!collected.iter().any(|p| p.contains("._03.flac")));
        assert!(!collected.iter().any(|p| p.ends_with("cover.jpg")));
        assert!(!collected.iter().any(|p| p.ends_with("front.png")));
        assert!(!collected.iter().any(|p| p.ends_with("banner.webp")));
        assert!(!collected.iter().any(|p| p.ends_with("album.cue")));
        assert!(!collected.iter().any(|p| p.ends_with("rip.log")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn loads_sidecar_lrc_over_txt_and_preserves_embedded_lyrics() {
        let root = std::env::temp_dir().join(format!(
            "void-audio-sidecar-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let track = root.join("track.flac");
        let lrc = root.join("track.lrc");
        let txt = root.join("track.txt");
        fs::write(&track, b"flac").unwrap();
        fs::write(&lrc, "[00:05.00] Synced line").unwrap();
        fs::write(&txt, "Plain lyrics line").unwrap();

        // Prefers .lrc when both exist
        let mut meta = TrackMetadata::default();
        maybe_load_sidecar_lyrics(Some(&track), &mut meta);
        assert_eq!(meta.lyrics.as_deref(), Some("[00:05.00] Synced line"));
        assert!(meta.lyrics_synced);

        // Falls back to .txt when .lrc is absent
        fs::remove_file(&lrc).unwrap();
        let mut meta2 = TrackMetadata::default();
        maybe_load_sidecar_lyrics(Some(&track), &mut meta2);
        assert_eq!(meta2.lyrics.as_deref(), Some("Plain lyrics line"));
        assert!(!meta2.lyrics_synced);

        // Preserves embedded lyrics
        let mut meta3 = TrackMetadata {
            lyrics: Some("Embedded lyrics".to_string()),
            lyrics_synced: false,
            ..Default::default()
        };
        maybe_load_sidecar_lyrics(Some(&track), &mut meta3);
        assert_eq!(meta3.lyrics.as_deref(), Some("Embedded lyrics"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extracts_apic_cover_art_as_data_url() {
        // Generate a tiny valid 4x4 RGB JPEG in memory via the image crate
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([220, 40, 80]));
        let mut jpeg_bytes = Cursor::new(Vec::new());
        img.write_to(&mut jpeg_bytes, image::ImageFormat::Jpeg)
            .unwrap();
        let jpeg_data = jpeg_bytes.into_inner();

        // Build an ID3v2.4 APIC frame: [encoding=0][mime="image/jpeg\0"][pic_type=3][desc="\0"][jpeg]
        let mut apic = Vec::new();
        apic.push(0u8);
        apic.extend_from_slice(b"image/jpeg\0");
        apic.push(3u8);
        apic.push(0u8);
        apic.extend_from_slice(&jpeg_data);

        let mut frames = Vec::new();
        frames.extend_from_slice(b"APIC");
        frames.extend_from_slice(&encode_syncsafe(apic.len() as u32));
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(&apic);

        let mut tag = Vec::new();
        tag.extend_from_slice(b"ID3\x04\x00\x00");
        tag.extend_from_slice(&encode_syncsafe(frames.len() as u32));
        tag.extend_from_slice(&frames);

        let mut meta = TrackMetadata::default();
        parse_id3v2_into(&tag, &mut meta);

        let cover = meta
            .cover_data_url
            .as_deref()
            .expect("coverDataUrl should be populated");
        let thumb = meta
            .cover_thumb_data_url
            .as_deref()
            .expect("coverThumbDataUrl should be populated");
        assert!(cover.starts_with("data:image/jpeg;base64,"));
        assert!(thumb.starts_with("data:image/jpeg;base64,"));
        assert!(!cover.starts_with("file://"));
        assert!(!thumb.starts_with("file://"));
    }

    #[test]
    fn probes_32bit_float_wav_and_truehd_atmos_metadata() {
        // 1. 32-bit IEEE float WAV at 384 kHz
        let sr = 384_000u32;
        let frames = 128usize;
        let data_bytes = (frames * 2 * 4) as u32;
        let riff_size = 4 + 24 + 8 + data_bytes;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&(sr * 8).to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(wav.len() + data_bytes as usize, 0);

        let wav_path = std::env::temp_dir().join(format!(
            "void-meta-f32wav-{}.wav",
            std::process::id()
        ));
        fs::write(&wav_path, &wav).unwrap();
        let wav_meta = probe_metadata(wav_path.to_str().unwrap(), HashMap::new()).unwrap();
        assert_eq!(wav_meta.codec_badge, "WAV");
        assert_eq!(wav_meta.sample_rate, 384_000);
        assert_eq!(wav_meta.bit_depth, 32);
        assert_eq!(wav_meta.channels, 2);
        assert!(wav_meta.duration_sec.is_some());
        let _ = fs::remove_file(&wav_path);

        // 2. Raw 48 kHz Dolby TrueHD Atmos (.thd) -> DOLBY ATMOS LOSSLESS
        let thd_48k = [0x00, 0x10, 0x00, 0x00, 0xF8, 0x72, 0x6F, 0xBA, 0x00, 0x00, 0x00, 0x00];
        let thd_48k_path = std::env::temp_dir().join(format!(
            "void-meta-truehd48-{}.thd",
            std::process::id()
        ));
        fs::write(&thd_48k_path, &thd_48k).unwrap();
        let thd_48k_meta = probe_metadata(thd_48k_path.to_str().unwrap(), HashMap::new()).unwrap();
        assert_eq!(thd_48k_meta.codec_badge, "DOLBY ATMOS LOSSLESS");
        assert_eq!(thd_48k_meta.sample_rate, 48_000);
        assert_eq!(thd_48k_meta.bit_depth, 24);
        let _ = fs::remove_file(&thd_48k_path);

        // 3. Raw 96 kHz Dolby TrueHD Atmos (.thd) -> DOLBY ATMOS HI-RES
        let thd_96k = [0x00, 0x10, 0x00, 0x00, 0xF8, 0x72, 0x6F, 0xBA, 0x10, 0x00, 0x00, 0x00];
        let thd_96k_path = std::env::temp_dir().join(format!(
            "void-meta-truehd96-{}.thd",
            std::process::id()
        ));
        fs::write(&thd_96k_path, &thd_96k).unwrap();
        let thd_96k_meta = probe_metadata(thd_96k_path.to_str().unwrap(), HashMap::new()).unwrap();
        assert_eq!(thd_96k_meta.codec_badge, "DOLBY ATMOS HI-RES");
        assert_eq!(thd_96k_meta.sample_rate, 96_000);
        assert_eq!(thd_96k_meta.bit_depth, 24);
        let _ = fs::remove_file(&thd_96k_path);
    }

    #[test]
    fn extracts_matroska_tags_duration_and_embedded_cover_art() {
        // Build a synthetic Blu-ray TrueHD 96 kHz .mka with SeekHead pointing to trailing
        // Tags + Attachments (cover.jpg) placed after a dummy Cluster.
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([30, 140, 220]));
        let mut jpeg = Cursor::new(Vec::new());
        img.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let jpeg_bytes = jpeg.into_inner();

        let ebml_header = ebml_elem(EBML_ID_HEADER, &ebml_elem(0x4282, b"matroska"));

        let mut info_body = Vec::new();
        info_body.extend_from_slice(&ebml_elem(EBML_ID_TIMESTAMP_SCALE, &1_000_000u32.to_be_bytes()));
        info_body.extend_from_slice(&ebml_elem(EBML_ID_DURATION, &259_500.0f64.to_be_bytes()));
        let info_elem = ebml_elem(EBML_ID_INFO, &info_body);

        let mut audio_body = Vec::new();
        audio_body.extend_from_slice(&ebml_elem(EBML_ID_SAMPLING_FREQ, &96_000.0f32.to_be_bytes()));
        audio_body.extend_from_slice(&ebml_elem(EBML_ID_CHANNELS, &[8u8]));
        audio_body.extend_from_slice(&ebml_elem(EBML_ID_BIT_DEPTH, &[24u8]));
        let mut track_entry = Vec::new();
        track_entry.extend_from_slice(&ebml_elem(0x86, b"A_TRUEHD"));
        track_entry.extend_from_slice(&ebml_elem(EBML_ID_AUDIO, &audio_body));
        let tracks_elem = ebml_elem(EBML_ID_TRACKS, &ebml_elem(EBML_ID_TRACK_ENTRY, &track_entry));

        let cluster_elem = ebml_elem(EBML_ID_CLUSTER, &[0u8; 64]);

        let make_simple_tag = |k: &str, v: &str| {
            let mut b = Vec::new();
            b.extend_from_slice(&ebml_elem(EBML_ID_TAG_NAME, k.as_bytes()));
            b.extend_from_slice(&ebml_elem(EBML_ID_TAG_STRING, v.as_bytes()));
            ebml_elem(EBML_ID_SIMPLE_TAG, &b)
        };
        let mut track_tag = Vec::new();
        track_tag.extend_from_slice(&ebml_elem(
            EBML_ID_TARGETS,
            &ebml_elem(EBML_ID_TARGET_TYPE_VALUE, &[30u8]),
        ));
        track_tag.extend_from_slice(&make_simple_tag("TITLE", "Come Together"));
        track_tag.extend_from_slice(&make_simple_tag("ARTIST", "The Beatles"));
        track_tag.extend_from_slice(&make_simple_tag("ALBUM", "Abbey Road"));
        let tags_elem = ebml_elem(EBML_ID_TAGS, &ebml_elem(EBML_ID_TAG, &track_tag));

        let mut att_file = Vec::new();
        att_file.extend_from_slice(&ebml_elem(EBML_ID_FILE_NAME, b"cover.jpg"));
        att_file.extend_from_slice(&ebml_elem(EBML_ID_FILE_MIME, b"image/jpeg"));
        att_file.extend_from_slice(&ebml_elem(EBML_ID_FILE_DATA, &jpeg_bytes));
        let attachments_elem = ebml_elem(EBML_ID_ATTACHMENTS, &ebml_elem(EBML_ID_ATTACHED_FILE, &att_file));

        // Build SeekHead with exact offsets relative to Segment data start (two-pass length)
        let build_seek_head = |tags_pos: u64, att_pos: u64| {
            let make_seek = |id: u32, pos: u64| {
                let mut s = Vec::new();
                s.extend_from_slice(&ebml_elem(EBML_ID_SEEK_ID, &id.to_be_bytes()));
                s.extend_from_slice(&ebml_elem(EBML_ID_SEEK_POSITION, &(pos as u32).to_be_bytes()));
                ebml_elem(EBML_ID_SEEK, &s)
            };
            let mut sh = Vec::new();
            sh.extend_from_slice(&make_seek(EBML_ID_TAGS, tags_pos));
            sh.extend_from_slice(&make_seek(EBML_ID_ATTACHMENTS, att_pos));
            ebml_elem(EBML_ID_SEEK_HEAD, &sh)
        };
        let sh_len = build_seek_head(0, 0).len() as u64;
        let tags_pos = sh_len + info_elem.len() as u64 + tracks_elem.len() as u64 + cluster_elem.len() as u64;
        let att_pos = tags_pos + tags_elem.len() as u64;
        let seek_head_elem = build_seek_head(tags_pos, att_pos);

        let mut seg_body = Vec::new();
        seg_body.extend_from_slice(&seek_head_elem);
        seg_body.extend_from_slice(&info_elem);
        seg_body.extend_from_slice(&tracks_elem);
        seg_body.extend_from_slice(&cluster_elem);
        seg_body.extend_from_slice(&tags_elem);
        seg_body.extend_from_slice(&attachments_elem);
        let seg_elem = ebml_elem(EBML_ID_SEGMENT, &seg_body);

        let mut mka = Vec::new();
        mka.extend_from_slice(&ebml_header);
        mka.extend_from_slice(&seg_elem);

        let mka_path = std::env::temp_dir().join(format!(
            "void-meta-atmos-{}.mka",
            std::process::id()
        ));
        fs::write(&mka_path, &mka).unwrap();
        let meta = probe_metadata(mka_path.to_str().unwrap(), HashMap::new()).unwrap();
        let _ = fs::remove_file(&mka_path);

        assert_eq!(meta.codec_badge, "DOLBY ATMOS HI-RES");
        assert_eq!(meta.sample_rate, 96_000);
        assert_eq!(meta.bit_depth, 24);
        assert_eq!(meta.channels, 8);
        assert_eq!(meta.title.as_deref(), Some("Come Together"));
        assert_eq!(meta.artist.as_deref(), Some("The Beatles"));
        assert_eq!(meta.album.as_deref(), Some("Abbey Road"));
        let dur = meta.duration_sec.expect("Matroska duration");
        assert!((dur - 259.5).abs() < 0.01, "unexpected duration {dur}");
        assert!(meta
            .cover_data_url
            .as_deref()
            .is_some_and(|u| u.starts_with("data:image/jpeg;base64,")));
        assert!(meta
            .cover_thumb_data_url
            .as_deref()
            .is_some_and(|u| u.starts_with("data:image/jpeg;base64,")));
    }

    #[test]
    fn parses_matroska_sampling_frequency_48k_and_96k() {
        let build_mka = |sr_bytes: &[u8], channels: u8| {
            let ebml_header = ebml_elem(EBML_ID_HEADER, &ebml_elem(0x4282, b"matroska"));
            // Secondary 44.1 kHz commentary track placed first to verify TrueHD track priority
            let mut sec_audio = Vec::new();
            sec_audio.extend_from_slice(&ebml_elem(EBML_ID_SAMPLING_FREQ, &44_100.0f32.to_be_bytes()));
            sec_audio.extend_from_slice(&ebml_elem(EBML_ID_CHANNELS, &[2u8]));
            let mut sec_track = Vec::new();
            sec_track.extend_from_slice(&ebml_elem(EBML_ID_CODEC_ID, b"A_AAC"));
            sec_track.extend_from_slice(&ebml_elem(EBML_ID_AUDIO, &sec_audio));

            let mut thd_audio = Vec::new();
            thd_audio.extend_from_slice(&ebml_elem(EBML_ID_SAMPLING_FREQ, sr_bytes));
            thd_audio.extend_from_slice(&ebml_elem(EBML_ID_CHANNELS, &[channels]));
            let mut thd_track = Vec::new();
            thd_track.extend_from_slice(&ebml_elem(EBML_ID_CODEC_ID, b"A_TRUEHD"));
            thd_track.extend_from_slice(&ebml_elem(EBML_ID_AUDIO, &thd_audio));

            let mut tracks_body = Vec::new();
            tracks_body.extend_from_slice(&ebml_elem(EBML_ID_TRACK_ENTRY, &sec_track));
            tracks_body.extend_from_slice(&ebml_elem(EBML_ID_TRACK_ENTRY, &thd_track));
            let seg = ebml_elem(EBML_ID_SEGMENT, &ebml_elem(EBML_ID_TRACKS, &tracks_body));

            let mut mka = Vec::new();
            mka.extend_from_slice(&ebml_header);
            mka.extend_from_slice(&seg);
            mka
        };

        // 48 kHz (4-byte f32) -> DOLBY ATMOS LOSSLESS
        let p48 = std::env::temp_dir().join(format!("void-mkv-48k-{}.mka", std::process::id()));
        fs::write(&p48, build_mka(&48_000.0f32.to_be_bytes(), 8)).unwrap();
        let m48 = probe_metadata(p48.to_str().unwrap(), HashMap::new()).unwrap();
        let _ = fs::remove_file(&p48);
        assert_eq!(m48.sample_rate, 48_000);
        assert_eq!(m48.channels, 8);
        assert_eq!(m48.codec_badge, "DOLBY ATMOS LOSSLESS");

        // 96 kHz (8-byte f64) -> DOLBY ATMOS HI-RES
        let p96 = std::env::temp_dir().join(format!("void-mkv-96k-{}.mka", std::process::id()));
        fs::write(&p96, build_mka(&96_000.0f64.to_be_bytes(), 8)).unwrap();
        let m96 = probe_metadata(p96.to_str().unwrap(), HashMap::new()).unwrap();
        let _ = fs::remove_file(&p96);
        assert_eq!(m96.sample_rate, 96_000);
        assert_eq!(m96.channels, 8);
        assert_eq!(m96.codec_badge, "DOLBY ATMOS HI-RES");
    }

    #[test]
    fn loads_same_folder_and_artwork_subfolder_cover_fallback() {
        let root = std::env::temp_dir().join(format!(
            "void-folder-cover-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artwork")).unwrap();

        let track = root.join("01 - Come Together.mka");
        fs::write(&track, b"dummy").unwrap();

        let make_jpeg = |rgb: [u8; 3]| {
            let img = image::RgbImage::from_pixel(4, 4, image::Rgb(rgb));
            let mut buf = Cursor::new(Vec::new());
            img.write_to(&mut buf, image::ImageFormat::Jpeg).unwrap();
            buf.into_inner()
        };

        let generic_cover = root.join("1969 - The Beatles - Abbey Road.jpg");
        let preferred_cover = root.join("cover.jpg");
        let artwork_cover = root.join("Artwork").join("front.jpg");
        fs::write(&generic_cover, make_jpeg([10, 20, 30])).unwrap();
        fs::write(&preferred_cover, make_jpeg([200, 100, 50])).unwrap();
        fs::write(&artwork_cover, make_jpeg([80, 180, 90])).unwrap();

        // 1. Prefers cover.jpg over generic image in the same folder
        assert_eq!(find_cover_image_in_dir(&root), Some(preferred_cover.clone()));
        let mut meta = TrackMetadata::default();
        maybe_load_folder_cover(Some(&track), &mut meta);
        assert!(meta
            .cover_data_url
            .as_deref()
            .is_some_and(|u| u.starts_with("data:image/jpeg;base64,")));

        // 2. Falls back to generic folder image when cover.jpg is absent
        fs::remove_file(&preferred_cover).unwrap();
        assert_eq!(find_cover_image_in_dir(&root), Some(generic_cover.clone()));

        // 3. Falls back to Artwork/ subfolder when parent folder has no images
        fs::remove_file(&generic_cover).unwrap();
        assert_eq!(find_cover_image_in_dir(&root), None);
        assert_eq!(find_cover_in_artwork_subdirs(&root), Some(artwork_cover));
        let mut meta_sub = TrackMetadata::default();
        maybe_load_folder_cover(Some(&track), &mut meta_sub);
        assert!(meta_sub
            .cover_data_url
            .as_deref()
            .is_some_and(|u| u.starts_with("data:image/jpeg;base64,")));

        // 4. Never overwrites existing embedded cover art
        let mut meta_embedded = TrackMetadata {
            cover_data_url: Some("data:image/jpeg;base64,EMBEDDED".to_string()),
            ..Default::default()
        };
        maybe_load_folder_cover(Some(&track), &mut meta_embedded);
        assert_eq!(
            meta_embedded.cover_data_url.as_deref(),
            Some("data:image/jpeg;base64,EMBEDDED")
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn ebml_elem(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let id_bytes = id.to_be_bytes();
        let first_nz = id_bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.extend_from_slice(&id_bytes[first_nz..]);
        let len = payload.len() as u64;
        if len < 0x7F {
            out.push((0x80 | len) as u8);
        } else if len < 0x3FFF {
            let v = 0x4000 | len;
            out.extend_from_slice(&(v as u16).to_be_bytes());
        } else {
            let v = 0x1000_0000 | len;
            out.extend_from_slice(&(v as u32).to_be_bytes());
        }
        out.extend_from_slice(payload);
        out
    }

    fn encode_syncsafe(v: u32) -> [u8; 4] {
        [
            ((v >> 21) & 0x7F) as u8,
            ((v >> 14) & 0x7F) as u8,
            ((v >> 7) & 0x7F) as u8,
            (v & 0x7F) as u8,
        ]
    }
}
