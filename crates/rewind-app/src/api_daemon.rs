//! Supervision of the bundled `rewind cluster serve` gRPC API daemon over a
//! Unix domain socket, plus discovery of resources bundled inside `Rewind.app`.
//!
//! When the desktop app starts (and `--no-api` / `REWIND_APP_NO_API` is not
//! set), it spawns `rewind cluster serve --socket <path> --exit-on-stdin-eof`
//! and keeps its stdin pipe open for the lifetime of the app. When the app
//! quits (or crashes), EOF on stdin makes `rewind cluster serve` shut down
//! cleanly and unlink the socket.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Environment variable overriding the Unix domain socket path, matching
/// `sdk/python/rewind/cluster.py`.
pub const SOCKET_ENV: &str = "REWIND_CLUSTER_SOCK";

/// Set to a truthy value (`1`, `true`, `yes`) to disable the embedded UDS API
/// daemon in `rewind-app`.
pub const NO_API_ENV: &str = "REWIND_APP_NO_API";

/// Default filename for the UDS socket inside Rewind's home directory.
pub const DEFAULT_SOCKET_NAME: &str = "rewind.sock";

/// Discovery metadata file written next to the socket while this app owns it.
pub const DISCOVERY_FILE_NAME: &str = "api.json";

/// Paths discovered from the current executable and its enclosing macOS `.app`
/// bundle (if running from one).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BundleInfo {
    /// Resolved `rewind` CLI path (from `REWIND_BIN`, sibling binary in
    /// `Rewind.app/Contents/MacOS/rewind`, or bare `"rewind"` on `PATH`).
    pub rewind_bin: OsString,
    /// True when `rewind_bin` was found inside the same directory as this app.
    pub bundled_cli: bool,
    /// Enclosing `*.app` directory when running from a macOS app bundle.
    pub app_bundle: Option<PathBuf>,
    /// `Contents/Resources` inside the bundle, when present.
    pub resources_dir: Option<PathBuf>,
    /// `Contents/Resources/sdk`, when present.
    pub sdk_dir: Option<PathBuf>,
    /// `Contents/Resources/sdk/python`, when present.
    pub python_sdk_dir: Option<PathBuf>,
    /// `Contents/Resources/sdk/python/dist/*.whl`, when present.
    pub python_wheel: Option<PathBuf>,
    /// `Contents/Resources/proto/rewind/cluster/v1/cluster.proto`, when present.
    pub proto_file: Option<PathBuf>,
    /// `Contents/Resources/fonts`, when present.
    pub fonts_dir: Option<PathBuf>,
    /// `Contents/Resources/guest`, when present.
    pub guest_dir: Option<PathBuf>,
}

impl BundleInfo {
    /// Discovers bundled CLI and SDK paths from the current executable and
    /// environment.
    pub fn discover() -> Self {
        #[cfg(target_family = "wasm")]
        {
            return Self {
                rewind_bin: OsString::from(crate::engine::DEFAULT_PROGRAM),
                ..Self::default()
            };
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let exe = std::env::current_exe().ok();
            let env_bin = std::env::var_os(crate::engine::PROGRAM_ENV).filter(|v| !v.is_empty());
            Self::from_paths(exe.as_deref(), env_bin)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn from_paths(exe: Option<&Path>, env_bin: Option<OsString>) -> Self {
        let mut info = Self {
            rewind_bin: OsString::from(crate::engine::DEFAULT_PROGRAM),
            ..Self::default()
        };

        let exe_dir = exe.and_then(|p| {
            std::fs::canonicalize(p)
                .ok()
                .and_then(|c| c.parent().map(Path::to_path_buf))
                .or_else(|| p.parent().map(Path::to_path_buf))
        });

        if let Some(dir) = &exe_dir {
            // Detect `<Name>.app/Contents/MacOS` layout.
            if dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
                && let Some(contents) = dir.parent()
                && contents.file_name().and_then(|n| n.to_str()) == Some("Contents")
                && let Some(bundle) = contents.parent()
            {
                info.app_bundle = Some(bundle.to_path_buf());
            }

            let resources = dir.join("../Resources");
            if resources.is_dir() {
                let resources = std::fs::canonicalize(&resources).unwrap_or(resources);
                let sdk = resources.join("sdk");
                if sdk.is_dir() {
                    let py = sdk.join("python");
                    if py.is_dir() {
                        let dist = py.join("dist");
                        if let Ok(entries) = std::fs::read_dir(&dist) {
                            let mut wheels: Vec<PathBuf> = entries
                                .filter_map(Result::ok)
                                .map(|e| e.path())
                                .filter(|p| {
                                    p.is_file()
                                        && p.extension().and_then(|e| e.to_str()) == Some("whl")
                                })
                                .collect();
                            wheels.sort();
                            info.python_wheel = wheels.pop();
                        }
                        info.python_sdk_dir = Some(py);
                    }
                    info.sdk_dir = Some(sdk);
                }
                let proto = resources.join("proto/rewind/cluster/v1/cluster.proto");
                if proto.is_file() {
                    info.proto_file = Some(proto);
                }
                let fonts = resources.join("fonts");
                if fonts.is_dir() {
                    info.fonts_dir = Some(fonts);
                }
                let guest = resources.join("guest");
                if guest.is_dir() {
                    info.guest_dir = Some(guest);
                }
                info.resources_dir = Some(resources);
            }

            let sibling = dir.join(crate::engine::DEFAULT_PROGRAM);
            if sibling.is_file() {
                info.bundled_cli = true;
                info.rewind_bin = sibling.into_os_string();
            }
        }

        if let Some(explicit) = env_bin {
            info.rewind_bin = explicit;
            info.bundled_cli = false;
        }

        info
    }

    /// The `rewind` CLI path as a display string.
    pub fn rewind_bin_display(&self) -> String {
        Path::new(&self.rewind_bin).display().to_string()
    }
}

/// Current state of the embedded UDS gRPC API server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiStatus {
    Disabled,
    Starting,
    Listening { endpoint: String, pid: u32 },
    External { endpoint: String },
    Failed(String),
    Stopped,
}

/// Snapshot of the API daemon state for rendering in the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiSnapshot {
    pub socket_path: PathBuf,
    pub status: ApiStatus,
    pub bundle: BundleInfo,
}

impl ApiSnapshot {
    /// Returns the `unix://...` gRPC endpoint URI.
    pub fn endpoint(&self) -> String {
        match &self.status {
            ApiStatus::Listening { endpoint, .. } | ApiStatus::External { endpoint } => {
                endpoint.clone()
            }
            _ => format!("unix://{}", self.socket_path.display()),
        }
    }

    /// True when the UDS endpoint is live and ready for gRPC clients.
    pub fn is_live(&self) -> bool {
        matches!(
            self.status,
            ApiStatus::Listening { .. } | ApiStatus::External { .. }
        )
    }
}

/// Resolves the default UDS socket path: explicit override, then
/// `REWIND_CLUSTER_SOCK`, then `<REWIND_HOME>/rewind.sock`. Relative paths are
/// resolved against the process's current working directory so `api.json`,
/// endpoint URIs, and copied commands work from any directory.
pub fn resolve_socket_path(override_path: Option<PathBuf>) -> PathBuf {
    let raw = if let Some(path) = override_path {
        path
    } else if let Some(env_path) = std::env::var_os(SOCKET_ENV).filter(|v| !v.is_empty()) {
        PathBuf::from(env_path)
    } else if let Some(home) = rewind_home_dir() {
        home.join(DEFAULT_SOCKET_NAME)
    } else {
        std::env::temp_dir().join(DEFAULT_SOCKET_NAME)
    };
    if raw.is_absolute() {
        raw
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(raw)
    } else {
        raw
    }
}

/// Returns whether the API daemon was disabled via `REWIND_APP_NO_API`.
pub fn disabled_by_env() -> bool {
    std::env::var(NO_API_ENV)
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}

fn rewind_home_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(crate::engine::HOME_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("rewind"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local/share/rewind"))
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader, Read as _, Write as _};
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct RunningChild {
        pgid: u32,
        stdin: Option<ChildStdin>,
    }

    struct Lifecycle {
        stopping: bool,
        child: Option<RunningChild>,
        /// PID of the daemon we recorded into `api.json`, if this app wrote it.
        owned_discovery_pid: Option<u32>,
    }

    struct Shared {
        status: Mutex<ApiStatus>,
        lifecycle: Mutex<Lifecycle>,
    }

    /// Handle to the background `rewind cluster serve` UDS daemon supervised by
    /// the desktop app. Stopping or dropping it terminates the child cleanly.
    pub struct ApiDaemon {
        socket_path: PathBuf,
        discovery_path: Option<PathBuf>,
        bundle: BundleInfo,
        shared: Arc<Shared>,
        thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl ApiDaemon {
        /// Starts a disabled handle (no daemon spawned, e.g. `--no-api`).
        pub fn disabled(bundle: BundleInfo, socket_path: PathBuf) -> Arc<Self> {
            Arc::new(Self {
                socket_path,
                discovery_path: None,
                bundle,
                shared: Arc::new(Shared {
                    status: Mutex::new(ApiStatus::Disabled),
                    lifecycle: Mutex::new(Lifecycle {
                        stopping: true,
                        child: None,
                        owned_discovery_pid: None,
                    }),
                }),
                thread: Mutex::new(None),
            })
        }

        /// Starts supervising `rewind cluster serve --socket <path>` in the
        /// background.
        pub fn start(bundle: BundleInfo, socket_override: Option<PathBuf>) -> Arc<Self> {
            let socket_path = resolve_socket_path(socket_override);
            // Always place discovery metadata in Rewind's owned home directory
            // (`<REWIND_HOME>/api.json`) so custom `--socket` overrides never
            // collide in shared directories and always match Python SDK discovery.
            let discovery_path = rewind_home_dir().map(|h| h.join(DISCOVERY_FILE_NAME));
            let shared = Arc::new(Shared {
                status: Mutex::new(ApiStatus::Starting),
                lifecycle: Mutex::new(Lifecycle {
                    stopping: false,
                    child: None,
                    owned_discovery_pid: None,
                }),
            });

            let daemon = Arc::new(Self {
                socket_path: socket_path.clone(),
                discovery_path: discovery_path.clone(),
                bundle: bundle.clone(),
                shared: Arc::clone(&shared),
                thread: Mutex::new(None),
            });

            let handle = std::thread::Builder::new()
                .name("rewind-api-daemon".into())
                .spawn(move || {
                    supervise_loop(bundle, socket_path, discovery_path, shared);
                })
                .ok();
            if let Ok(mut slot) = daemon.thread.lock() {
                *slot = handle;
            }
            daemon
        }

        /// Current status snapshot for the UI.
        pub fn snapshot(&self) -> ApiSnapshot {
            let status = self
                .shared
                .status
                .lock()
                .map(|s| s.clone())
                .unwrap_or(ApiStatus::Stopped);
            ApiSnapshot {
                socket_path: self.socket_path.clone(),
                status,
                bundle: self.bundle.clone(),
            }
        }

        /// Gracefully stops the supervised `rewind cluster serve` daemon and
        /// cleans up the discovery file if owned by this app.
        pub fn stop(&self) {
            let (pgid, owned_pid) = {
                let Ok(mut lc) = self.shared.lifecycle.lock() else {
                    return;
                };
                if lc.stopping {
                    return;
                }
                lc.stopping = true;
                // Dropping stdin signals `--exit-on-stdin-eof`.
                let pgid = lc.child.take().map(|mut running| {
                    drop(running.stdin.take());
                    running.pgid
                });
                let owned_pid = lc.owned_discovery_pid.take();
                (pgid, owned_pid)
            };

            if let Some(handle) = self.thread.lock().ok().and_then(|mut t| t.take()) {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !handle.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if !handle.is_finished()
                    && let Some(pgid) = pgid
                {
                    signal_group(pgid, libc::SIGTERM);
                    let kill_deadline = Instant::now() + Duration::from_secs(1);
                    while !handle.is_finished() && Instant::now() < kill_deadline {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if !handle.is_finished() {
                        signal_group(pgid, libc::SIGKILL);
                    }
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            } else if let Some(pgid) = pgid {
                signal_group(pgid, libc::SIGTERM);
            }

            if let Some(pid) = owned_pid
                && let Some(path) = &self.discovery_path
            {
                remove_owned_discovery_file(path, pid);
            }
            if let Ok(mut status) = self.shared.status.lock()
                && !matches!(*status, ApiStatus::Disabled)
            {
                *status = ApiStatus::Stopped;
            }
        }
    }

    impl Drop for ApiDaemon {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn is_stopping(shared: &Shared) -> bool {
        shared
            .lifecycle
            .lock()
            .map(|lc| lc.stopping)
            .unwrap_or(true)
    }

    fn set_status(shared: &Shared, next: ApiStatus) {
        if let Ok(mut guard) = shared.status.lock() {
            *guard = next;
        }
    }

    fn signal_group(pgid: u32, sig: libc::c_int) {
        if let Ok(pgid) = i32::try_from(pgid) {
            // SAFETY: sends a signal to the child process group this app spawned.
            unsafe {
                libc::kill(-pgid, sig);
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum SocketProbe {
        NotLive,
        RewindApi,
        ForeignOccupied,
    }

    /// Probes a Unix socket and verifies whether a Rewind `ClusterService`
    /// answers HTTP/2 gRPC `Ping` with `ok = true`.
    pub(super) fn probe_socket(path: &Path) -> SocketProbe {
        let mut stream = match UnixStream::connect(path) {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return SocketProbe::NotLive;
            }
            Err(_) => {
                // e.g. PermissionDenied or EAGAIN on an existing occupied path.
                return if std::fs::symlink_metadata(path).is_ok() {
                    SocketProbe::ForeignOccupied
                } else {
                    SocketProbe::NotLive
                };
            }
        };
        if verify_rewind_grpc_ping(&mut stream) {
            SocketProbe::RewindApi
        } else {
            SocketProbe::ForeignOccupied
        }
    }

    fn verify_rewind_grpc_ping(stream: &mut UnixStream) -> bool {
        let timeout = Some(Duration::from_millis(400));
        let _ = stream.set_read_timeout(timeout);
        let _ = stream.set_write_timeout(timeout);

        // Minimal HTTP/2 client preface + empty SETTINGS + HEADERS for
        // `POST /rewind.cluster.v1.ClusterService/Ping` + 5-byte empty gRPC DATA.
        let mut req = Vec::with_capacity(160);
        req.extend_from_slice(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        // Empty SETTINGS frame (type=0x04, flags=0, stream=0).
        req.extend_from_slice(&[0, 0, 0, 0x04, 0x00, 0, 0, 0, 0]);

        let mut hpack = Vec::with_capacity(96);
        hpack.push(0x83); // :method = POST (static index 3)
        hpack.push(0x86); // :scheme = http (static index 6)
        // :path (static index 4), literal without indexing
        let path_bytes = b"/rewind.cluster.v1.ClusterService/Ping";
        hpack.push(0x04);
        hpack.push(path_bytes.len() as u8);
        hpack.extend_from_slice(path_bytes);
        // :authority (static index 1) = localhost
        hpack.push(0x01);
        hpack.push(9);
        hpack.extend_from_slice(b"localhost");
        // content-type (static index 31 -> 0x0f 0x10) = application/grpc
        hpack.push(0x0f);
        hpack.push(0x10);
        hpack.push(16);
        hpack.extend_from_slice(b"application/grpc");
        // te = trailers
        hpack.push(0x00);
        hpack.push(2);
        hpack.extend_from_slice(b"te");
        hpack.push(8);
        hpack.extend_from_slice(b"trailers");

        let hlen = hpack.len() as u32;
        req.extend_from_slice(&[
            ((hlen >> 16) & 0xff) as u8,
            ((hlen >> 8) & 0xff) as u8,
            (hlen & 0xff) as u8,
            0x01, // HEADERS
            0x04, // END_HEADERS
            0,
            0,
            0,
            1, // stream 1
        ]);
        req.extend_from_slice(&hpack);
        // DATA frame (END_STREAM) carrying empty 5-byte gRPC PingRequest.
        req.extend_from_slice(&[0, 0, 5, 0x00, 0x01, 0, 0, 0, 1, 0, 0, 0, 0, 0]);

        if stream.write_all(&req).is_err() {
            return false;
        }

        let deadline = Instant::now() + Duration::from_millis(500);
        let mut hdr = [0u8; 9];
        while Instant::now() < deadline {
            if stream.read_exact(&mut hdr).is_err() {
                break;
            }
            let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | (hdr[2] as usize);
            let ftype = hdr[3];
            let flags = hdr[4];
            let sid = u32::from_be_bytes([hdr[5] & 0x7f, hdr[6], hdr[7], hdr[8]]);
            if len > 65_536 {
                return false;
            }
            let mut payload = vec![0u8; len];
            if len > 0 && stream.read_exact(&mut payload).is_err() {
                break;
            }
            if ftype == 0x04 && (flags & 0x01) == 0 {
                // ACK server SETTINGS so server can proceed if needed.
                let _ = stream.write_all(&[0, 0, 0, 0x04, 0x01, 0, 0, 0, 0]);
            } else if sid == 1 && ftype == 0x00 && payload.len() >= 7 {
                // gRPC frame: [0x00 compressed=0][4-byte big-endian len][protobuf...]
                // PingResponse { bool ok = 1; } encodes `ok = true` as bytes 0x08 0x01.
                if payload[0] == 0 {
                    let msg_len =
                        u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]])
                            as usize;
                    if 5 + msg_len <= payload.len() {
                        let msg = &payload[5..5 + msg_len];
                        if msg.windows(2).any(|w| w == [0x08, 0x01]) {
                            return true;
                        }
                    }
                }
            } else if sid == 1 && (ftype == 0x03 || (ftype == 0x01 && (flags & 0x01) != 0)) {
                // RST_STREAM or trailing HEADERS with END_STREAM without ok data.
                break;
            }
        }
        false
    }

    fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
        if dir.exists() {
            return Ok(());
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }

    /// Acquires the shared exclusive flock (`<dir>/.api.json.lock`) serializing
    /// all discovery ownership checks, writes, and removals across parent apps
    /// and child daemons.
    fn lock_discovery(disc: &Path) -> Option<std::fs::File> {
        let parent = disc.parent().filter(|p| !p.as_os_str().is_empty())?;
        ensure_private_dir(parent).ok()?;
        let lock_path = parent.join(".api.json.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .ok()?;
        file.lock().ok()?;
        Some(file)
    }

    /// Returns true when `disc` already advertises a *different* live Rewind socket.
    fn discovery_owned_by_other_live_socket(disc: &Path, my_socket: &Path) -> bool {
        let Ok(raw) = std::fs::read_to_string(disc) else {
            return false;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return false;
        };
        let Some(other) = val.get("socket").and_then(|v| v.as_str()) else {
            return false;
        };
        let other_path = Path::new(other);
        other_path != my_socket && probe_socket(other_path) == SocketProbe::RewindApi
    }

    /// Removes `path` only if its JSON `"pid"` matches `owner_pid`, serialized
    /// under `.api.json.lock`.
    pub(super) fn remove_owned_discovery_file(path: &Path, owner_pid: u32) {
        let _lock = lock_discovery(path);
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return;
        };
        if val.get("pid").and_then(|v| v.as_u64()) == Some(u64::from(owner_pid)) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Atomically writes `path` under `.api.json.lock` using a unique
    /// `O_CREAT | O_EXCL` temp file (mode `0600`). Returns `true` only when the
    /// rename into `path` succeeded.
    pub(super) fn write_discovery_file(
        path: &Path,
        socket_path: &Path,
        endpoint: &str,
        pid: u32,
        bundle: &BundleInfo,
    ) -> bool {
        let Some(_lock) = lock_discovery(path) else {
            return false;
        };
        if discovery_owned_by_other_live_socket(path, socket_path) {
            return false;
        }
        let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return false;
        };
        let payload = serde_json::json!({
            "transport": "unix",
            "socket": socket_path.display().to_string(),
            "endpoint": endpoint,
            "pid": pid,
            "app_pid": std::process::id(),
            "rewind_bin": bundle.rewind_bin_display(),
            "app_bundle": bundle.app_bundle.as_ref().map(|p| p.display().to_string()),
            "sdk_dir": bundle.sdk_dir.as_ref().map(|p| p.display().to_string()),
            "python_sdk": bundle.python_sdk_dir.as_ref().map(|p| p.display().to_string()),
            "python_wheel": bundle.python_wheel.as_ref().map(|p| p.display().to_string()),
            "proto": bundle.proto_file.as_ref().map(|p| p.display().to_string()),
        });
        let Ok(bytes) = serde_json::to_vec_pretty(&payload) else {
            return false;
        };

        static SEQ: AtomicU64 = AtomicU64::new(0);
        for _ in 0..8 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(".api.{}.{seq}.tmp", std::process::id()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
            {
                Ok(mut f) => {
                    let ok = f.write_all(&bytes).is_ok()
                        && f.sync_all().is_ok()
                        && std::fs::rename(&tmp, path).is_ok();
                    if !ok {
                        let _ = std::fs::remove_file(&tmp);
                    }
                    return ok;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return false,
            }
        }
        false
    }

    fn sleep_interruptible(shared: &Shared, total: Duration) {
        let end = Instant::now() + total;
        while Instant::now() < end && !is_stopping(shared) {
            let remaining = end.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    fn supervise_loop(
        bundle: BundleInfo,
        socket_path: PathBuf,
        discovery_path: Option<PathBuf>,
        shared: Arc<Shared>,
    ) {
        let mut consecutive_quick_failures: u32 = 0;

        while !is_stopping(&shared) {
            // Probe whether the socket is already served by another Rewind daemon
            // or occupied by an unrelated application.
            match probe_socket(&socket_path) {
                SocketProbe::RewindApi => {
                    let endpoint = format!("unix://{}", socket_path.display());
                    set_status(&shared, ApiStatus::External { endpoint });
                    consecutive_quick_failures = 0;
                    while !is_stopping(&shared)
                        && probe_socket(&socket_path) == SocketProbe::RewindApi
                    {
                        sleep_interruptible(&shared, Duration::from_secs(1));
                    }
                    continue;
                }
                SocketProbe::ForeignOccupied => {
                    set_status(
                        &shared,
                        ApiStatus::Failed(format!(
                            "socket path {} is already in use by another application",
                            socket_path.display()
                        )),
                    );
                    return;
                }
                SocketProbe::NotLive => {}
            }

            set_status(&shared, ApiStatus::Starting);
            if let Some(parent) = socket_path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(e) = ensure_private_dir(parent)
            {
                set_status(
                    &shared,
                    ApiStatus::Failed(format!("could not create socket directory: {e}")),
                );
                return;
            }

            // Re-check stopping right before spawning so stop() can never race.
            if is_stopping(&shared) {
                set_status(&shared, ApiStatus::Stopped);
                return;
            }

            let mut cmd = Command::new(&bundle.rewind_bin);
            cmd.args(["cluster", "serve", "--socket"])
                .arg(&socket_path)
                .arg("--exit-on-stdin-eof");
            if let Some(disc) = &discovery_path {
                cmd.arg("--discovery-file").arg(disc);
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);

            let mut child: Child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    let msg = if e.kind() == std::io::ErrorKind::NotFound {
                        format!(
                            "rewind CLI not found ({}); install rewind or run from Rewind VM.app",
                            bundle.rewind_bin_display()
                        )
                    } else {
                        format!("failed to start rewind cluster serve: {e}")
                    };
                    set_status(&shared, ApiStatus::Failed(msg));
                    return;
                }
            };

            let pid = child.id();
            let mut stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            // Atomically check `stopping` and publish the child under the same
            // mutex so `stop()` can never miss a child spawned concurrently.
            let aborted_during_start = {
                if let Ok(mut lc) = shared.lifecycle.lock() {
                    if lc.stopping {
                        true
                    } else {
                        lc.child = Some(RunningChild {
                            pgid: pid,
                            stdin: stdin.take(),
                        });
                        false
                    }
                } else {
                    true
                }
            };
            if aborted_during_start {
                drop(stdin);
                signal_group(pid, libc::SIGTERM);
                let _ = child.wait();
                set_status(&shared, ApiStatus::Stopped);
                return;
            }

            // Drain stderr on a helper thread so the child never blocks on a
            // full pipe buffer, keeping the last non-empty line for errors.
            let last_err = Arc::new(Mutex::new(String::new()));
            let stderr_thread = stderr.map(|err| {
                let last_err = Arc::clone(&last_err);
                std::thread::spawn(move || {
                    let reader = BufReader::new(err);
                    for line in reader.lines().map_while(Result::ok) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty()
                            && let Ok(mut guard) = last_err.lock()
                        {
                            *guard = trimmed.to_string();
                        }
                    }
                })
            });

            // Read the single JSON ready line printed by `rewind cluster serve`,
            // then hand off stdout draining to a helper thread so the supervisor
            // can also retry acquiring discovery ownership if an earlier owner exits.
            let mut became_ready = false;
            let mut ready_endpoint = String::new();
            let mut owns_discovery = false;
            let mut stdout_thread = None;
            if let Some(out) = stdout {
                let mut reader = BufReader::new(out);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                    let endpoint = serde_json::from_str::<serde_json::Value>(&line)
                        .ok()
                        .and_then(|v| v.get("endpoint")?.as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("unix://{}", socket_path.display()));
                    became_ready = true;
                    ready_endpoint = endpoint.clone();
                    consecutive_quick_failures = 0;
                    if let Some(disc) = &discovery_path
                        && write_discovery_file(disc, &socket_path, &endpoint, pid, &bundle)
                        && let Ok(mut lc) = shared.lifecycle.lock()
                    {
                        lc.owned_discovery_pid = Some(pid);
                        owns_discovery = true;
                    }
                    set_status(&shared, ApiStatus::Listening { endpoint, pid });
                    stdout_thread = Some(std::thread::spawn(move || {
                        let mut rest = String::new();
                        while reader.read_line(&mut rest).is_ok_and(|n| n > 0) {
                            rest.clear();
                        }
                    }));
                }
            }

            let exit_status = if became_ready {
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) => break Some(st),
                        Ok(None) => {
                            if !owns_discovery
                                && !is_stopping(&shared)
                                && let Some(disc) = &discovery_path
                                && write_discovery_file(
                                    disc,
                                    &socket_path,
                                    &ready_endpoint,
                                    pid,
                                    &bundle,
                                )
                                && let Ok(mut lc) = shared.lifecycle.lock()
                            {
                                lc.owned_discovery_pid = Some(pid);
                                owns_discovery = true;
                            }
                            sleep_interruptible(&shared, Duration::from_millis(500));
                            if is_stopping(&shared) {
                                break child.wait().ok();
                            }
                        }
                        Err(_) => break child.wait().ok(),
                    }
                }
            } else {
                child.wait().ok()
            };

            if let Some(t) = stdout_thread {
                let _ = t.join();
            }
            if let Some(t) = stderr_thread {
                let _ = t.join();
            }
            let owned_pid = if let Ok(mut lc) = shared.lifecycle.lock() {
                lc.child = None;
                lc.owned_discovery_pid.take()
            } else {
                None
            };
            if let Some(owner_pid) = owned_pid
                && let Some(disc) = &discovery_path
            {
                remove_owned_discovery_file(disc, owner_pid);
            }

            if is_stopping(&shared) {
                set_status(&shared, ApiStatus::Stopped);
                return;
            }

            if !became_ready {
                // If another app instance won the socket lock concurrently,
                // seamlessly switch to watching it instead of reporting failure.
                if probe_socket(&socket_path) == SocketProbe::RewindApi {
                    continue;
                }
                consecutive_quick_failures += 1;
                let err_line = last_err
                    .lock()
                    .ok()
                    .map(|s| s.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| match exit_status {
                        Some(st) => format!("rewind cluster serve exited ({st})"),
                        None => "rewind cluster serve exited before ready".to_string(),
                    });
                set_status(&shared, ApiStatus::Failed(err_line));
                if consecutive_quick_failures >= 2 {
                    return;
                }
            }

            // Brief backoff before restarting (e.g. if a client sent Shutdown).
            sleep_interruptible(&shared, Duration::from_millis(300));
        }
    }
}

#[cfg(target_family = "wasm")]
mod native {
    use super::*;

    pub struct ApiDaemon {
        socket_path: PathBuf,
        bundle: BundleInfo,
    }

    impl ApiDaemon {
        pub fn disabled(bundle: BundleInfo, socket_path: PathBuf) -> Arc<Self> {
            Arc::new(Self {
                socket_path,
                bundle,
            })
        }

        pub fn start(bundle: BundleInfo, socket_override: Option<PathBuf>) -> Arc<Self> {
            Self::disabled(bundle, resolve_socket_path(socket_override))
        }

        pub fn snapshot(&self) -> ApiSnapshot {
            ApiSnapshot {
                socket_path: self.socket_path.clone(),
                status: ApiStatus::Disabled,
                bundle: self.bundle.clone(),
            }
        }

        pub fn stop(&self) {}
    }
}

pub use native::ApiDaemon;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_info_discovers_macos_app_layout() {
        let root = std::env::temp_dir().join(format!(
            "rewind-app-bundle-test-{}",
            std::process::id()
        ));
        let macos = root.join("Rewind.app/Contents/MacOS");
        let resources = root.join("Rewind.app/Contents/Resources");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(resources.join("sdk/python")).unwrap();
        std::fs::create_dir_all(resources.join("proto/rewind/cluster/v1")).unwrap();
        std::fs::create_dir_all(resources.join("fonts")).unwrap();
        std::fs::create_dir_all(resources.join("guest")).unwrap();

        let app_exe = macos.join("rewind-app");
        let cli_exe = macos.join("rewind");
        let proto = resources.join("proto/rewind/cluster/v1/cluster.proto");
        std::fs::write(&app_exe, b"").unwrap();
        std::fs::write(&cli_exe, b"").unwrap();
        std::fs::write(&proto, b"").unwrap();

        let info = BundleInfo::from_paths(Some(&app_exe), None);
        assert!(info.bundled_cli);
        assert_eq!(
            std::fs::canonicalize(Path::new(&info.rewind_bin)).unwrap(),
            std::fs::canonicalize(&cli_exe).unwrap()
        );
        assert_eq!(
            std::fs::canonicalize(info.app_bundle.as_ref().unwrap()).unwrap(),
            std::fs::canonicalize(root.join("Rewind.app")).unwrap()
        );
        assert!(info.sdk_dir.is_some());
        assert!(info.python_sdk_dir.is_some());
        assert!(info.proto_file.is_some());
        assert!(info.fonts_dir.is_some());
        assert!(info.guest_dir.is_some());

        // Explicit REWIND_BIN wins over sibling CLI.
        let overridden = BundleInfo::from_paths(Some(&app_exe), Some(OsString::from("/opt/rewind")));
        assert!(!overridden.bundled_cli);
        assert_eq!(overridden.rewind_bin, OsString::from("/opt/rewind"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn discovery_file_verifies_ownership_on_cleanup() {
        let root = std::env::temp_dir().join(format!(
            "rewind-app-disc-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let disc = root.join("api.json");
        let sock = root.join("rewind.sock");
        let bundle = BundleInfo::default();

        assert!(native::write_discovery_file(
            &disc,
            &sock,
            &format!("unix://{}", sock.display()),
            4242,
            &bundle,
        ));
        assert!(disc.is_file());

        // Different owner PID must not delete our api.json.
        native::remove_owned_discovery_file(&disc, 9999);
        assert!(disc.is_file());

        // Matching owner PID removes it cleanly.
        native::remove_owned_discovery_file(&disc, 4242);
        assert!(!disc.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn resolve_socket_path_makes_relative_paths_absolute_and_probe_detects_foreign_sockets() {
        let resolved = resolve_socket_path(Some(PathBuf::from("relative-api.sock")));
        assert!(resolved.is_absolute(), "expected absolute path: {resolved:?}");
        assert!(resolved.ends_with("relative-api.sock"));

        let sock = PathBuf::from(format!("/tmp/rwd-foreign-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let acceptor = std::thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                use std::io::Write as _;
                let _ = conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            }
        });
        assert_eq!(native::probe_socket(&sock), native::SocketProbe::ForeignOccupied);
        let _ = acceptor.join();
        let _ = std::fs::remove_file(&sock);
    }
}
