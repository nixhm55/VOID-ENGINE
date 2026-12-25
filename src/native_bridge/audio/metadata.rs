use super::{
    decoder::detect_eac3_atmos,
    dsd::{probe_dsd, read_dsf_id3v2_tail},
    stream::{AudioStream, StreamSpec, DEFAULT_STREAM_CACHE_BYTES},
};
use image::imageops::FilterType;
use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    io::{self, Cursor, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use symphonia::core::{
    codecs::{CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL},
    formats::FormatOptions,
    io::MediaSourceStream,
    meta::{MetadataOptions, StandardTagKey},
    probe::Hint,
};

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
    pub(crate) cover_thumb_data_url: Option<String>,
    pub(crate) cover_large_path: Option<String>,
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
    let spec = StreamSpec {
        source: source.to_string(),
        headers,
        cache_limit_bytes: DEFAULT_STREAM_CACHE_BYTES,
    };
    let mut stream = AudioStream::open(&spec, None)?;
    let lower = source.to_ascii_lowercase();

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
        return Ok(meta);
    }

    // 2. Check E-AC-3 JOC / Dolby Atmos
    let is_atmos = detect_eac3_atmos(&mut stream, &lower)?;

    // 3. Probe container tags via Symphonia (works for ALAC, FLAC, MP4/Atmos, WAV, MP3)
    stream.seek(SeekFrom::Start(0))?;
    let mss = MediaSourceStream::new(Box::new(stream), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = source
        .split(['?', '#'])
        .next()
        .and_then(|s| s.rsplit_once('.').map(|(_, e)| e))
    {
        hint.with_extension(ext);
    }

    let mut meta = TrackMetadata {
        codec_badge: if is_atmos {
            "DOLBY ATMOS".to_string()
        } else {
            "AUDIO".to_string()
        },
        sample_rate: if is_atmos { 48_000 } else { 44_100 },
        bit_depth: if is_atmos { 24 } else { 16 },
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
            let p = &track.codec_params;
            if let Some(sr) = p.sample_rate {
                meta.sample_rate = sr;
            }
            if let Some(bits) = p.bits_per_sample {
                meta.bit_depth = bits as u16;
            }
            if let Some(ch) = p.channels {
                meta.channels = ch.count() as u16;
            }
            if let Some(frames) = p.n_frames {
                if meta.sample_rate > 0 {
                    let secs = frames as f64 / meta.sample_rate as f64;
                    if secs.is_finite() && secs > 0.0 && secs < 86_400.0 {
                        meta.duration_sec = Some(secs);
                    }
                }
            }
            if !is_atmos {
                meta.codec_badge = match p.codec {
                    CODEC_TYPE_ALAC => "ALAC",
                    CODEC_TYPE_FLAC => "FLAC",
                    CODEC_TYPE_AAC => "AAC",
                    CODEC_TYPE_MP3 => "MP3",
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

    Ok(meta)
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

    if meta.cover_thumb_data_url.is_none() {
        if let Some(visual) = rev.visuals().first() {
            if let Some((thumb_url, large_path)) = cache_downscaled_cover(&visual.data) {
                meta.cover_thumb_data_url = Some(thumb_url);
                meta.cover_large_path = Some(large_path);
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
        pos += 10;
        if frame_size == 0 || pos + frame_size > end {
            break;
        }
        let body = &bytes[pos..pos + frame_size];
        pos += frame_size;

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
            b"APIC" if meta.cover_thumb_data_url.is_none() => {
                if let Some(img_bytes) = extract_id3_apic(body) {
                    if let Some((thumb_url, large_path)) = cache_downscaled_cover(img_bytes) {
                        meta.cover_thumb_data_url = Some(thumb_url);
                        meta.cover_large_path = Some(large_path);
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

/// Downscales embedded cover art to 320×320 (inline thumbnail data URL) and
/// 800×800 (Now Playing cached JPEG on disk) so the WebView never holds 6.6 MiB
/// 4K bitmaps in RAM.
fn cache_downscaled_cover(raw_bytes: &[u8]) -> Option<(String, String)> {
    let hash = fnv1a_64(raw_bytes);
    let cache_dir = cover_cache_dir();
    let _ = fs::create_dir_all(&cache_dir);
    let thumb_path = cache_dir.join(format!("{hash:016x}_320.jpg"));
    let large_path = cache_dir.join(format!("{hash:016x}_800.jpg"));

    let thumb_bytes = if thumb_path.is_file() && large_path.is_file() {
        fs::read(&thumb_path).ok()?
    } else {
        let img = image::load_from_memory(raw_bytes).ok()?;
        let large = if img.width() > 800 || img.height() > 800 {
            img.resize(800, 800, FilterType::Triangle)
        } else {
            img.clone()
        };
        let thumb = if large.width() > 320 || large.height() > 320 {
            large.resize(320, 320, FilterType::Triangle)
        } else {
            large.clone()
        };

        let mut large_buf = Cursor::new(Vec::new());
        large
            .to_rgb8()
            .write_to(&mut large_buf, image::ImageFormat::Jpeg)
            .ok()?;
        let _ = fs::write(&large_path, large_buf.get_ref());

        let mut thumb_buf = Cursor::new(Vec::new());
        thumb
            .to_rgb8()
            .write_to(&mut thumb_buf, image::ImageFormat::Jpeg)
            .ok()?;
        let _ = fs::write(&thumb_path, thumb_buf.get_ref());
        thumb_buf.into_inner()
    };

    let b64 = encode_base64(&thumb_bytes);
    Some((
        format!("data:image/jpeg;base64,{b64}"),
        large_path.to_string_lossy().into_owned(),
    ))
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

    fn encode_syncsafe(v: u32) -> [u8; 4] {
        [
            ((v >> 21) & 0x7F) as u8,
            ((v >> 14) & 0x7F) as u8,
            ((v >> 7) & 0x7F) as u8,
            (v & 0x7F) as u8,
        ]
    }
}
