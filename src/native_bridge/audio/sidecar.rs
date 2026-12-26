use std::{
    env,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

/// Auto-terminate idle `cavern-sidecar` after 4 minutes of Atmos inactivity
/// so memory & CPU drop back to 0 when Atmos is not actively used.
const IDLE_SLEEP_TIMEOUT: Duration = Duration::from_secs(240);
/// Generous timeout for `truehdd decode` on large Blu-ray TrueHD Atmos `.mka` files.
const TRUEHD_DECODE_TIMEOUT_SECS: &str = "90";
const MAX_SPAWN_RETRIES: usize = 2;

const CMD_OPEN_PATH: u8 = 0x01;
const CMD_OPEN_CHUNK_START: u8 = 0x02;
const CMD_OPEN_CHUNK_DATA: u8 = 0x03;
const CMD_OPEN_CHUNK_END: u8 = 0x04;
const CMD_SEEK: u8 = 0x05;
const CMD_SET_MODE: u8 = 0x06;
const CMD_READ_FRAMES: u8 = 0x07;
const CMD_STOP: u8 = 0x08;
const CMD_PING: u8 = 0x09;
const CMD_SHUTDOWN: u8 = 0x0A;

const RESP_METADATA: u8 = 0x81;
const RESP_PCM: u8 = 0x82;
const RESP_EOF: u8 = 0x83;
const RESP_ERROR: u8 = 0x84;
const RESP_PONG: u8 = 0x85;
const RESP_OK: u8 = 0x86;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AtmosRenderMode {
    Binaural = 0,
    Speaker = 1,
    Stereo = 2,
    Layout714 = 3,
}

impl AtmosRenderMode {
    pub(crate) fn from_str(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "speaker" | "speakers" => Self::Speaker,
            "stereo" | "downmix" => Self::Stereo,
            "7.1.4" | "layout714" => Self::Layout714,
            _ => Self::Binaural,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Binaural => "binaural",
            Self::Speaker => "speaker",
            Self::Stereo => "stereo",
            Self::Layout714 => "7.1.4",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AtmosMetadata {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) has_objects: bool,
    pub(crate) object_count: u16,
    pub(crate) total_samples: i64,
}

struct LiveProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl LiveProcess {
    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut hdr = [0u8; 5];
        hdr[0] = opcode;
        hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        self.stdin.write_all(&hdr)?;
        if !payload.is_empty() {
            self.stdin.write_all(payload)?;
        }
        self.stdin.flush()
    }

    fn recv_frame(&mut self) -> io::Result<(u8, Vec<u8>)> {
        let mut hdr = [0u8; 5];
        self.stdout.read_exact(&mut hdr)?;
        let opcode = hdr[0];
        let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Sidecar frame too large: {len} bytes"),
            ));
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.stdout.read_exact(&mut payload)?;
        }
        Ok((opcode, payload))
    }

    fn kill_and_reap(mut self) {
        let _ = self.send_frame(CMD_SHUTDOWN, &[]);
        // Give the sidecar a brief moment to exit cleanly, then force-kill + reap.
        for _ in 0..10 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct SupervisorState {
    proc: Option<LiveProcess>,
    last_activity: Instant,
    mode: AtmosRenderMode,
    lfe_gain: f32,
    dialnorm_gain: f32,
    active_stream: bool,
    reaper_started: bool,
}

impl Default for SupervisorState {
    fn default() -> Self {
        Self {
            proc: None,
            last_activity: Instant::now(),
            mode: AtmosRenderMode::Layout714,
            lfe_gain: 1.0,
            dialnorm_gain: 1.0,
            active_stream: false,
            reaper_started: false,
        }
    }
}

/// Runtime opt-in gate controlled by `void.json` (`"dolby_atmos": true`).
/// Defaults to `false` so non-Atmos `max` builds never probe or spawn `cavern-sidecar`.
static DOLBY_ATMOS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Global lazy-spawn + 4-minute auto-sleep supervisor for `cavern-sidecar`.
pub(crate) struct CavernSupervisor {
    state: Arc<Mutex<SupervisorState>>,
}

static GLOBAL_SUPERVISOR: OnceLock<CavernSupervisor> = OnceLock::new();

impl CavernSupervisor {
    pub(crate) fn global() -> &'static Self {
        GLOBAL_SUPERVISOR.get_or_init(|| Self {
            state: Arc::new(Mutex::new(SupervisorState::default())),
        })
    }

    pub(crate) fn set_enabled(enabled: bool) {
        DOLBY_ATMOS_ENABLED.store(enabled, Ordering::SeqCst);
    }

    pub(crate) fn is_enabled() -> bool {
        DOLBY_ATMOS_ENABLED.load(Ordering::SeqCst)
    }

    /// True only when `void.json` opted into `dolby_atmos: true` AND the
    /// `cavern` sidecar binary is present.
    pub(crate) fn is_supported() -> bool {
        Self::is_enabled() && Self::resolve_binary_path().is_some()
    }

    /// Resolves the platform-specific `cavern` sidecar binary adjacent to the
    /// running VOID executable (or via `VOID_CAVERN_SIDECAR` override for tests).
    /// Returns `None` immediately when `dolby_atmos` is disabled in `void.json`.
    pub(crate) fn resolve_binary_path() -> Option<PathBuf> {
        if !Self::is_enabled() {
            return None;
        }
        if let Ok(override_path) = env::var("VOID_CAVERN_SIDECAR") {
            let p = PathBuf::from(override_path);
            if p.is_file() {
                return Some(p);
            }
        }

        let target_name = sidecar_binary_name();
        let exe = env::current_exe().ok()?;
        let exe_dir = exe.parent()?;

        let candidates = [
            exe_dir.join(target_name),
            exe_dir.join("cavern-sidecar"),
            exe_dir.join("cavern-sidecar.exe"),
            exe_dir.join("../Helpers").join(target_name),
            exe_dir.join("../Resources").join(target_name),
        ];

        candidates.into_iter().find(|p| p.is_file())
    }

    /// Resolves the bundled `truehdd` binary next to the `cavern` sidecar binary
    /// or next to the main `void` executable FIRST (checking target-triple and
    /// plain names). Honors `VOID_TRUEHDD_BIN` override when set.
    pub(crate) fn resolve_truehdd_binary_path(cavern_bin: &Path) -> Option<PathBuf> {
        if let Ok(override_path) = env::var("VOID_TRUEHDD_BIN") {
            let p = PathBuf::from(override_path);
            if p.is_file() {
                return Some(p);
            }
        }

        let mut search_dirs = Vec::new();
        if let Some(cavern_dir) = cavern_bin.parent() {
            search_dirs.push(cavern_dir.to_path_buf());
            search_dirs.push(cavern_dir.join("../Helpers"));
            search_dirs.push(cavern_dir.join("../Resources"));
        }
        if let Ok(exe) = env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                search_dirs.push(exe_dir.to_path_buf());
                search_dirs.push(exe_dir.join("../Helpers"));
                search_dirs.push(exe_dir.join("../Resources"));
            }
        }

        let names = truehdd_candidate_names();
        resolve_binary_in_dirs(&search_dirs, &names)
    }

    pub(crate) fn set_mode(
        &self,
        mode: AtmosRenderMode,
        lfe_gain: f32,
        dialnorm_gain: f32,
    ) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        st.mode = mode;
        st.lfe_gain = lfe_gain;
        st.dialnorm_gain = dialnorm_gain;
        st.last_activity = Instant::now();
        if let Some(proc) = st.proc.as_mut() {
            send_mode_frame(proc, mode, lfe_gain, dialnorm_gain)?;
        }
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn open_path(&self, path: &str) -> io::Result<AtmosMetadata> {
        let (mode, lfe, dial) = {
            let st = self.state.lock().unwrap();
            (st.mode, st.lfe_gain, st.dialnorm_gain)
        };
        self.open_path_with_mode(path, mode, lfe, dial)
    }

    /// Atomically configures `CMD_SET_MODE` and opens `path` under a single
    /// supervisor lock so 12-channel `Layout714` can never race or drop back to
    /// 2-channel `Binaural` between calls.
    pub(crate) fn open_path_with_mode(
        &self,
        path: &str,
        mode: AtmosRenderMode,
        lfe_gain: f32,
        dialnorm_gain: f32,
    ) -> io::Result<AtmosMetadata> {
        let mut last_err = None;
        for _ in 0..=MAX_SPAWN_RETRIES {
            let mut st = self.state.lock().unwrap();
            st.mode = mode;
            st.lfe_gain = lfe_gain;
            st.dialnorm_gain = dialnorm_gain;
            ensure_spawned(&mut st, &self.state)?;
            st.last_activity = Instant::now();
            let proc = st.proc.as_mut().unwrap();
            if let Err(err) = send_mode_frame(proc, mode, lfe_gain, dialnorm_gain) {
                last_err = Some(err);
                if let Some(dead) = st.proc.take() {
                    dead.kill_and_reap();
                }
                continue;
            }
            match proc
                .send_frame(CMD_OPEN_PATH, path.as_bytes())
                .and_then(|_| proc.recv_frame())
            {
                Ok((RESP_METADATA, payload)) => {
                    st.last_activity = Instant::now();
                    st.active_stream = true;
                    return parse_metadata(&payload);
                }
                Ok((RESP_ERROR, msg)) => {
                    return Err(io::Error::other(
                        String::from_utf8_lossy(&msg).into_owned(),
                    ));
                }
                Ok((other, _)) => {
                    last_err = Some(io::Error::other(format!(
                        "Unexpected sidecar response 0x{other:02X}"
                    )));
                    if let Some(dead) = st.proc.take() {
                        dead.kill_and_reap();
                    }
                }
                Err(err) => {
                    last_err = Some(err);
                    if let Some(dead) = st.proc.take() {
                        dead.kill_and_reap();
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("Could not open Atmos stream in sidecar")))
    }

    pub(crate) fn open_stream_chunks_with_mode<R: Read>(
        &self,
        reader: &mut R,
        expected_len: i64,
        mode: AtmosRenderMode,
        lfe_gain: f32,
        dialnorm_gain: f32,
    ) -> io::Result<AtmosMetadata> {
        let mut st = self.state.lock().unwrap();
        st.mode = mode;
        st.lfe_gain = lfe_gain;
        st.dialnorm_gain = dialnorm_gain;
        ensure_spawned(&mut st, &self.state)?;
        st.last_activity = Instant::now();
        let proc = st.proc.as_mut().unwrap();
        send_mode_frame(proc, mode, lfe_gain, dialnorm_gain)?;

        proc.send_frame(CMD_OPEN_CHUNK_START, &expected_len.to_le_bytes())?;
        expect_ok(proc)?;

        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            proc.send_frame(CMD_OPEN_CHUNK_DATA, &buf[..n])?;
            expect_ok(proc)?;
        }

        proc.send_frame(CMD_OPEN_CHUNK_END, &[])?;
        match proc.recv_frame()? {
            (RESP_METADATA, payload) => {
                st.last_activity = Instant::now();
                st.active_stream = true;
                parse_metadata(&payload)
            }
            (RESP_ERROR, msg) => Err(io::Error::other(
                String::from_utf8_lossy(&msg).into_owned(),
            )),
            (other, _) => Err(io::Error::other(format!(
                "Unexpected sidecar response 0x{other:02X}"
            ))),
        }
    }

    pub(crate) fn read_pcm_frames(&self, max_frames: u32, out: &mut Vec<f32>) -> io::Result<bool> {
        self.read_pcm_frames_channels(max_frames, 2, true, out)
    }

    pub(crate) fn read_pcm_frames_channels(
        &self,
        max_frames: u32,
        channels: usize,
        clamp_unit: bool,
        out: &mut Vec<f32>,
    ) -> io::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.last_activity = Instant::now();
        let Some(proc) = st.proc.as_mut() else {
            return Ok(false);
        };
        proc.send_frame(CMD_READ_FRAMES, &max_frames.to_le_bytes())?;
        match proc.recv_frame()? {
            (RESP_PCM, bytes) => {
                decode_pcm_payload_channels(&bytes, channels, clamp_unit, out)?;
                Ok(true)
            }
            (RESP_EOF, _) => {
                st.active_stream = false;
                out.clear();
                Ok(false)
            }
            (RESP_ERROR, msg) => {
                st.active_stream = false;
                Err(io::Error::other(
                    String::from_utf8_lossy(&msg).into_owned(),
                ))
            }
            (other, _) => Err(io::Error::other(format!(
                "Unexpected sidecar frame 0x{other:02X}"
            ))),
        }
    }

    pub(crate) fn seek(&self, sample_pos: i64) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        st.last_activity = Instant::now();
        let Some(proc) = st.proc.as_mut() else {
            return Ok(());
        };
        proc.send_frame(CMD_SEEK, &sample_pos.to_le_bytes())?;
        expect_ok(proc)
    }

    pub(crate) fn stop_stream(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.active_stream = false;
            st.last_activity = Instant::now();
            if let Some(proc) = st.proc.as_mut() {
                if proc.send_frame(CMD_STOP, &[]).is_err() || expect_ok(proc).is_err() {
                    if let Some(dead) = st.proc.take() {
                        dead.kill_and_reap();
                    }
                }
            }
        }
    }

    /// Immediately shuts down and reaps any running `cavern-sidecar` child.
    pub(crate) fn shutdown(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.active_stream = false;
            if let Some(proc) = st.proc.take() {
                proc.kill_and_reap();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.state.lock().map(|s| s.proc.is_some()).unwrap_or(false)
    }
}

impl Drop for CavernSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Serialized, latest-wins background preloader for Blu-ray TrueHD Atmos
/// (`.mka`, `.mkv`, `.thd`, `.mlp`). Invokes `cavern --preload <path>` on a
/// dedicated low-priority thread so it never blocks or contends with active
/// playback on the main `CavernSupervisor` stdio pipe.
pub(crate) fn preload_truehd_background(source: &str) -> bool {
    if !CavernSupervisor::is_supported() {
        return false;
    }
    let trimmed = source.trim();
    if trimmed.is_empty() || super::stream::is_remote_source(trimmed) {
        return false;
    }
    let Ok(normalized) = super::stream::normalize_local_source(trimmed) else {
        return false;
    };
    if !normalized.is_file() {
        return false;
    }
    let lower = normalized.to_string_lossy().to_ascii_lowercase();
    let is_truehd_candidate = lower.ends_with(".mka")
        || lower.ends_with(".mkv")
        || lower.ends_with(".thd")
        || lower.ends_with(".mlp");
    if !is_truehd_candidate {
        return false;
    }

    struct PreloadSlot {
        pending: Mutex<Option<PathBuf>>,
        worker_running: AtomicBool,
    }

    static PRELOAD_SLOT: OnceLock<PreloadSlot> = OnceLock::new();
    let slot = PRELOAD_SLOT.get_or_init(|| PreloadSlot {
        pending: Mutex::new(None),
        worker_running: AtomicBool::new(false),
    });

    if let Ok(mut guard) = slot.pending.lock() {
        *guard = Some(normalized);
    } else {
        return false;
    }

    if slot
        .worker_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let spawn_res = std::thread::Builder::new()
            .name("void-truehd-preload".into())
            .spawn(move || loop {
                let next_path = slot.pending.lock().ok().and_then(|mut g| g.take());
                let Some(path) = next_path else {
                    slot.worker_running.store(false, Ordering::Release);
                    // Double-check in case a new request arrived right before clearing the flag.
                    let has_more = slot.pending.lock().ok().is_some_and(|g| g.is_some());
                    if has_more
                        && slot
                            .worker_running
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                    {
                        continue;
                    }
                    break;
                };
                run_truehd_preload_once(&path);
            });
        if spawn_res.is_err() {
            slot.worker_running.store(false, Ordering::Release);
            return false;
        }
    }

    true
}

fn run_truehd_preload_once(path: &Path) {
    let Some(bin) = CavernSupervisor::resolve_binary_path() else {
        return;
    };
    let mut cmd = Command::new(&bin);
    cmd.arg("--preload")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("DOTNET_gcServer", "0")
        .env("DOTNET_GCHeapHardLimit", "0x8000000");

    if env::var_os("VOID_TRUEHD_TIMEOUT_SECS").is_none() {
        cmd.env("VOID_TRUEHD_TIMEOUT_SECS", TRUEHD_DECODE_TIMEOUT_SECS);
    }
    if env::var_os("VOID_TRUEHD_CACHE_DIR").is_none() {
        cmd.env("VOID_TRUEHD_CACHE_DIR", super::storage::truehd_cache_dir());
    }
    if let Some(bundled_truehdd) = CavernSupervisor::resolve_truehdd_binary_path(&bin) {
        cmd.env("VOID_TRUEHDD_BIN", &bundled_truehdd);
    }
    if let Some(home) = env::var_os("HOME") {
        cmd.env("HOME", &home);
    }
    if let Some(enriched_path) = build_sidecar_path_env(bin.parent()) {
        cmd.env("PATH", enriched_path);
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }

    let _ = cmd.status();
}

fn ensure_spawned(
    st: &mut SupervisorState,
    shared: &Arc<Mutex<SupervisorState>>,
) -> io::Result<()> {
    if !CavernSupervisor::is_enabled() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Dolby Atmos decoding is disabled in this build (void.json dolby_atmos is false). Rebuild with the Max profile and the Dolby Atmos option enabled.",
        ));
    }

    if let Some(proc) = st.proc.as_mut() {
        if proc.child.try_wait()?.is_none() {
            return Ok(());
        }
        if let Some(dead) = st.proc.take() {
            dead.kill_and_reap();
        }
    }

    let bin = CavernSupervisor::resolve_binary_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Dolby Atmos sidecar binary (cavern) was not found beside the application executable.",
        )
    })?;

    let mut cmd = Command::new(&bin);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Low-RAM .NET GC guardrails (128 MiB headroom for 16-object 24-bit DAMF).
        .env("DOTNET_gcServer", "0")
        .env("DOTNET_GCHeapHardLimit", "0x8000000");

    if env::var_os("VOID_TRUEHD_TIMEOUT_SECS").is_none() {
        cmd.env("VOID_TRUEHD_TIMEOUT_SECS", TRUEHD_DECODE_TIMEOUT_SECS);
    }
    if env::var_os("VOID_TRUEHD_CACHE_DIR").is_none() {
        cmd.env("VOID_TRUEHD_CACHE_DIR", super::storage::truehd_cache_dir());
    }
    if let Some(bundled_truehdd) = CavernSupervisor::resolve_truehdd_binary_path(&bin) {
        cmd.env("VOID_TRUEHDD_BIN", &bundled_truehdd);
    }
    if let Some(home) = env::var_os("HOME") {
        cmd.env("HOME", &home);
    }
    if let Some(enriched_path) = build_sidecar_path_env(bin.parent()) {
        cmd.env("PATH", enriched_path);
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Failed to open sidecar stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Failed to open sidecar stdout"))?;
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("void-cavern-stderr".into())
            .spawn(move || {
                use std::io::BufRead;
                let reader = io::BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if !line.trim().is_empty() {
                        eprintln!("{line}");
                    }
                }
            });
    }

    let mut live = LiveProcess {
        child,
        stdin,
        stdout,
    };

    // Handshake PING + push current spatial mode.
    live.send_frame(CMD_PING, &[])?;
    let (op, _) = live.recv_frame()?;
    if op != RESP_PONG {
        live.kill_and_reap();
        return Err(io::Error::other("Sidecar failed PING handshake"));
    }
    send_mode_frame(&mut live, st.mode, st.lfe_gain, st.dialnorm_gain)?;

    st.proc = Some(live);
    st.last_activity = Instant::now();

    if !st.reaper_started {
        st.reaper_started = true;
        let weak = Arc::downgrade(shared);
        let _ = std::thread::Builder::new()
            .name("void-cavern-reaper".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(15));
                let Some(arc) = weak.upgrade() else {
                    break;
                };
                if let Ok(mut guard) = arc.lock() {
                    if !guard.active_stream
                        && guard.proc.is_some()
                        && guard.last_activity.elapsed() >= IDLE_SLEEP_TIMEOUT
                    {
                        if let Some(idle_proc) = guard.proc.take() {
                            idle_proc.kill_and_reap();
                        }
                    }
                };
            });
    }

    Ok(())
}

fn send_mode_frame(
    proc: &mut LiveProcess,
    mode: AtmosRenderMode,
    lfe_gain: f32,
    dialnorm_gain: f32,
) -> io::Result<()> {
    let mut payload = [0u8; 9];
    payload[0] = mode as u8;
    payload[1..5].copy_from_slice(&lfe_gain.to_le_bytes());
    payload[5..9].copy_from_slice(&dialnorm_gain.to_le_bytes());
    proc.send_frame(CMD_SET_MODE, &payload)?;
    expect_ok(proc)
}

fn expect_ok(proc: &mut LiveProcess) -> io::Result<()> {
    match proc.recv_frame()? {
        (RESP_OK, _) => Ok(()),
        (RESP_ERROR, msg) => Err(io::Error::other(
            String::from_utf8_lossy(&msg).into_owned(),
        )),
        (other, _) => Err(io::Error::other(format!(
            "Unexpected sidecar response 0x{other:02X}"
        ))),
    }
}

/// Decodes little-endian interleaved `f32` PCM from a `RESP_PCM` payload,
/// verifying exact `channels * 4` byte frame alignment and zeroing non-finite samples.
#[cfg_attr(not(test), allow(dead_code))]
fn decode_pcm_payload(bytes: &[u8], out: &mut Vec<f32>) -> io::Result<()> {
    decode_pcm_payload_channels(bytes, 2, true, out)
}

fn decode_pcm_payload_channels(
    bytes: &[u8],
    channels: usize,
    clamp_unit: bool,
    out: &mut Vec<f32>,
) -> io::Result<()> {
    let stride = channels.max(1) * 4;
    if bytes.len() % stride != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Sidecar PCM payload misaligned: {} bytes is not a multiple of {} ({}ch f32)",
                bytes.len(),
                stride,
                channels
            ),
        ));
    }
    out.clear();
    out.reserve(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !v.is_finite() {
            out.push(0.0);
        } else if clamp_unit {
            out.push(v.clamp(-1.0, 1.0));
        } else {
            out.push(v);
        }
    }
    Ok(())
}

fn parse_metadata(payload: &[u8]) -> io::Result<AtmosMetadata> {
    if payload.len() < 17 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Sidecar metadata frame truncated",
        ));
    }
    Ok(AtmosMetadata {
        sample_rate: u32::from_le_bytes(payload[0..4].try_into().unwrap()),
        channels: u16::from_le_bytes(payload[4..6].try_into().unwrap()),
        has_objects: payload[6] != 0,
        object_count: u16::from_le_bytes(payload[7..9].try_into().unwrap()),
        total_samples: i64::from_le_bytes(payload[9..17].try_into().unwrap()),
    })
}

/// Searches `dirs` in priority order for the first existing file matching any of `names`.
fn resolve_binary_in_dirs(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for dir in dirs {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn truehdd_candidate_names() -> Vec<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        vec!["truehdd-aarch64-apple-darwin", "truehdd", "truehdd-x86_64-apple-darwin"]
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        vec!["truehdd-x86_64-apple-darwin", "truehdd", "truehdd-aarch64-apple-darwin"]
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        vec!["truehdd-x86_64-pc-windows-msvc.exe", "truehdd.exe", "truehdd"]
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        vec!["truehdd-x86_64-unknown-linux-gnu", "truehdd"]
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        vec!["truehdd", "truehdd.exe"]
    }
}

/// Prepends the bundled `cavern` and `void` executable directories to `PATH` so
/// bundled `truehdd` is always resolved first, while preserving developer fallback paths.
fn build_sidecar_path_env(cavern_dir: Option<&Path>) -> Option<std::ffi::OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = cavern_dir {
        dirs.push(dir.to_path_buf());
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if !dirs.iter().any(|d| d == exe_dir) {
                dirs.push(exe_dir.to_path_buf());
            }
        }
    }

    if let Some(existing) = env::var_os("PATH") {
        for p in env::split_paths(&existing) {
            if !dirs.iter().any(|d| d == &p) {
                dirs.push(p);
            }
        }
    }

    let mut extras: Vec<PathBuf> = Vec::new();
    if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        extras.push(PathBuf::from(home).join(".cargo").join("bin"));
    }
    #[cfg(not(target_os = "windows"))]
    {
        extras.push(PathBuf::from("/opt/homebrew/bin"));
        extras.push(PathBuf::from("/usr/local/bin"));
    }

    for extra in extras {
        if !dirs.iter().any(|d| d == &extra) {
            dirs.push(extra);
        }
    }
    env::join_paths(dirs).ok()
}

fn sidecar_binary_name() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "cavern-aarch64-apple-darwin"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "cavern-x86_64-apple-darwin"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "cavern-x86_64-pc-windows-msvc.exe"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "cavern-x86_64-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        "cavern-sidecar"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_starts_lazy_and_shuts_down_cleanly() {
        let sup = CavernSupervisor::global();
        // Disabled by default: never resolves or spawns sidecar.
        CavernSupervisor::set_enabled(false);
        assert!(!CavernSupervisor::is_supported());
        assert!(CavernSupervisor::resolve_binary_path().is_none());
        let disabled_err = sup.open_path("/tmp/nonexistent.m4a").unwrap_err();
        assert_eq!(disabled_err.kind(), io::ErrorKind::Unsupported);
        assert!(!sup.is_running());

        // When enabled and a compiled cavern-sidecar binary + sample .m4a are provided,
        // verify full lazy-spawn -> decode -> mode switch -> clean reap.
        if let (Ok(_), true) = (
            env::var("VOID_CAVERN_SIDECAR"),
            std::path::Path::new("/tmp/test_atmos.m4a").is_file(),
        ) {
            CavernSupervisor::set_enabled(true);
            assert!(CavernSupervisor::is_supported());
            let meta = sup
                .open_path("/tmp/test_atmos.m4a")
                .expect("sidecar should open Atmos .m4a");
            assert_eq!(meta.sample_rate, 48_000);
            assert_eq!(meta.channels, 2);
            assert!(sup.is_running());

            let mut pcm = Vec::new();
            let got = sup
                .read_pcm_frames(4096, &mut pcm)
                .expect("sidecar should return PCM");
            assert!(got && !pcm.is_empty());
            let peak = pcm.iter().fold(0.0f32, |a, &v| a.max(v.abs()));
            assert!(peak > 0.01, "expected audible Atmos PCM, got peak={peak}");

            sup.set_mode(AtmosRenderMode::Speaker, 1.0, 1.0)
                .expect("mode switch should succeed");
            sup.stop_stream();
        }

        sup.shutdown();
        CavernSupervisor::set_enabled(false);
        assert!(!sup.is_running());
    }

    #[test]
    fn sanitizes_and_validates_pcm_frame_alignment() {
        let mut payload = Vec::new();
        for v in [0.25f32, -0.5, f32::NAN, f32::INFINITY, 3.5, -2.5] {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        decode_pcm_payload(&payload, &mut out).unwrap();
        assert_eq!(out, vec![0.25, -0.5, 0.0, 0.0, 1.0, -1.0]);

        // Misaligned payload (not a multiple of 8 bytes) must be rejected
        let bad = vec![0u8; 6];
        assert!(decode_pcm_payload(&bad, &mut out).is_err());
    }

    #[test]
    fn resolves_bundled_truehdd_next_to_cavern_and_void_across_platforms() {
        let root = std::env::temp_dir().join(format!("void-truehdd-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cavern_dir = root.join("MacOS");
        let fallback_dir = root.join("Fallback");
        std::fs::create_dir_all(&cavern_dir).unwrap();
        std::fs::create_dir_all(&fallback_dir).unwrap();

        // Verify macOS, Windows, and Linux bundled target-triple naming conventions
        for (platform_name, candidates) in [
            (
                "truehdd-aarch64-apple-darwin",
                vec!["truehdd-aarch64-apple-darwin", "truehdd"],
            ),
            (
                "truehdd-x86_64-apple-darwin",
                vec!["truehdd-x86_64-apple-darwin", "truehdd"],
            ),
            (
                "truehdd-x86_64-pc-windows-msvc.exe",
                vec!["truehdd-x86_64-pc-windows-msvc.exe", "truehdd.exe"],
            ),
            (
                "truehdd-x86_64-unknown-linux-gnu",
                vec!["truehdd-x86_64-unknown-linux-gnu", "truehdd"],
            ),
        ] {
            let bundled = cavern_dir.join(platform_name);
            let fallback = fallback_dir.join("truehdd");
            std::fs::write(&bundled, b"stub").unwrap();
            std::fs::write(&fallback, b"fallback").unwrap();

            let resolved = resolve_binary_in_dirs(
                &[cavern_dir.clone(), fallback_dir.clone()],
                &candidates,
            )
            .expect("bundled truehdd should resolve");
            assert_eq!(resolved, bundled);
            let _ = std::fs::remove_file(&bundled);
        }

        // When cavern dir lacks truehdd, falls back to next directory (main void exe dir)
        let in_fallback = fallback_dir.join("truehdd");
        std::fs::write(&in_fallback, b"fallback").unwrap();
        let resolved = resolve_binary_in_dirs(
            &[cavern_dir.clone(), fallback_dir.clone()],
            &["truehdd-aarch64-apple-darwin", "truehdd"],
        )
        .expect("fallback dir truehdd should resolve");
        assert_eq!(resolved, in_fallback);

        let _ = std::fs::remove_dir_all(&root);
    }
}
