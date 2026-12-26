use super::{
    decoder::{
        detect_atmos, fixup_codec_params, parse_truehd_sample_rate, resolved_bit_depth,
        AtmosContainerKind,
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
    "mp3", "mp4", "aac", "ogg", "opus", "alac",
];

const MAX_SCAN_DEPTH: usize = 16;
const MAX_SCAN_FILES: usize = 20_000;
const MAX_SIDECAR_LYRICS_BYTES: u64 = 512 * 1024;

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
        return Ok(meta);
    }

    // 2. Check Dolby Atmos (E-AC-3 JOC or Lossless TrueHD/MLP in raw, MP4, or Matroska)
    let atmos_kind = detect_atmos(&mut stream, &lower)?;
    let truehd_sr = if atmos_kind == Some(AtmosContainerKind::TrueHd) {
        let mut thd_head = [0u8; 16];
        stream
            .read_range_at(0, &mut thd_head)
            .ok()
            .and_then(|n| parse_truehd_sample_rate(&thd_head[..n]))
    } else {
        None
    };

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

    let mut meta = TrackMetadata {
        codec_badge: match atmos_kind {
            Some(AtmosContainerKind::TrueHd) => "DOLBY ATMOS LOSSLESS".to_string(),
            Some(AtmosContainerKind::Eac3) => "DOLBY ATMOS".to_string(),
            None => "AUDIO".to_string(),
        },
        sample_rate: match atmos_kind {
            Some(AtmosContainerKind::TrueHd) => truehd_sr.unwrap_or(48_000),
            Some(AtmosContainerKind::Eac3) => 48_000,
            None => 44_100,
        },
        bit_depth: if atmos_kind.is_some() { 24 } else { 16 },
        channels: 2,
        ..Default::default()
    };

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
            if let Some(sr) = p.sample_rate.filter(|&sr| sr >= 8_000) {
                meta.sample_rate = sr;
            }
            if atmos_kind.is_none() {
                meta.bit_depth = resolved_bit_depth(&p);
            }
            if let Some(ch) = alac_cfg
                .map(|c| c.channels as u16)
                .or_else(|| p.channels.map(|c| c.count() as u16))
            {
                meta.channels = ch;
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

    maybe_load_sidecar_lyrics(local_path.as_deref(), &mut meta);
    Ok(meta)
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
/// audio file paths, filtering out OS junk (`.DS_Store`, `Icon\r`, `.m3u`, etc.),
/// non-audio extensions, symlinks, and 0-byte files.
pub(crate) fn collect_audio_paths<P: AsRef<Path>>(inputs: &[P]) -> Vec<String> {
    let mut collected = BTreeSet::new();
    for raw in inputs {
        collect_entry(raw.as_ref(), 0, &mut collected);
        if collected.len() >= MAX_SCAN_FILES {
            break;
        }
    }
    collected.into_iter().collect()
}

fn collect_entry(path: &Path, depth: usize, out: &mut BTreeSet<String>) {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_SCAN_FILES {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        children.sort();
        for child in children {
            collect_entry(&child, depth + 1, out);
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

        let valid_files = [
            root.join("01.dsf"),
            root.join("02.ec3"),
            nested.join("03.flac"),
            nested.join("04.m4a"),
            nested.join("05.aiff"),
            nested.join("06.ogg"),
        ];
        for path in &valid_files {
            fs::write(path, b"audio-bytes").unwrap();
        }

        // Empty audio file & OS junk / non-audio files must be skipped.
        fs::write(root.join("empty.flac"), b"").unwrap();
        fs::write(root.join(".DS_Store"), b"junk").unwrap();
        fs::write(root.join("Icon\r"), b"junk").unwrap();
        fs::write(nested.join("._03.flac"), b"junk").unwrap();
        fs::write(nested.join("playlist.m3u"), b"#EXTM3U").unwrap();
        fs::write(nested.join("readme.txt"), b"notes").unwrap();

        let collected = collect_audio_paths(&[root.clone(), valid_files[0].clone()]);
        assert_eq!(collected.len(), valid_files.len());
        assert!(collected.iter().any(|p| p.ends_with("01.dsf")));
        assert!(collected.iter().any(|p| p.ends_with("02.ec3")));
        assert!(collected.iter().any(|p| p.ends_with("03.flac")));
        assert!(collected.iter().any(|p| p.ends_with("04.m4a")));
        assert!(collected.iter().any(|p| p.ends_with("05.aiff")));
        assert!(collected.iter().any(|p| p.ends_with("06.ogg")));
        assert!(!collected.iter().any(|p| p.ends_with("empty.flac")));
        assert!(!collected.iter().any(|p| p.contains(".DS_Store")));
        assert!(!collected.iter().any(|p| p.contains("._03.flac")));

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

        // 2. Raw 96 kHz Dolby TrueHD Atmos (.thd)
        let thd_bytes = [0x00, 0x10, 0x00, 0x00, 0xF8, 0x72, 0x6F, 0xBA, 0x10, 0x00, 0x00, 0x00];
        let thd_path = std::env::temp_dir().join(format!(
            "void-meta-truehd-{}.thd",
            std::process::id()
        ));
        fs::write(&thd_path, &thd_bytes).unwrap();
        let thd_meta = probe_metadata(thd_path.to_str().unwrap(), HashMap::new()).unwrap();
        assert_eq!(thd_meta.codec_badge, "DOLBY ATMOS LOSSLESS");
        assert_eq!(thd_meta.sample_rate, 96_000);
        assert_eq!(thd_meta.bit_depth, 24);
        let _ = fs::remove_file(&thd_path);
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
