use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use symphonia::core::io::MediaSource;

/// Default sliding cache cap for ALAC/FLAC/Atmos streams (4 MiB).
pub(crate) const DEFAULT_STREAM_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Extended sliding cache cap for high-bitrate DSD256/DSD512 streams (16 MiB).
pub(crate) const DSD_STREAM_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Each HTTP Range fetch block size (256 KiB).
const RANGE_BLOCK_SIZE: usize = 256 * 1024;
const MAX_HTTP_RETRIES: usize = 3;

#[derive(Clone, Debug)]
pub(crate) struct StreamSpec {
    pub(crate) source: String,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) cache_limit_bytes: usize,
}

impl StreamSpec {
    pub(crate) fn is_remote(&self) -> bool {
        is_remote_source(&self.source)
    }
}

pub(crate) fn is_remote_source(source: &str) -> bool {
    let trimmed = source.trim();
    trimmed.starts_with("http://") || trimmed.starts_with("https://")
}

/// Normalizes and validates a local audio source path:
/// - Rejects `blob:` and `data:` URLs with actionable errors.
/// - Strips `file://` (and `file://localhost`) prefixes and percent-decodes `%20` / UTF-8.
/// - Rejects bare non-existent filenames (from `<input type="file">`) with a clear error.
/// - Rejects directories and 0-byte files.
pub(crate) fn normalize_local_source(raw: &str) -> io::Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Audio source path is empty.",
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("blob:") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot open browser 'blob:' URL in the native audio engine (WebView hides OS file paths from <input type=\"file\">). Use window.voidAudio.pickFiles() or drag-and-drop instead.",
        ));
    }
    if lower.starts_with("data:") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot open inline 'data:' URL in the native audio engine. Pass a real local file path or HTTP(S) stream URL.",
        ));
    }

    let candidate: PathBuf = if lower.starts_with("file://") {
        let without_scheme = &trimmed[7..];
        let without_host = if without_scheme
            .get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("localhost/"))
        {
            &without_scheme[9..]
        } else {
            without_scheme
        };
        let without_query = without_host.split(['?', '#']).next().unwrap_or(without_host);
        let decoded = percent_decode_utf8(without_query);
        #[cfg(target_os = "windows")]
        let decoded = {
            let bytes = decoded.as_bytes();
            if bytes.len() >= 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                decoded[1..].to_string()
            } else {
                decoded
            }
        };
        PathBuf::from(decoded)
    } else {
        let direct = PathBuf::from(trimmed);
        if direct.exists() {
            direct
        } else if trimmed.contains('%') {
            let decoded = PathBuf::from(percent_decode_utf8(trimmed));
            if decoded.exists() {
                decoded
            } else {
                direct
            }
        } else {
            direct
        }
    };

    // Activate any persisted macOS Security-Scoped Bookmark before stat/open
    // so tracks imported before Cmd + Q remain readable without os error 1.
    super::bookmarks::ensure_access_for_path(&candidate);

    if !candidate.exists() {
        let has_sep = trimmed.contains('/') || trimmed.contains('\\');
        if !has_sep && !lower.starts_with("file://") {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Local audio source '{trimmed}' is a bare filename without a directory path (WebView hides real OS paths from <input type=\"file\">). Use window.voidAudio.pickFiles() or drag-and-drop instead."
                ),
            ));
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Local audio file not found: {}", candidate.display()),
        ));
    }

    let meta = std::fs::metadata(&candidate)?;
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Audio source is a directory, not a file: {}", candidate.display()),
        ));
    }
    if meta.len() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Audio file is empty (0 bytes): {}", candidate.display()),
        ));
    }

    Ok(candidate)
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Shared buffer progress counter updated by the network/decode plane.
#[derive(Default)]
pub(crate) struct BufferMetrics {
    pub(crate) buffered_bytes: AtomicU64,
    pub(crate) total_bytes: AtomicU64,
}

/// Seekable, strictly RAM-bounded audio stream supporting local files and
/// HTTP Range Request streaming (including authenticated Google Drive URLs).
pub(crate) enum AudioStream {
    Local {
        file: File,
        len: u64,
        pos: u64,
    },
    Http(HttpRangeStream),
}

impl AudioStream {
    pub(crate) fn open(
        spec: &StreamSpec,
        metrics: Option<Arc<BufferMetrics>>,
    ) -> io::Result<Self> {
        if spec.is_remote() {
            let stream = HttpRangeStream::open(spec, metrics)?;
            Ok(Self::Http(stream))
        } else {
            let path = normalize_local_source(&spec.source)?;
            let file = File::open(&path)?;
            let len = file.metadata()?.len();
            if let Some(m) = metrics {
                m.total_bytes.store(len, Ordering::Relaxed);
                m.buffered_bytes.store(len, Ordering::Relaxed);
            }
            Ok(Self::Local { file, len, pos: 0 })
        }
    }

    pub(crate) fn len(&self) -> Option<u64> {
        match self {
            Self::Local { len, .. } => Some(*len),
            Self::Http(http) => http.total_len,
        }
    }

    pub(crate) fn position(&self) -> u64 {
        match self {
            Self::Local { pos, .. } => *pos,
            Self::Http(http) => http.pos,
        }
    }

    /// Reads an exact byte slice at `offset` without moving the main playback
    /// cursor (or restores it), ideal for zero-waste `.dsf` header/tail reads.
    pub(crate) fn read_range_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let saved = self.position();
        self.seek(SeekFrom::Start(offset))?;
        let mut total = 0;
        while total < buf.len() {
            match self.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = self.seek(SeekFrom::Start(saved));
                    return Err(e);
                }
            }
        }
        let _ = self.seek(SeekFrom::Start(saved));
        Ok(total)
    }
}

impl Read for AudioStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Local { file, pos, .. } => {
                let n = file.read(buf)?;
                *pos += n as u64;
                Ok(n)
            }
            Self::Http(http) => http.read(buf),
        }
    }
}

impl Seek for AudioStream {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Local { file, pos, .. } => {
                let next = file.seek(style)?;
                *pos = next;
                Ok(next)
            }
            Self::Http(http) => http.seek(style),
        }
    }
}

impl MediaSource for AudioStream {
    fn is_seekable(&self) -> bool {
        match self {
            Self::Local { .. } => true,
            Self::Http(http) => http.total_len.is_some(),
        }
    }

    fn byte_len(&self) -> Option<u64> {
        self.len()
    }
}

/// Strictly bounded LRU block cache over HTTP Range Requests (`Range: bytes=...`).
/// Never loads an entire file into RAM: evicts the oldest blocks once
/// `max_blocks` is reached (4 MiB default, 16 MiB max for DSD256).
pub(crate) struct HttpRangeStream {
    agent: ureq::Agent,
    url: String,
    headers: HashMap<String, String>,
    total_len: Option<u64>,
    pos: u64,
    block_size: usize,
    max_blocks: usize,
    blocks: HashMap<u64, Vec<u8>>,
    lru: VecDeque<u64>,
    metrics: Option<Arc<BufferMetrics>>,
}

impl HttpRangeStream {
    fn open(spec: &StreamSpec, metrics: Option<Arc<BufferMetrics>>) -> io::Result<Self> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(20))
            .build();

        let cap = spec
            .cache_limit_bytes
            .clamp(RANGE_BLOCK_SIZE * 2, DSD_STREAM_CACHE_BYTES);
        let max_blocks = (cap / RANGE_BLOCK_SIZE).max(2);

        let mut stream = Self {
            agent,
            url: spec.source.clone(),
            headers: spec.headers.clone(),
            total_len: None,
            pos: 0,
            block_size: RANGE_BLOCK_SIZE,
            max_blocks,
            blocks: HashMap::with_capacity(max_blocks),
            lru: VecDeque::with_capacity(max_blocks),
            metrics,
        };

        // Probe length + prime block 0 with a single ranged GET (avoids servers
        // that reject HEAD requests, such as signed Google Drive download URLs).
        stream.fetch_block(0)?;
        Ok(stream)
    }

    fn fetch_block(&mut self, block_idx: u64) -> io::Result<()> {
        if self.blocks.contains_key(&block_idx) {
            return Ok(());
        }

        let start = block_idx * self.block_size as u64;
        if let Some(total) = self.total_len {
            if start >= total {
                return Ok(());
            }
        }
        let mut end = start + self.block_size as u64 - 1;
        if let Some(total) = self.total_len {
            if total > 0 {
                end = end.min(total - 1);
            }
        }

        let range_value = format!("bytes={start}-{end}");
        let mut last_err: Option<io::Error> = None;

        for attempt in 0..MAX_HTTP_RETRIES {
            let mut req = self
                .agent
                .get(&self.url)
                .set("Range", &range_value)
                .set("Accept-Encoding", "identity");
            for (k, v) in &self.headers {
                req = req.set(k, v);
            }

            match req.call() {
                Ok(resp) => {
                    let status = resp.status();
                    if status == 206 {
                        if let Some(cr) = resp.header("Content-Range") {
                            if let Some(total) = parse_content_range_total(cr) {
                                self.total_len = Some(total);
                                if let Some(m) = &self.metrics {
                                    m.total_bytes.store(total, Ordering::Relaxed);
                                }
                            }
                        }
                    } else if status == 200 {
                        if let Some(cl) = resp
                            .header("Content-Length")
                            .and_then(|v| v.parse::<u64>().ok())
                        {
                            self.total_len = Some(cl);
                            if let Some(m) = &self.metrics {
                                m.total_bytes.store(cl, Ordering::Relaxed);
                            }
                        }
                    }

                    let mut reader = resp.into_reader().take(self.block_size as u64);
                    let mut data = Vec::with_capacity(self.block_size);
                    reader.read_to_end(&mut data)?;

                    self.insert_block(block_idx, data);
                    return Ok(());
                }
                Err(ureq::Error::Status(416, _)) => {
                    // Requested range past EOF.
                    return Ok(());
                }
                Err(err) => {
                    last_err = Some(io::Error::other(format!("HTTP Range fetch failed: {err}")));
                    if attempt + 1 < MAX_HTTP_RETRIES {
                        std::thread::sleep(Duration::from_millis(150 * (attempt as u64 + 1)));
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| io::Error::other("HTTP Range fetch failed")))
    }

    fn insert_block(&mut self, block_idx: u64, data: Vec<u8>) {
        while self.blocks.len() >= self.max_blocks {
            if let Some(oldest) = self.lru.pop_front() {
                self.blocks.remove(&oldest);
            } else {
                break;
            }
        }
        let end_byte = block_idx * self.block_size as u64 + data.len() as u64;
        self.blocks.insert(block_idx, data);
        self.lru.push_back(block_idx);
        if let Some(m) = &self.metrics {
            m.buffered_bytes.store(end_byte, Ordering::Relaxed);
        }
    }
}

impl Read for HttpRangeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(total) = self.total_len {
            if self.pos >= total {
                return Ok(0);
            }
        }

        let block_idx = self.pos / self.block_size as u64;
        let offset_in_block = (self.pos % self.block_size as u64) as usize;
        self.fetch_block(block_idx)?;

        let Some(block) = self.blocks.get(&block_idx) else {
            return Ok(0);
        };
        if offset_in_block >= block.len() {
            return Ok(0);
        }

        let available = block.len() - offset_in_block;
        let to_copy = available.min(buf.len());
        buf[..to_copy].copy_from_slice(&block[offset_in_block..offset_in_block + to_copy]);
        self.pos += to_copy as u64;
        Ok(to_copy)
    }
}

impl Seek for HttpRangeStream {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
            SeekFrom::End(delta) => {
                let total = self.total_len.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Cannot seek from end on unknown-length HTTP stream",
                    )
                })?;
                total as i128 + delta as i128
            }
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid seek to negative position",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_str) = header.rsplit_once('/')?;
    if total_str.trim() == "*" {
        return None;
    }
    total_str.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_content_range_total() {
        assert_eq!(
            parse_content_range_total("bytes 0-262143/901234567"),
            Some(901_234_567)
        );
        assert_eq!(parse_content_range_total("bytes 0-100/*"), None);
    }

    #[test]
    fn normalizes_file_urls_and_rejects_blob_or_bare_filenames() {
        let dir = std::env::temp_dir().join("void_stream_path_test");
        let _ = std::fs::create_dir_all(&dir);
        let song = dir.join("01 Café Track.flac");
        std::fs::write(&song, b"fLaC0000").unwrap();
        let empty = dir.join("empty.flac");
        std::fs::write(&empty, b"").unwrap();

        let file_url = format!(
            "file://{}/01%20Caf%C3%A9%20Track.flac",
            dir.to_string_lossy()
        );
        let resolved = normalize_local_source(&file_url).expect("file:// URL should resolve");
        assert_eq!(resolved, song);

        let blob_err = normalize_local_source("blob:null/1234").unwrap_err();
        assert_eq!(blob_err.kind(), io::ErrorKind::InvalidInput);
        assert!(blob_err.to_string().contains("pickFiles"));

        let bare_err = normalize_local_source("01 Track.flac").unwrap_err();
        assert_eq!(bare_err.kind(), io::ErrorKind::NotFound);
        assert!(bare_err.to_string().contains("bare filename"));

        let empty_err = normalize_local_source(&empty.to_string_lossy()).unwrap_err();
        assert_eq!(empty_err.kind(), io::ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
