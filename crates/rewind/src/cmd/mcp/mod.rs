//! Local Model Context Protocol (MCP) server over stdio (`rewind mcp`).
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout and exposes every
//! non-hidden `rewind` CLI subcommand as an MCP tool. Tool calls run as child
//! processes of the current `rewind` binary in isolated process groups with
//! `--color never --errors json`, forwarding monotonic replay/search progress
//! to MCP `notifications/progress` and managing long-lived `cluster inspect`,
//! `cluster serve`, and `gdb --listen` sessions cleanly.

mod exec;
mod sessions;
mod tools;

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use exec::{ActiveRequests, ProgressCallback, RegisterError, RequestGuard, run_cli};
use sessions::SessionManager;
use tools::{ToolAction, build_action, catalog, error_result, format_cli_result, ok_result};

/// Supported MCP protocol revisions (newest first).
const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Fallback protocol version negotiated when a client sends an unknown version.
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

/// Maximum concurrent in-flight tool calls admitted at once.
const MAX_CONCURRENT_REQUESTS: usize = 32;

/// Maximum bytes accepted for a single newline-delimited JSON-RPC input frame (4 MiB).
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Maximum buffered input frame bytes queued ahead of the dispatcher (4 MiB).
const MAX_QUEUED_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of queued input frames buffered ahead of the dispatcher.
const MAX_QUEUED_FRAMES: usize = 4096;

/// Per-entry accounting overhead charged for each queued input frame.
const QUEUE_ENTRY_OVERHEAD: usize = 64;

/// Maximum JSON-RPC items admitted in a single batch array.
const MAX_BATCH_ITEMS: usize = 64;

/// Maximum accumulated response bytes buffered for a single JSON-RPC batch (8 MiB).
const MAX_BATCH_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Per-item compact-outcome reserve (bytes above serialized request ID length)
/// so every completed batch item (including newly created session handles or
/// written paths) always fits in the batch response array.
const COMPACT_BATCH_RESERVE_OVERHEAD: usize = 512;

/// Signal number that triggered graceful MCP server shutdown (0 = none).
static SHUTDOWN_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Non-blocking pipe write descriptor awakened by `on_shutdown_signal` (-1 = inactive).
static SHUTDOWN_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_shutdown_signal(sig: i32) {
    let _ = SHUTDOWN_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    let fd = SHUTDOWN_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = [1u8];
        // SAFETY: `write` is async-signal-safe and `fd` remains open and
        // non-blocking until `SignalSetup::drop` restores `SIG_DFL`.
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), byte.len());
        }
    }
}

fn make_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid two-element buffer for `pipe`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fds[0]` and `fds[1]` are fresh, exclusively owned descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `fds[1]` is a fresh, exclusively owned descriptor.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
        // SAFETY: setting `FD_CLOEXEC` and `O_NONBLOCK` on our newly created
        // pipe descriptors so neither signal/wake writes nor non-blocking
        // drains can block.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }
    Ok((read_fd, write_fd))
}

struct SignalSetup {
    wake_read: Arc<OwnedFd>,
    wake_write: Arc<OwnedFd>,
}

impl SignalSetup {
    fn install() -> Result<Self> {
        let (wake_read, wake_write) = make_wake_pipe().context("creating shutdown wake pipe")?;
        let wake_read = Arc::new(wake_read);
        let wake_write = Arc::new(wake_write);
        SHUTDOWN_SIGNAL.store(0, Ordering::SeqCst);
        SHUTDOWN_WAKE_FD.store(wake_write.as_raw_fd(), Ordering::SeqCst);

        // Ignore SIGPIPE so a client closing stdout yields EPIPE on write
        // instead of killing the server before `ShutdownGuard` runs.
        // SAFETY: ignoring `SIGPIPE` is process-safe and standard for servers.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }

        for sig in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: installing an async-signal-safe handler with zero flags
            // (no `SA_RESTART`) that only stores an atomic and writes one byte.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_shutdown_signal as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error())
                        .with_context(|| format!("installing signal handler for signal {sig}"));
                }
            }
        }

        Ok(Self {
            wake_read,
            wake_write,
        })
    }
}

impl Drop for SignalSetup {
    fn drop(&mut self) {
        // Restore default handlers BEFORE disarming and closing the wake pipe
        // so the signal handler can never observe a closed descriptor.
        for sig in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: restoring `SIG_DFL` for standard termination signals.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
            }
        }
        SHUTDOWN_WAKE_FD.store(-1, Ordering::SeqCst);
    }
}

/// Buffered reader over stdin that wakes immediately on SIGTERM, SIGINT, or
/// broken stdout pipe regardless of which thread receives the signal.
struct PollStdinReader {
    stdin_fd: RawFd,
    wake_read: Arc<OwnedFd>,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
}

impl PollStdinReader {
    fn new(stdin_fd: RawFd, wake_read: Arc<OwnedFd>) -> Self {
        Self {
            stdin_fd,
            wake_read,
            buf: vec![0u8; 8192],
            pos: 0,
            len: 0,
        }
    }
}

impl Read for PollStdinReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let avail = self.fill_buf()?;
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for PollStdinReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.pos < self.len {
            return Ok(&self.buf[self.pos..self.len]);
        }
        loop {
            if SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                return Ok(&[]);
            }
            let mut fds = [
                libc::pollfd {
                    fd: self.stdin_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` has length 2; `stdin_fd` stays open until the
            // reader thread is joined, and `wake_read` is owned by `Arc<OwnedFd>`.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
            if ready < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if fds[1].revents != 0 || SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                return Ok(&[]);
            }
            if fds[0].revents & libc::POLLNVAL != 0 {
                return Ok(&[]);
            }
            // SAFETY: reading into our owned buffer from `stdin_fd`.
            let n =
                unsafe { libc::read(self.stdin_fd, self.buf.as_mut_ptr().cast(), self.buf.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            let count = n as usize;
            self.pos = 0;
            self.len = count;
            return Ok(&self.buf[..count]);
        }
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.len);
    }
}

fn drain_nonblocking(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: draining our owned non-blocking wake pipe descriptor.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

/// Interruptible stdout writer that polls `[stdout_fd: POLLOUT,
/// shutdown_wake_read: POLLIN, eof_wake_read: POLLIN]` before writing
/// POSIX-atomic pipe chunks (`<= 512` bytes). Because input EOF and input-queue
/// saturation are signalled independently by the `mcp-stdin-reader` thread,
/// pipes, half-closed Unix sockets, regular files, and full-queue bursts all
/// trigger the 250ms drain grace instead of deadlocking synchronous writes.
struct PollStdoutWriter {
    stdout_fd: RawFd,
    shutdown_wake_read: Arc<OwnedFd>,
    eof_wake_read: Arc<OwnedFd>,
    stdin_eof: Arc<AtomicBool>,
    reader_blocked: Arc<AtomicBool>,
}

impl PollStdoutWriter {
    fn new(
        stdout_fd: RawFd,
        shutdown_wake_read: Arc<OwnedFd>,
        eof_wake_read: Arc<OwnedFd>,
        stdin_eof: Arc<AtomicBool>,
        reader_blocked: Arc<AtomicBool>,
    ) -> Self {
        Self {
            stdout_fd,
            shutdown_wake_read,
            eof_wake_read,
            stdin_eof,
            reader_blocked,
        }
    }
}

impl Write for PollStdoutWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        const CHUNK: usize = 512;
        const STALLED_WRITE_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
        if buf.is_empty() {
            return Ok(0);
        }
        let mut stalled_since: Option<std::time::Instant> = None;
        loop {
            if SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "server shutting down",
                ));
            }
            let input_stalled = self.stdin_eof.load(Ordering::Acquire)
                || self.reader_blocked.load(Ordering::Acquire);
            if input_stalled {
                stalled_since.get_or_insert_with(std::time::Instant::now);
            } else {
                stalled_since = None;
            }
            let (nfds, timeout_ms) = match stalled_since {
                Some(since) => {
                    let rem = STALLED_WRITE_GRACE.saturating_sub(since.elapsed());
                    if rem.is_zero() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "stdout pipe remained full while input reached EOF or queue capacity",
                        ));
                    }
                    (2usize, rem.as_millis().clamp(1, i32::MAX as u128) as i32)
                }
                None => (3usize, -1),
            };
            let mut fds = [
                libc::pollfd {
                    fd: self.stdout_fd,
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.shutdown_wake_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.eof_wake_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` has length 3 (`nfds <= 3`); `stdout_fd` stays open
            // for the writer's lifetime and both wake descriptors are owned by
            // `Arc<OwnedFd>`.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms) };
            if ready < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if fds[1].revents != 0 || SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "server shutting down",
                ));
            }
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "stdout pipe closed",
                ));
            }
            if fds[0].revents & libc::POLLOUT == 0 {
                if nfds == 3 && fds[2].revents != 0 {
                    drain_nonblocking(self.eof_wake_read.as_raw_fd());
                }
                continue;
            }
            let to_write = buf.len().min(CHUNK);
            // SAFETY: writing `to_write` bytes from `buf` to `stdout_fd`.
            let n = unsafe { libc::write(self.stdout_fd, buf.as_ptr().cast(), to_write) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// JSON-RPC 2.0 standard error codes.
const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;
const ERR_SERVER_BUSY: i64 = -32000;

const SERVER_INSTRUCTIONS: &str = "\
Rewind VM local MCP server exposing the full rewind CLI for deterministic Linux \
VM recording, multi-node cluster simulation, time-travel inspection, replay, \
forking, diffing, blaming, and coverage-guided exploration. \
Most tools return structured JSON by default (pass json=false for plain text). \
Read-only tools (cat, time, ls, show, diff, etc.) never write host files; use \
cat_export, time_perfetto, cluster_pcap, cluster_video, and export for host \
file exports. Use cluster_inspect_start/stop, cluster_serve_start/stop, and \
gdb_listen_start/stop to manage long-lived sessions.";

/// The arguments of `rewind mcp`.
#[derive(clap::Args, Debug)]
pub(crate) struct McpArgs {
    /// Base directory for resolving relative host paths in tool arguments
    /// (defaults to the current working directory).
    #[arg(long, value_name = "DIR")]
    pub(crate) workdir: Option<PathBuf>,
}

/// Entry point for `rewind mcp`.
pub(crate) fn serve(args: McpArgs) -> Result<ExitCode> {
    let workdir = match args.workdir {
        Some(dir) => {
            if dir.is_absolute() {
                dir
            } else {
                std::env::current_dir()
                    .context("reading current directory")?
                    .join(dir)
            }
        }
        None => std::env::current_dir().context("reading current directory")?,
    };
    let exe = std::env::current_exe().context("locating current rewind executable")?;
    let signals = SignalSetup::install()?;
    let (eof_wake_read, eof_wake_write) = make_wake_pipe().context("creating EOF wake pipe")?;
    let eof_wake_read = Arc::new(eof_wake_read);
    let eof_wake_write = Arc::new(eof_wake_write);
    let stdin_eof = Arc::new(AtomicBool::new(false));
    let reader_blocked = Arc::new(AtomicBool::new(false));
    let reader = PollStdinReader::new(libc::STDIN_FILENO, Arc::clone(&signals.wake_read));
    let writer = PollStdoutWriter::new(
        libc::STDOUT_FILENO,
        Arc::clone(&signals.wake_read),
        eof_wake_read,
        Arc::clone(&stdin_eof),
        Arc::clone(&reader_blocked),
    );
    let sessions = SessionManager::new()?;
    serve_io_with_sessions(
        reader,
        writer,
        exe,
        workdir,
        sessions,
        IoWakeWiring {
            shutdown_wake_write: Some(Arc::clone(&signals.wake_write)),
            eof_wake_write: Some(eof_wake_write),
            stdin_eof,
            reader_blocked,
        },
    )?;
    let sig = SHUTDOWN_SIGNAL.load(Ordering::Acquire);
    drop(signals);
    if sig > 0 {
        Ok(ExitCode::from(128u8.saturating_add(sig as u8)))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionPhase {
    Uninitialized,
    Initialized { protocol_version: &'static str },
}

#[derive(Clone)]
struct ServerContext {
    exe: PathBuf,
    workdir: PathBuf,
    tool_names: Arc<HashSet<&'static str>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    active: Arc<ActiveRequests>,
    sessions: Arc<SessionManager>,
    disconnected: Arc<AtomicBool>,
    wake_write: Option<Arc<OwnedFd>>,
    input_queue: Option<Arc<InputQueue>>,
}

impl ServerContext {
    fn mark_disconnected(&self) {
        if !self.disconnected.swap(true, Ordering::AcqRel) {
            self.active.cancel_all();
            if let Some(ref queue) = self.input_queue {
                queue.close();
            }
            if let Some(ref fd) = self.wake_write {
                let byte = [1u8];
                // SAFETY: `fd` is a live non-blocking pipe write descriptor
                // owned by `Arc<OwnedFd>`.
                unsafe {
                    libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), byte.len());
                }
            }
        }
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    fn send(&self, message: &Value) {
        if self.is_disconnected() {
            return;
        }
        let Ok(line) = serde_json::to_string(message) else {
            return;
        };
        let mut out = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if writeln!(out, "{line}").is_err() || out.flush().is_err() {
            drop(out);
            self.mark_disconnected();
        }
    }

    fn send_progress(&self, token: &Value, progress: u64, message: String) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": token,
                "progress": progress,
                "message": message,
            },
        }));
    }
}

/// Destination for one JSON-RPC response: either immediate standalone frame or
/// collected into a JSON-RPC batch response array.
#[derive(Clone)]
enum ResponseSink {
    Single(ServerContext),
    Batch(Arc<BatchCollector>),
}

impl ResponseSink {
    fn send_result(&self, id: Value, result: Value) {
        self.send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
    }

    fn send_error(&self, id: Value, code: i64, message: impl Into<String>) {
        self.send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into(),
            }
        }));
    }

    fn send_value(&self, msg: Value) {
        match self {
            ResponseSink::Single(ctx) => ctx.send(&msg),
            ResponseSink::Batch(batch) => batch.push(msg),
        }
    }
}

struct BatchState {
    pending: usize,
    sealed: bool,
    accumulated_bytes: usize,
    remaining_reserve: usize,
    max_bytes: usize,
    responses: Vec<Value>,
}

struct BatchCollector {
    ctx: ServerContext,
    state: Mutex<BatchState>,
}

/// Counting writer that enforces a byte budget during `serde_json::to_writer`
/// without allocating the full serialized string.
struct BudgetCounter {
    count: usize,
    limit: usize,
}

impl Write for BudgetCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.count.saturating_add(buf.len());
        if next > self.limit {
            return Err(std::io::Error::other("batch byte budget exceeded"));
        }
        self.count = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Measures the exact compact JSON byte length of `val` only if it fits within
/// `limit`, returning `None` immediately once serialization would exceed it.
fn serialized_len_within(val: &Value, limit: usize) -> Option<usize> {
    let mut counter = BudgetCounter { count: 0, limit };
    serde_json::to_writer(&mut counter, val)
        .ok()
        .map(|()| counter.count)
}

fn compact_reserve_for_id(id: Option<&Value>) -> usize {
    let id_len = id
        .and_then(|v| serialized_len_within(v, MAX_FRAME_BYTES))
        .unwrap_or(4)
        .max(4);
    id_len.saturating_add(COMPACT_BATCH_RESERVE_OVERHEAD)
}

/// Replaces an oversized single response inside a batch with a method-aware
/// compact outcome measured against `budget` (excluding the array delimiter):
/// - JSON-RPC errors keep their `id` and `error.code`.
/// - Tool results (`result.isError: bool`) keep `id`, `isError`, and as much
///   handle/path metadata (`session_id`, `exit_code`, `pid`, `kind`,
///   `written_path`) as fits inside `budget`, stripping optional fields in
///   reverse priority order when JSON escaping would push the item over budget.
/// - Non-tool results (such as `tools/list`, whose schema requires `tools`)
///   become a per-ID JSON-RPC error instead of a schema-invalid success object.
fn compact_batch_response(response: &Value, budget: usize) -> (Value, usize) {
    let id = response.get("id").cloned().unwrap_or(Value::Null);
    let compact_error = |code: i64, msg: &str| -> (Value, usize) {
        let candidate = json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "error": {
                "code": code,
                "message": msg,
            }
        });
        if let Some(len) = serialized_len_within(&candidate, budget) {
            return (candidate, len);
        }
        let minimal = json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "error": {
                "code": code,
                "message": "truncated",
            }
        });
        let len = serialized_len_within(&minimal, usize::MAX).unwrap_or(0);
        (minimal, len)
    };

    if let Some(err) = response.get("error").and_then(Value::as_object) {
        let code = err
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(ERR_INTERNAL);
        return compact_error(code, "[batch response truncated to fit batch size limit]");
    }
    let Some(result_obj) = response.get("result").and_then(Value::as_object) else {
        return compact_error(
            ERR_INTERNAL,
            "response exceeds batch size limit; invoke outside a batch",
        );
    };
    let Some(is_error) = result_obj.get("isError").and_then(Value::as_bool) else {
        return compact_error(
            ERR_INTERNAL,
            "response exceeds batch size limit; invoke outside a batch",
        );
    };
    let mut structured = Map::new();
    structured.insert("batch_truncated".into(), json!(true));
    structured.insert("is_error".into(), json!(is_error));
    if let Some(sc) = result_obj
        .get("structuredContent")
        .and_then(Value::as_object)
    {
        if let Some(code) = sc.get("exit_code").and_then(Value::as_i64) {
            structured.insert("exit_code".into(), json!(code));
        }
        if let Some(sid) = sc.get("session_id").and_then(Value::as_str)
            && sid.len() <= 64
        {
            structured.insert("session_id".into(), json!(sid));
        }
        if let Some(kind) = sc.get("kind").and_then(Value::as_str)
            && kind.len() <= 48
        {
            structured.insert("kind".into(), json!(kind));
        }
        if let Some(pid) = sc.get("pid").and_then(Value::as_u64) {
            structured.insert("pid".into(), json!(pid));
        }
        if let Some(path) = sc.get("written_path").and_then(Value::as_str)
            && path.len() <= 160
        {
            structured.insert("written_path".into(), json!(path));
        }
    }

    let build_tool = |sc: &Map<String, Value>, text: &str| -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "result": {
                "content": [{ "type": "text", "text": text }],
                "structuredContent": Value::Object(sc.clone()),
                "isError": is_error,
            }
        })
    };

    const FULL_TEXT: &str = "[batch response truncated to fit batch size limit]";
    let candidate = build_tool(&structured, FULL_TEXT);
    if let Some(len) = serialized_len_within(&candidate, budget) {
        return (candidate, len);
    }

    // Drop optional metadata fields one by one until the serialized compact
    // response fits inside `budget`, keeping `session_id` last so callers can
    // still stop newly started sessions whenever possible.
    for key in ["written_path", "kind", "pid", "exit_code", "session_id"] {
        if structured.remove(key).is_some() {
            let candidate = build_tool(&structured, FULL_TEXT);
            if let Some(len) = serialized_len_within(&candidate, budget) {
                return (candidate, len);
            }
        }
    }

    let minimal = build_tool(&structured, "[truncated]");
    let len = serialized_len_within(&minimal, usize::MAX).unwrap_or(0);
    (minimal, len)
}

impl BatchCollector {
    fn new(ctx: ServerContext, expected_responses: usize, total_reserve: usize) -> Arc<Self> {
        Self::with_limit(
            ctx,
            MAX_BATCH_RESPONSE_BYTES,
            expected_responses,
            total_reserve,
        )
    }

    fn with_limit(
        ctx: ServerContext,
        max_bytes: usize,
        expected_responses: usize,
        total_reserve: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            state: Mutex::new(BatchState {
                pending: expected_responses,
                sealed: false,
                accumulated_bytes: 2,
                remaining_reserve: total_reserve,
                max_bytes,
                responses: Vec::with_capacity(expected_responses),
            }),
        })
    }

    fn take_ready_payload(st: &mut BatchState) -> Option<Value> {
        if !st.sealed || st.pending != 0 || st.responses.is_empty() {
            return None;
        }
        Some(Value::Array(std::mem::take(&mut st.responses)))
    }

    fn push(&self, response: Value) {
        let item_reserve = compact_reserve_for_id(response.get("id"));
        let flush_payload = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending = st.pending.saturating_sub(1);
            st.remaining_reserve = if st.pending == 0 {
                0
            } else {
                st.remaining_reserve.saturating_sub(item_reserve)
            };
            let available = st
                .max_bytes
                .saturating_sub(st.accumulated_bytes)
                .saturating_sub(st.remaining_reserve);
            let item_budget = available.saturating_sub(1);
            let (chosen, chosen_len) =
                if let Some(full_len) = serialized_len_within(&response, item_budget) {
                    (response, full_len)
                } else {
                    compact_batch_response(&response, item_budget)
                };
            st.accumulated_bytes = st.accumulated_bytes.saturating_add(chosen_len + 1);
            st.responses.push(chosen);
            Self::take_ready_payload(&mut st)
        };
        if let Some(payload) = flush_payload {
            self.ctx.send(&payload);
        }
    }

    fn seal(&self) {
        let flush_payload = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.sealed = true;
            Self::take_ready_payload(&mut st)
        };
        if let Some(payload) = flush_payload {
            self.ctx.send(&payload);
        }
    }
}

enum QueuedInput {
    Frame(FrameRead),
    ReadErr(std::io::Error),
}

struct InputQueueState {
    items: VecDeque<(QueuedInput, usize)>,
    queued_bytes: usize,
    eof: bool,
    closed: bool,
}

/// Bounded queue connecting the dedicated `mcp-stdin-reader` thread to the
/// dispatcher so input EOF and queue saturation (pipes, half-closed Unix
/// sockets, regular files, and large request bursts) are reported immediately
/// even while the dispatcher is blocked writing to stdout.
struct InputQueue {
    state: Mutex<InputQueueState>,
    cv: Condvar,
    stdin_eof: Arc<AtomicBool>,
    reader_blocked: Arc<AtomicBool>,
    eof_wake_write: Option<Arc<OwnedFd>>,
}

impl InputQueue {
    fn new(
        stdin_eof: Arc<AtomicBool>,
        reader_blocked: Arc<AtomicBool>,
        eof_wake_write: Option<Arc<OwnedFd>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(InputQueueState {
                items: VecDeque::new(),
                queued_bytes: 0,
                eof: false,
                closed: false,
            }),
            cv: Condvar::new(),
            stdin_eof,
            reader_blocked,
            eof_wake_write,
        })
    }

    fn write_eof_wake(&self) {
        if let Some(ref fd) = self.eof_wake_write {
            let byte = [1u8];
            // SAFETY: `fd` is a live non-blocking pipe write descriptor
            // owned by `Arc<OwnedFd>`.
            unsafe {
                libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), byte.len());
            }
        }
    }

    fn signal_eof_wake(&self) {
        if !self.stdin_eof.swap(true, Ordering::AcqRel) {
            self.write_eof_wake();
        }
    }

    fn set_reader_blocked(&self, blocked: bool) {
        if blocked {
            if !self.reader_blocked.swap(true, Ordering::AcqRel) {
                self.write_eof_wake();
            }
        } else {
            self.reader_blocked.store(false, Ordering::Release);
        }
    }

    fn push(&self, item: QueuedInput, size: usize) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !st.closed
            && !st.items.is_empty()
            && (st.items.len() >= MAX_QUEUED_FRAMES
                || st.queued_bytes.saturating_add(size) > MAX_QUEUED_FRAME_BYTES)
        {
            self.set_reader_blocked(true);
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        self.set_reader_blocked(false);
        if st.closed {
            return false;
        }
        st.items.push_back((item, size));
        st.queued_bytes = st.queued_bytes.saturating_add(size);
        self.cv.notify_all();
        true
    }

    fn mark_eof(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.eof = true;
        drop(st);
        self.signal_eof_wake();
        self.cv.notify_all();
    }

    fn push_err_and_eof(&self, err: std::io::Error) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.closed {
            st.items.push_back((QueuedInput::ReadErr(err), 0));
        }
        st.eof = true;
        drop(st);
        self.signal_eof_wake();
        self.cv.notify_all();
    }

    fn pop(&self) -> Option<QueuedInput> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.closed {
                return None;
            }
            if let Some((item, size)) = st.items.pop_front() {
                st.queued_bytes = st.queued_bytes.saturating_sub(size);
                self.cv.notify_all();
                return Some(item);
            }
            if st.eof {
                return None;
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn is_eof(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.eof
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        self.cv.notify_all();
    }
}

/// Optional wake pipes and EOF/saturation signals shared between the stdin
/// reader thread, stdout writer, and shutdown path.
struct IoWakeWiring {
    shutdown_wake_write: Option<Arc<OwnedFd>>,
    eof_wake_write: Option<Arc<OwnedFd>>,
    stdin_eof: Arc<AtomicBool>,
    reader_blocked: Arc<AtomicBool>,
}

impl Default for IoWakeWiring {
    fn default() -> Self {
        Self {
            shutdown_wake_write: None,
            eof_wake_write: None,
            stdin_eof: Arc::new(AtomicBool::new(false)),
            reader_blocked: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// RAII guard guaranteeing the stdin reader thread, in-flight workers, blocked
/// stdout writers, and managed sessions are always cancelled, joined, and
/// reaped on every exit path. Call `finish()` explicitly to propagate session
/// reap errors; `Drop` runs the same cleanup best-effort on early returns or
/// panics.
struct ShutdownGuard {
    ctx: ServerContext,
    input_queue: Arc<InputQueue>,
    stdin_reader: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
    finished: bool,
}

impl ShutdownGuard {
    fn run_cleanup(&mut self) -> Result<()> {
        self.ctx.active.cancel_all();
        // If shutdown was caused by a signal, broken stdout, or early abort
        // before normal stdin EOF, wake both PollStdinReader and
        // PollStdoutWriter immediately. On normal stdin EOF, allow a short
        // grace window for already-finished workers to flush their final
        // response before forcing stdout disconnect.
        if SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0
            || self.ctx.is_disconnected()
            || !self.input_queue.is_eof()
        {
            self.ctx.mark_disconnected();
        } else if !self.workers.is_empty() {
            let flush_deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
            while std::time::Instant::now() < flush_deadline {
                if self.workers.iter().all(JoinHandle::is_finished) {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(5));
            }
            if !self.workers.iter().all(JoinHandle::is_finished) {
                self.ctx.mark_disconnected();
            }
        }
        self.input_queue.close();
        if let Some(handle) = self.stdin_reader.take() {
            let _ = handle.join();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        self.ctx.sessions.shutdown()
    }

    fn finish(mut self) -> Result<()> {
        self.finished = true;
        self.run_cleanup()
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            self.ctx.mark_disconnected();
            let _ = self.run_cleanup();
        }
    }
}

enum FrameRead {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

/// Reads one newline-delimited frame bounded to `max_bytes`. Oversized or
/// invalid UTF-8 frames are drained to the next newline and reported as
/// recoverable frame errors instead of terminating the server or OOMing.
fn read_bounded_frame(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<FrameRead> {
    let mut bytes = Vec::new();
    let mut too_long = false;
    let mut saw_any = false;

    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            if !saw_any {
                return Ok(FrameRead::Eof);
            }
            break;
        }
        saw_any = true;
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !too_long {
                if bytes.len() + pos > max_bytes {
                    too_long = true;
                } else {
                    bytes.extend_from_slice(&available[..pos]);
                }
            }
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if !too_long {
            if bytes.len() + len > max_bytes {
                too_long = true;
                bytes.clear();
            } else {
                bytes.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }

    if too_long {
        return Ok(FrameRead::TooLong);
    }
    if bytes.ends_with(b"\r") {
        bytes.pop();
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(FrameRead::Line(s)),
        Err(_) => Ok(FrameRead::InvalidUtf8),
    }
}

/// Runs the newline-delimited JSON-RPC 2.0 MCP server loop over arbitrary
/// reader/writer streams.
#[cfg(test)]
fn serve_io<R: BufRead + Send + 'static, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    exe: PathBuf,
    workdir: PathBuf,
) -> Result<()> {
    let sessions = SessionManager::new()?;
    serve_io_with_sessions(
        reader,
        writer,
        exe,
        workdir,
        sessions,
        IoWakeWiring::default(),
    )
}

fn serve_io_with_sessions<R: BufRead + Send + 'static, W: Write + Send + 'static>(
    mut reader: R,
    writer: W,
    exe: PathBuf,
    workdir: PathBuf,
    sessions: Arc<SessionManager>,
    wiring: IoWakeWiring,
) -> Result<()> {
    let tool_names: HashSet<&'static str> = catalog().into_iter().map(|t| t.name).collect();
    let active = ActiveRequests::new();
    let input_queue = InputQueue::new(
        wiring.stdin_eof,
        wiring.reader_blocked,
        wiring.eof_wake_write,
    );
    let ctx = ServerContext {
        exe,
        workdir,
        tool_names: Arc::new(tool_names),
        writer: Arc::new(Mutex::new(Box::new(writer))),
        active: Arc::clone(&active),
        sessions,
        disconnected: Arc::new(AtomicBool::new(false)),
        wake_write: wiring.shutdown_wake_write,
        input_queue: Some(Arc::clone(&input_queue)),
    };
    let mut shutdown = ShutdownGuard {
        ctx: ctx.clone(),
        input_queue: Arc::clone(&input_queue),
        stdin_reader: None,
        workers: Vec::new(),
        finished: false,
    };

    let reader_queue = Arc::clone(&input_queue);
    let stdin_reader = thread::Builder::new()
        .name("mcp-stdin-reader".into())
        .spawn(move || {
            loop {
                if SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                    reader_queue.close();
                    break;
                }
                match read_bounded_frame(&mut reader, MAX_FRAME_BYTES) {
                    Ok(FrameRead::Eof) => {
                        if SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                            reader_queue.close();
                        } else {
                            reader_queue.mark_eof();
                        }
                        break;
                    }
                    Ok(FrameRead::Line(s)) if s.trim().is_empty() => continue,
                    Ok(frame) => {
                        if SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                            reader_queue.close();
                            break;
                        }
                        let payload_bytes = match &frame {
                            FrameRead::Line(s) => s.len(),
                            FrameRead::TooLong | FrameRead::InvalidUtf8 | FrameRead::Eof => 0,
                        };
                        let size = payload_bytes.saturating_add(QUEUE_ENTRY_OVERHEAD);
                        if !reader_queue.push(QueuedInput::Frame(frame), size) {
                            break;
                        }
                    }
                    Err(err) => {
                        if SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                            reader_queue.close();
                        } else {
                            reader_queue.push_err_and_eof(err);
                        }
                        break;
                    }
                }
            }
        })
        .context("spawning MCP stdin reader thread")?;
    shutdown.stdin_reader = Some(stdin_reader);

    let mut phase = ConnectionPhase::Uninitialized;
    let mut read_err: Option<anyhow::Error> = None;

    loop {
        if ctx.is_disconnected() || SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
            break;
        }
        let Some(item) = input_queue.pop() else {
            break;
        };
        if ctx.is_disconnected() || SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
            break;
        }
        let frame = match item {
            QueuedInput::Frame(FrameRead::Eof) => break,
            QueuedInput::Frame(FrameRead::TooLong) => {
                ResponseSink::Single(ctx.clone()).send_error(
                    Value::Null,
                    ERR_INVALID_REQUEST,
                    format!("input frame exceeds maximum size ({MAX_FRAME_BYTES} bytes)"),
                );
                continue;
            }
            QueuedInput::Frame(FrameRead::InvalidUtf8) => {
                ResponseSink::Single(ctx.clone()).send_error(
                    Value::Null,
                    ERR_PARSE,
                    "input frame is not valid UTF-8",
                );
                continue;
            }
            QueuedInput::Frame(FrameRead::Line(s)) => s,
            QueuedInput::ReadErr(err) => {
                read_err = Some(anyhow::Error::new(err).context("reading JSON-RPC input frame"));
                break;
            }
        };

        let trimmed = frame.trim();
        if trimmed.is_empty() {
            continue;
        }
        shutdown.workers.retain(|h| !h.is_finished());

        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                ResponseSink::Single(ctx.clone()).send_error(
                    Value::Null,
                    ERR_PARSE,
                    format!("parse error: {err}"),
                );
                continue;
            }
        };

        match parsed {
            Value::Object(obj) => {
                let sink = ResponseSink::Single(ctx.clone());
                handle_message(&ctx, &mut phase, obj, &sink, &mut shutdown.workers);
            }
            Value::Array(items) => {
                let single = ResponseSink::Single(ctx.clone());
                if items.is_empty() {
                    single.send_error(
                        Value::Null,
                        ERR_INVALID_REQUEST,
                        "empty JSON-RPC batch is invalid",
                    );
                    continue;
                }
                if items.len() > MAX_BATCH_ITEMS {
                    single.send_error(
                        Value::Null,
                        ERR_INVALID_REQUEST,
                        format!("JSON-RPC batch exceeds maximum size ({MAX_BATCH_ITEMS} items)"),
                    );
                    continue;
                }
                match phase {
                    ConnectionPhase::Initialized {
                        protocol_version: "2025-03-26",
                    } => {}
                    ConnectionPhase::Uninitialized => {
                        single.send_error(
                            Value::Null,
                            ERR_INVALID_REQUEST,
                            "JSON-RPC batching requires an initialized 2025-03-26 session; send a standalone 'initialize' request first",
                        );
                        continue;
                    }
                    ConnectionPhase::Initialized { protocol_version } => {
                        single.send_error(
                            Value::Null,
                            ERR_INVALID_REQUEST,
                            format!(
                                "JSON-RPC batching is not supported in protocol version {protocol_version}"
                            ),
                        );
                        continue;
                    }
                }
                let mut expected_responses = 0usize;
                let mut total_reserve = 0usize;
                for item in &items {
                    match item {
                        Value::Object(obj) => {
                            if expects_response(obj) {
                                expected_responses += 1;
                                total_reserve = total_reserve
                                    .saturating_add(compact_reserve_for_id(obj.get("id")));
                            }
                        }
                        _ => {
                            expected_responses += 1;
                            total_reserve =
                                total_reserve.saturating_add(compact_reserve_for_id(None));
                        }
                    }
                }
                if total_reserve.saturating_add(2) > MAX_BATCH_RESPONSE_BYTES {
                    single.send_error(
                        Value::Null,
                        ERR_INVALID_REQUEST,
                        format!(
                            "JSON-RPC batch compact responses exceed maximum size ({MAX_BATCH_RESPONSE_BYTES} bytes)"
                        ),
                    );
                    continue;
                }
                let batch = BatchCollector::new(ctx.clone(), expected_responses, total_reserve);
                let sink = ResponseSink::Batch(Arc::clone(&batch));
                for item in items {
                    if ctx.is_disconnected() || SHUTDOWN_SIGNAL.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    match item {
                        Value::Object(obj) => {
                            handle_message(&ctx, &mut phase, obj, &sink, &mut shutdown.workers);
                        }
                        _ => {
                            sink.send_error(
                                Value::Null,
                                ERR_INVALID_REQUEST,
                                "batch item must be a JSON object",
                            );
                        }
                    }
                }
                batch.seal();
            }
            _ => ResponseSink::Single(ctx.clone()).send_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "JSON-RPC message must be an object",
            ),
        }
    }

    let shutdown_res = shutdown.finish();
    match (read_err, shutdown_res) {
        (Some(r), Err(s)) => Err(anyhow::anyhow!(
            "{r:#}; additionally, shutdown cleanup failed: {s:#}"
        )),
        (Some(r), Ok(())) => Err(r),
        (None, Err(s)) => Err(s),
        (None, Ok(())) => Ok(()),
    }
}

/// Whether `obj` will produce a response (either a normal request or a
/// malformed object lacking a valid notification envelope).
fn expects_response(obj: &Map<String, Value>) -> bool {
    if obj.contains_key("id") {
        return true;
    }
    let valid_jsonrpc = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    let valid_method = obj.get("method").and_then(Value::as_str).is_some();
    !(valid_jsonrpc && valid_method)
}

fn is_valid_request_id(id: &Value) -> bool {
    match id {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

fn validate_optional_object_params(
    raw_params: Option<&Value>,
    method: &str,
) -> std::result::Result<(), String> {
    match raw_params {
        None | Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(format!(
            "{method} params must be a JSON object when provided"
        )),
    }
}

fn handle_message(
    ctx: &ServerContext,
    phase: &mut ConnectionPhase,
    obj: Map<String, Value>,
    sink: &ResponseSink,
    workers: &mut Vec<JoinHandle<()>>,
) {
    let raw_id = obj.get("id").cloned();
    if let Some(ref id) = raw_id
        && !is_valid_request_id(id)
    {
        sink.send_error(
            Value::Null,
            ERR_INVALID_REQUEST,
            "JSON-RPC request 'id' must be a string or integer",
        );
        return;
    }

    let jsonrpc = obj.get("jsonrpc").and_then(Value::as_str);
    if jsonrpc != Some("2.0") {
        sink.send_error(
            raw_id.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "jsonrpc must be '2.0'",
        );
        return;
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        sink.send_error(
            raw_id.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "missing string 'method' field",
        );
        return;
    };

    let raw_params = obj.get("params");

    // Notifications (no `id` field) never receive a JSON-RPC response.
    let Some(request_id) = raw_id else {
        let params = raw_params.cloned().unwrap_or(Value::Null);
        handle_notification(ctx, method, &params);
        return;
    };

    // Reject duplicate in-flight request IDs consistently across ALL methods,
    // including immediate handlers such as `ping`, `tools/list`, and session lists.
    if ctx.active.contains(&request_key(&request_id)) {
        sink.send_error(
            request_id,
            ERR_INVALID_REQUEST,
            "a request with this id is already in flight",
        );
        return;
    }

    match method {
        "initialize" => {
            if *phase != ConnectionPhase::Uninitialized {
                sink.send_error(
                    request_id,
                    ERR_INVALID_REQUEST,
                    "server is already initialized",
                );
                return;
            }
            let params = raw_params.cloned().unwrap_or(Value::Null);
            let negotiated = match validate_initialize_params(&params) {
                Ok(v) => v,
                Err(msg) => {
                    sink.send_error(request_id, ERR_INVALID_PARAMS, msg);
                    return;
                }
            };
            *phase = ConnectionPhase::Initialized {
                protocol_version: negotiated,
            };
            sink.send_result(
                request_id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": false,
                        }
                    },
                    "serverInfo": {
                        "name": "rewind",
                        "version": rewind_core::VERSION,
                    },
                    "instructions": SERVER_INSTRUCTIONS,
                }),
            );
        }
        "ping" => {
            if let Err(msg) = validate_optional_object_params(raw_params, "ping") {
                sink.send_error(request_id, ERR_INVALID_PARAMS, msg);
                return;
            }
            sink.send_result(request_id, json!({}));
        }
        "tools/list" => {
            if *phase == ConnectionPhase::Uninitialized {
                sink.send_error(
                    request_id,
                    ERR_INVALID_REQUEST,
                    "server not initialized; call 'initialize' first",
                );
                return;
            }
            if let Err(msg) = validate_optional_object_params(raw_params, "tools/list") {
                sink.send_error(request_id, ERR_INVALID_PARAMS, msg);
                return;
            }
            let tools_json: Vec<Value> = catalog().into_iter().map(|t| t.to_mcp_json()).collect();
            sink.send_result(request_id, json!({ "tools": tools_json }));
        }
        "tools/call" => {
            if *phase == ConnectionPhase::Uninitialized {
                sink.send_error(
                    request_id,
                    ERR_INVALID_REQUEST,
                    "server not initialized; call 'initialize' first",
                );
                return;
            }
            let params = raw_params.cloned().unwrap_or(Value::Null);
            dispatch_tool_call(ctx, request_id, params, sink, workers);
        }
        _ => {
            if *phase == ConnectionPhase::Uninitialized {
                sink.send_error(
                    request_id,
                    ERR_INVALID_REQUEST,
                    "server not initialized; call 'initialize' first",
                );
                return;
            }
            sink.send_error(
                request_id,
                ERR_METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            );
        }
    }
}

fn handle_notification(ctx: &ServerContext, method: &str, params: &Value) {
    if method == "notifications/cancelled"
        && let Some(req_id) = params.get("requestId")
    {
        ctx.active.cancel(&request_key(req_id));
    }
}

fn validate_initialize_params(params: &Value) -> std::result::Result<&'static str, String> {
    let Some(obj) = params.as_object() else {
        return Err("initialize params must be a JSON object".into());
    };
    let Some(requested) = obj.get("protocolVersion").and_then(Value::as_str) else {
        return Err("initialize params must include string 'protocolVersion'".into());
    };
    if !obj.get("capabilities").is_some_and(Value::is_object) {
        return Err("initialize params must include object 'capabilities'".into());
    }
    let Some(client_info) = obj.get("clientInfo").and_then(Value::as_object) else {
        return Err("initialize params must include object 'clientInfo'".into());
    };
    if !client_info.get("name").is_some_and(Value::is_string)
        || !client_info.get("version").is_some_and(Value::is_string)
    {
        return Err("initialize clientInfo must include string 'name' and 'version'".into());
    }
    if let Some(&matched) = SUPPORTED_VERSIONS.iter().find(|&&v| v == requested) {
        Ok(matched)
    } else {
        Ok(DEFAULT_PROTOCOL_VERSION)
    }
}

fn request_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| "null".to_string())
}

fn dispatch_tool_call(
    ctx: &ServerContext,
    request_id: Value,
    params: Value,
    sink: &ResponseSink,
    workers: &mut Vec<JoinHandle<()>>,
) {
    let Some(params_obj) = params.as_object() else {
        sink.send_error(
            request_id,
            ERR_INVALID_PARAMS,
            "tools/call params must be a JSON object",
        );
        return;
    };

    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        sink.send_error(
            request_id,
            ERR_INVALID_PARAMS,
            "tools/call params must include string 'name'",
        );
        return;
    };

    if !ctx.tool_names.contains(tool_name) {
        sink.send_error(
            request_id,
            ERR_INVALID_PARAMS,
            format!("unknown tool: {tool_name}"),
        );
        return;
    }

    let args_map = match params_obj.get("arguments") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            sink.send_error(
                request_id,
                ERR_INVALID_PARAMS,
                "tools/call 'arguments' must be a JSON object",
            );
            return;
        }
    };

    let progress_token = params_obj
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|m| m.get("progressToken"))
        .filter(|v| is_valid_request_id(v))
        .cloned();

    let action = match build_action(tool_name, &args_map, &ctx.workdir) {
        Ok(a) => a,
        Err(err) => {
            sink.send_error(request_id, ERR_INVALID_PARAMS, format!("{err:#}"));
            return;
        }
    };

    // Fast in-memory session list runs immediately without consuming a worker slot.
    if let ToolAction::ListSessions { kind } = action {
        let items: Vec<Value> = ctx
            .sessions
            .list(kind)
            .into_iter()
            .map(|s| s.to_json())
            .collect();
        let structured = json!({
            "kind": kind.label(),
            "count": items.len(),
            "sessions": items,
        });
        let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
        sink.send_result(request_id, ok_result(text, structured));
        return;
    }

    // Register the request SYNCHRONOUSLY before spawning the worker so an
    // immediate `notifications/cancelled` or EOF can never miss it, and so
    // duplicate IDs and concurrency caps are enforced deterministically.
    let req_key = request_key(&request_id);
    let guard = match ctx.active.try_register(req_key, MAX_CONCURRENT_REQUESTS) {
        Ok(g) => g,
        Err(RegisterError::DuplicateId) => {
            sink.send_error(
                request_id,
                ERR_INVALID_REQUEST,
                "a request with this id is already in flight",
            );
            return;
        }
        Err(RegisterError::TooManyRequests) => {
            sink.send_error(
                request_id,
                ERR_SERVER_BUSY,
                format!(
                    "server busy: maximum concurrent requests ({MAX_CONCURRENT_REQUESTS}) reached"
                ),
            );
            return;
        }
    };

    let ctx_cloned = ctx.clone();
    let sink_cloned = sink.clone();
    let worker_id = request_id.clone();
    let spawn_res = thread::Builder::new()
        .name(format!("mcp-tool-{tool_name}"))
        .spawn(move || {
            let result = execute_action(&ctx_cloned, action, &guard, progress_token);
            sink_cloned.send_result(worker_id, result);
        });

    match spawn_res {
        Ok(handle) => workers.push(handle),
        Err(err) => {
            sink.send_error(
                request_id,
                ERR_INTERNAL,
                format!("could not spawn tool worker thread: {err}"),
            );
        }
    }
}

fn execute_action(
    ctx: &ServerContext,
    action: ToolAction,
    guard: &RequestGuard,
    progress_token: Option<Value>,
) -> Value {
    match action {
        ToolAction::RunCli {
            spec,
            output_mode,
            exit_policy,
        } => {
            let progress_cb: Option<ProgressCallback> = progress_token.map(|token| {
                let ctx_p = ctx.clone();
                Arc::new(move |done: u64, msg: String| {
                    ctx_p.send_progress(&token, done, msg);
                }) as ProgressCallback
            });
            match run_cli(&ctx.exe, &ctx.workdir, spec, guard, progress_cb) {
                Ok(output) => format_cli_result(&output, output_mode, exit_policy),
                Err(err) => {
                    let msg = format!("{err:#}");
                    error_result(&msg, json!({ "error": msg, "kind": "execution_error" }))
                }
            }
        }
        ToolAction::StartSession {
            kind,
            cli_args,
            startup_timeout,
        } => match ctx.sessions.start(
            kind,
            &ctx.exe,
            &ctx.workdir,
            &cli_args,
            startup_timeout,
            guard,
        ) {
            Ok(info) => {
                let structured = info.to_json();
                let text =
                    serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
                ok_result(text, structured)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                error_result(&msg, json!({ "error": msg, "kind": kind.label() }))
            }
        },
        ToolAction::ListSessions { kind } => {
            let items: Vec<Value> = ctx
                .sessions
                .list(kind)
                .into_iter()
                .map(|s| s.to_json())
                .collect();
            let structured = json!({
                "kind": kind.label(),
                "count": items.len(),
                "sessions": items,
            });
            let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
            ok_result(text, structured)
        }
        ToolAction::StopSession { kind, session_id } => {
            match ctx.sessions.stop(kind, &session_id, Some(guard)) {
                Ok(structured) => {
                    let text =
                        serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".into());
                    ok_result(text, structured)
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    error_result(&msg, json!({ "error": msg, "session_id": session_id }))
                }
            }
        }
    }
}

#[cfg(test)]
fn test_exe() -> PathBuf {
    std::env::current_exe().unwrap()
}

#[cfg(test)]
fn run_session_raw(input: &[u8], exe: &std::path::Path, workdir: &std::path::Path) -> Vec<Value> {
    let output_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    serve_io(
        std::io::Cursor::new(input.to_vec()),
        SharedBuf(Arc::clone(&output_buf)),
        exe.to_path_buf(),
        workdir.to_path_buf(),
    )
    .unwrap();

    let raw = String::from_utf8(output_buf.lock().unwrap().clone()).unwrap();
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect()
}

#[cfg(test)]
fn run_session_lines(
    lines: &[Value],
    exe: &std::path::Path,
    workdir: &std::path::Path,
) -> Vec<Value> {
    let mut input = String::new();
    for msg in lines {
        input.push_str(&serde_json::to_string(msg).unwrap());
        input.push('\n');
    }
    run_session_raw(input.as_bytes(), exe, workdir)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use clap::{CommandFactory, Parser};

    use super::*;
    use crate::{Cli, Command};

    fn init_msg(id: i64, version: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0.1" }
            }
        })
    }

    #[test]
    fn every_non_hidden_cli_command_and_flag_is_covered_by_mcp() {
        let cli = Cli::command();
        let tools = catalog();
        let tool_map: BTreeMap<&str, &tools::ToolDef> = tools.iter().map(|t| (t.name, t)).collect();

        // No duplicate tool names.
        assert_eq!(tool_map.len(), tools.len(), "duplicate MCP tool name");

        // Validate every tool's schema shape and read-only safety invariants.
        for tool in &tools {
            let obj = tool
                .input_schema
                .as_object()
                .unwrap_or_else(|| panic!("tool {} inputSchema must be object", tool.name));
            assert_eq!(obj.get("type").and_then(Value::as_str), Some("object"));
            let props = obj
                .get("properties")
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("tool {} missing properties", tool.name));
            if let Some(req) = obj.get("required").and_then(Value::as_array) {
                for r in req {
                    let key = r.as_str().unwrap();
                    assert!(
                        props.contains_key(key),
                        "tool {} lists required key {key:?} absent from properties",
                        tool.name
                    );
                }
            }
            if tool.read_only {
                for host_write_key in ["output", "output_path", "perfetto", "minimize_out"] {
                    assert!(
                        !props.contains_key(host_write_key),
                        "read-only tool {} must not accept host-write param {host_write_key:?}",
                        tool.name
                    );
                }
                assert!(
                    !matches!(
                        tool.name,
                        "gdb" | "gdb_listen_start" | "blame_memory" | "shell" | "open"
                    ),
                    "tool {} must not be advertised as read_only",
                    tool.name
                );
            }
            if matches!(
                tool.name,
                "gdb" | "gdb_listen_start" | "blame_memory" | "cluster_check" | "cluster_explore"
            ) {
                assert!(
                    tool.destructive,
                    "tool {} can execute host commands or overwrite host files and must set destructive=true",
                    tool.name
                );
            }
        }

        // Map each non-hidden top-level CLI subcommand to its MCP tool(s) with
        // ZERO flag exemptions for ordinary commands.
        for sub in cli.get_subcommands() {
            if sub.is_hide_set() {
                continue;
            }
            let name = sub.get_name();
            if name == "mcp" || name == "help" {
                continue;
            }
            match name {
                "cluster" => {
                    for csub in sub.get_subcommands() {
                        if csub.is_hide_set() || csub.get_name() == "help" {
                            continue;
                        }
                        let cname = csub.get_name();
                        let mcp_name = match cname {
                            "inspect" => "cluster_inspect_start".to_string(),
                            "serve" => "cluster_serve_start".to_string(),
                            other => format!("cluster_{other}"),
                        };
                        let tool = tool_map.get(mcp_name.as_str()).unwrap_or_else(|| {
                            panic!("missing MCP tool {mcp_name:?} for `rewind cluster {cname}`")
                        });
                        // Managed sessions always inject `--json` and
                        // `--exit-on-stdin-eof` internally.
                        let skip: &[&str] = match cname {
                            "inspect" => &["json", "exit_on_stdin_eof"],
                            "serve" => &["exit_on_stdin_eof"],
                            _ => &[],
                        };
                        assert_flags_covered(csub, &[tool], skip);
                    }
                }
                "pmu" => {
                    for psub in sub.get_subcommands() {
                        if psub.is_hide_set() || psub.get_name() == "help" {
                            continue;
                        }
                        let pname = psub.get_name();
                        let mcp_name = format!("pmu_{pname}");
                        assert!(
                            tool_map.contains_key(mcp_name.as_str()),
                            "missing MCP tool {mcp_name:?} for `rewind pmu {pname}`"
                        );
                    }
                }
                "blame" => {
                    let t_file = tool_map.get("blame_file").expect("blame_file tool");
                    let t_mem = tool_map.get("blame_memory").expect("blame_memory tool");
                    assert_flags_covered(sub, &[t_file, t_mem], &["targets"]);
                }
                "cat" => {
                    let t_read = tool_map.get("cat").expect("cat tool");
                    let t_exp = tool_map.get("cat_export").expect("cat_export tool");
                    assert_flags_covered(sub, &[t_read, t_exp], &[]);
                }
                "time" => {
                    let t_read = tool_map.get("time").expect("time tool");
                    let t_perf = tool_map.get("time_perfetto").expect("time_perfetto tool");
                    assert_flags_covered(sub, &[t_read, t_perf], &[]);
                }
                "gdb" => {
                    let t_batch = tool_map.get("gdb").expect("gdb tool");
                    let t_listen = tool_map
                        .get("gdb_listen_start")
                        .expect("gdb_listen_start tool");
                    assert_flags_covered(sub, &[t_batch, t_listen], &[]);
                }
                other => {
                    let tool = tool_map.get(other).unwrap_or_else(|| {
                        panic!("missing MCP tool {other:?} for `rewind {other}`")
                    });
                    assert_flags_covered(sub, &[tool], &[]);
                }
            }
        }
    }

    fn assert_flags_covered(cmd: &clap::Command, tools: &[&tools::ToolDef], skip_ids: &[&str]) {
        let mut all_props: BTreeSet<&str> = BTreeSet::new();
        for tool in tools {
            if let Some(props) = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
            {
                for key in props.keys() {
                    all_props.insert(key.as_str());
                }
            }
        }

        for arg in cmd.get_arguments() {
            if arg.is_hide_set() || arg.is_global_set() {
                continue;
            }
            let id = arg.get_id().as_str();
            if id == "help" || id == "version" || skip_ids.contains(&id) {
                continue;
            }
            let normalized = id.replace('-', "_");
            let candidate = match (cmd.get_name(), normalized.as_str()) {
                ("check", "show_where") => "where",
                ("check", "properties") => "properties",
                _ => normalized.as_str(),
            };
            assert!(
                all_props.contains(candidate),
                "CLI command `{}` arg `{id}` (expected MCP property `{candidate}`) is missing from MCP tool schema(s): {:?}",
                cmd.get_name(),
                tools.iter().map(|t| t.name).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn every_mcp_tool_builds_valid_clap_argv_and_preserves_hyphen_values() {
        let workdir = Path::new("/tmp/mcp-work");
        let cases: &[(&str, Value)] = &[
            (
                "run",
                json!({
                    "root": "rootfs",
                    "argv": ["--help", "-v"],
                    "env": ["A=-1"],
                    "cwd": "/work",
                    "tty": true,
                    "seed": 7,
                    "schedule": 3,
                    "schedule_from": 10,
                    "schedule_until": 500,
                    "stall_max": "50ms",
                    "cpu": "v3",
                    "clock": "exits",
                    "mem": 512,
                    "cores": 2,
                    "epoch": 1700000000,
                    "name": "--weird-name",
                    "quiet": true,
                    "no_keyframes": true,
                    "timeout": 30,
                    "kernel_args": "loglevel=7",
                    "json": true
                }),
            ),
            (
                "nix",
                json!({
                    "installable": "nixpkgs#hello",
                    "compare_with": ["https://cache.nixos.org"],
                    "no_compare": false,
                    "clock": "exits",
                    "json": true
                }),
            ),
            (
                "build",
                json!({ "description": "build.json", "external_builder": true }),
            ),
            (
                "check",
                json!({
                    "installable": "nixpkgs#hello",
                    "schedules": 8,
                    "seeds": 2,
                    "dirents": 1,
                    "properties": ["same-outcome", "no-crash"],
                    "properties_file": "props.txt",
                    "all": true,
                    "no_narrow": true,
                    "jobs": 2,
                    "where": true,
                    "json": true
                }),
            ),
            (
                "fork",
                json!({
                    "run": "@",
                    "step": 10,
                    "schedule": 2,
                    "seed": 5,
                    "stall_max": "20ms",
                    "timeout": 15,
                    "json": true
                }),
            ),
            (
                "prune",
                json!({ "run": "@", "identical": true, "dry_run": true, "json": true }),
            ),
            (
                "remove",
                json!({ "runs": ["abc", "def"], "dry_run": true, "json": true }),
            ),
            ("gc", json!({ "dry_run": true, "json": true })),
            (
                "cat",
                json!({
                    "run": "abc",
                    "step": 5,
                    "path": "--help",
                    "pid": 2,
                    "node": "n1"
                }),
            ),
            (
                "cat_export",
                json!({
                    "run": "abc",
                    "step": 5,
                    "path": "-file",
                    "pid": 2,
                    "archive": "tar",
                    "output_path": "out.tar"
                }),
            ),
            (
                "files",
                json!({ "run": "abc", "step": 5, "path": "--dir", "pid": 2, "node": "n1", "json": true }),
            ),
            (
                "shell",
                json!({ "run": "abc", "step": 5, "command": "ls -la", "pid": 2, "with": ["nixpkgs#strace"], "node": "n1" }),
            ),
            (
                "gdb",
                json!({ "run": "abc", "step": 5, "pid": 2, "tid": 3, "frame": 0, "commands": ["bt", "info regs"] }),
            ),
            (
                "gdb_listen_start",
                json!({ "run": "abc", "step": 5, "pid": 2, "tid": 3, "frame": 0, "listen": "127.0.0.1:0", "gdb_args": ["-ex", "bt"] }),
            ),
            ("gdb_listen_list", json!({})),
            ("gdb_listen_stop", json!({ "session_id": "gdb-1" })),
            (
                "where",
                json!({
                    "run": "abc",
                    "step": 5,
                    "pid": 2,
                    "tid": 3,
                    "frames": 4,
                    "after_write": "0x1000",
                    "size": 8,
                    "hit": 2,
                    "json": true
                }),
            ),
            (
                "threads",
                json!({ "run": "abc", "from": 1, "to": 100, "json": true }),
            ),
            (
                "time",
                json!({ "run": "abc", "in": "-cc1", "chain": true, "lines": 20, "folded": true }),
            ),
            (
                "time_perfetto",
                json!({ "run": "abc", "perfetto": "trace.pftrace" }),
            ),
            (
                "open",
                json!({ "run": "abc", "step": 5, "compare": "def", "node": "n1" }),
            ),
            ("doctor", json!({})),
            ("pmu_status", json!({})),
            ("pmu_enable", json!({})),
            (
                "export",
                json!({ "run": "abc", "output": "a.rwd", "replayable": true, "with_answers": true }),
            ),
            ("import", json!({ "file": "a.rwd", "json": true })),
            (
                "ls",
                json!({ "limit": 5, "name": "--json", "status": "passed", "forks_of": "abc", "since": "7d", "json": true }),
            ),
            ("show", json!({ "run": "abc", "json": true })),
            ("summary", json!({ "run": "abc", "compare": "def" })),
            (
                "log",
                json!({ "run": "abc", "step": 10, "steps": true, "node": "n1" }),
            ),
            (
                "ps",
                json!({ "run": "abc", "step": 10, "all": true, "node": "n1", "json": true }),
            ),
            (
                "events",
                json!({ "run": "abc", "from": 1, "to": 50, "node": "n1", "json": true }),
            ),
            (
                "replay",
                json!({ "run": "abc", "from": 5, "bisect": true, "tries": 2, "json": true }),
            ),
            (
                "bugreport",
                json!({ "run": "abc", "output": "rep", "bisect": true, "no_run": true }),
            ),
            (
                "diff",
                json!({ "left": "abc", "right": "def", "file": "--weird", "json": true }),
            ),
            (
                "blame_file",
                json!({ "left": "abc", "right": "def", "path": "--out", "offset": 4 }),
            ),
            (
                "blame_memory",
                json!({
                    "run": "abc",
                    "at": 50,
                    "expressions": ["--help", "-x"],
                    "pid": 2,
                    "tid": 3,
                    "frame": 0,
                    "reads": true,
                    "since": 10,
                    "max": 200,
                    "json": true
                }),
            ),
            (
                "cluster_run",
                json!({
                    "spec": "cluster.json",
                    "no_keyframes": true,
                    "quiet": true,
                    "seed": 1,
                    "schedule": 2,
                    "epoch": 1700000000,
                    "cpu": "v3",
                    "clock": "exits",
                    "mem": 512,
                    "cores": 2,
                    "max_virtual_ms": 5000,
                    "nemesis": true,
                    "buggify": true,
                    "timeout": 60,
                    "json": true
                }),
            ),
            (
                "cluster_check",
                json!({
                    "command": ["python3", "test.py"],
                    "seed": 1,
                    "schedules": 4,
                    "seeds": 2,
                    "nemesis": true,
                    "buggify": true,
                    "jobs": 2,
                    "all": true,
                    "no_narrow": true,
                    "clock": "exits",
                    "json": true
                }),
            ),
            (
                "cluster_explore",
                json!({
                    "spec": "cluster.json",
                    "mode": "guided",
                    "branches": 8,
                    "time_budget": 30,
                    "sample_ms": 10,
                    "warm_ms": 50,
                    "sites_from": ["bin/app"],
                    "seed": 1,
                    "jobs": 2,
                    "nemesis": true,
                    "buggify": true,
                    "jitter_ms": 5,
                    "disk_read_latency_us": 100,
                    "disk_write_latency_us": 200,
                    "disk_flush_latency_us": 300,
                    "disk_jitter_us": 50,
                    "disk_partial_flush_ppm": 1000,
                    "disk_torn_write_ppm": 500,
                    "disk_io_error_ppm": 100,
                    "all": true,
                    "record_failure": true,
                    "minimize": true,
                    "minimize_out": "min.json",
                    "timeout": 20,
                    "epoch": 1700000000,
                    "cpu": "v3",
                    "clock": "exits",
                    "mem": 512,
                    "cores": 2,
                    "max_virtual_ms": 4000,
                    "json": true
                }),
            ),
            (
                "cluster_replay",
                json!({ "cluster": "@", "machine": "last", "json": true }),
            ),
            (
                "cluster_fork",
                json!({ "cluster": "@", "at_ms": 100, "schedule": 3, "seed": 9, "no_keyframes": true, "quiet": true }),
            ),
            ("cluster_ls", json!({ "json": true })),
            ("cluster_show", json!({ "cluster": "@", "json": true })),
            (
                "cluster_net",
                json!({ "cluster": "@", "node": "n1", "faults": true, "drops": true, "from_ms": 10, "to_ms": 200, "json": true }),
            ),
            (
                "cluster_pcap",
                json!({ "cluster": "@", "output": "cap.pcap", "node": "n1", "from_ms": 0, "to_ms": 500 }),
            ),
            (
                "cluster_video",
                json!({ "cluster": "@", "node": "n1", "output": "out.mp4", "fps": 15, "from_ms": 0, "to_ms": 500, "timestamp": true, "show_input": true }),
            ),
            (
                "cluster_frames",
                json!({ "cluster": "@", "node": "n1", "fps": 5, "max_width": 320, "no_input": true, "json": true }),
            ),
            ("cluster_remove", json!({ "clusters": ["c1", "c2"] })),
            (
                "cluster_inspect_start",
                json!({ "cluster": "@", "at_ms": 50, "forwards": ["n1:8080"], "bind": "127.0.0.1" }),
            ),
            ("cluster_inspect_list", json!({})),
            ("cluster_inspect_stop", json!({ "session_id": "inspect-1" })),
            (
                "cluster_serve_start",
                json!({ "listen": "127.0.0.1:0", "cpu": "v3", "clock": "exits" }),
            ),
            ("cluster_serve_list", json!({})),
            ("cluster_serve_stop", json!({ "session_id": "serve-1" })),
        ];

        let tested: BTreeSet<&str> = cases.iter().map(|(name, _)| *name).collect();
        for tool in catalog() {
            assert!(
                tested.contains(tool.name),
                "tool {:?} missing from clap argv roundtrip test",
                tool.name
            );
        }

        for (name, args) in cases {
            let map = args.as_object().unwrap();
            let action = build_action(name, map, workdir)
                .unwrap_or_else(|e| panic!("build_action failed for {name}: {e:#}"));
            let (cli_args, staged_target, output_file) = match action {
                ToolAction::RunCli { spec, .. } => {
                    let mut args = spec.args;
                    let out_file = spec.output_file;
                    let staged = spec.staged_path_arg.map(|s| {
                        let flag_arg = format!("{}={}", s.flag, s.target.to_string_lossy());
                        if let Some(pos) = args.iter().position(|a| a == "--") {
                            args.insert(pos, flag_arg);
                        } else {
                            args.push(flag_arg);
                        }
                        s.target
                    });
                    (Some(args), staged, out_file)
                }
                ToolAction::StartSession { cli_args, .. } => (Some(cli_args), None, None),
                ToolAction::ListSessions { .. } | ToolAction::StopSession { .. } => {
                    (None, None, None)
                }
            };
            if let Some(cli_args) = cli_args {
                let mut full = vec!["rewind".to_string()];
                full.extend(cli_args);
                let parsed = Cli::try_parse_from(&full).unwrap_or_else(|e| {
                    panic!("clap rejected argv for MCP tool {name}: {full:?}\n{e}")
                });
                // Verify exact parsed values for hyphen-leading & workdir-resolved fields.
                match (*name, parsed.command) {
                    ("cat", Command::Cat(c)) => assert_eq!(c.path, "--help"),
                    ("cat_export", Command::Cat(c)) => assert_eq!(c.path, "-file"),
                    ("files", Command::Files(f)) => assert_eq!(f.path, "--dir"),
                    ("ls", Command::Ls(l)) => assert_eq!(l.name.as_deref(), Some("--json")),
                    ("diff", Command::Diff(d)) => assert_eq!(d.file.as_deref(), Some("--weird")),
                    ("time", Command::Time(t)) => assert_eq!(t.r#in.as_deref(), Some("-cc1")),
                    ("time_perfetto", Command::Time(t)) => {
                        assert!(matches!(
                            output_file,
                            Some(exec::OutputTarget::Path(ref p)) if p == &workdir.join("trace.pftrace")
                        ));
                        assert_eq!(t.perfetto, Some(PathBuf::from("-")));
                    }
                    ("open", Command::Open(o)) => assert!(o.detach),
                    ("export", Command::Export(e)) => {
                        assert!(matches!(
                            output_file,
                            Some(exec::OutputTarget::Path(ref p)) if p == &workdir.join("a.rwd")
                        ));
                        assert_eq!(e.output, Some(PathBuf::from("-")));
                    }
                    ("blame_file", Command::Blame(b)) => {
                        assert_eq!(b.targets, vec!["abc", "def", "--out"]);
                    }
                    ("blame_memory", Command::Blame(b)) => {
                        assert_eq!(b.targets, vec!["abc", "--help", "-x"]);
                    }
                    ("cluster_explore", Command::Cluster(c)) => {
                        let crate::cmd::cluster::ClusterAction::Explore(e) = c.action else {
                            panic!("expected explore");
                        };
                        assert_eq!(e.sites_from, vec![workdir.join("bin/app")]);
                        assert_eq!(e.spec, workdir.join("cluster.json"));
                    }
                    ("cluster_pcap", Command::Cluster(c)) => {
                        let crate::cmd::cluster::ClusterAction::Pcap(p) = c.action else {
                            panic!("expected pcap");
                        };
                        assert_eq!(p.output, PathBuf::from("-"));
                    }
                    ("cluster_video", Command::Cluster(c)) => {
                        let crate::cmd::cluster::ClusterAction::Video(v) = c.action else {
                            panic!("expected video");
                        };
                        assert_eq!(staged_target, Some(workdir.join("out.mp4")));
                        assert_eq!(v.output, workdir.join("out.mp4"));
                    }
                    ("gdb_listen_start", Command::Gdb(g)) => {
                        assert_eq!(g.listen.as_deref(), Some("127.0.0.1:0"));
                        assert!(g.ready_json);
                        assert_eq!(g.gdb_args, vec!["-ex", "bt"]);
                    }
                    _ => {}
                }
            }
        }

        // Hyphen-leading `run` for `gdb` or `installable` for `check` rejected.
        assert!(
            build_action(
                "gdb",
                json!({ "run": "--help", "step": 0, "commands": ["bt"] })
                    .as_object()
                    .unwrap(),
                workdir
            )
            .is_err()
        );
        assert!(
            build_action(
                "check",
                json!({ "installable": "--help" }).as_object().unwrap(),
                workdir
            )
            .is_err()
        );
    }

    #[test]
    fn handshake_gates_dispatch_and_validates_envelopes() {
        let messages = vec![
            // Tool call BEFORE initialize is rejected.
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list"
            }),
            // Invalid initialize params rejected with -32602.
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {}
            }),
            // Null request id rejected with -32600.
            json!({
                "jsonrpc": "2.0",
                "id": null,
                "method": "ping"
            }),
            // Malformed object without id gets -32600 instead of being dropped.
            json!({ "foo": "bar" }),
            // Valid initialize succeeds.
            init_msg(3, "2025-06-18"),
            // Repeated initialize rejected with -32600.
            init_msg(4, "2025-06-18"),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            // Now tools/list works.
            json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" }),
            // Unknown tool -> -32602.
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "nonexistent_tool", "arguments": {} }
            }),
            // Schema violation (unknown argument) -> -32602 (protocol error, not isError).
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": "ls", "arguments": { "bogus_flag": true } }
            }),
            // Session lists work.
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "cluster_inspect_list", "arguments": {} }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": { "name": "gdb_listen_list", "arguments": {} }
            }),
            // Runtime execution error (stopping unknown session) -> isError=true.
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": { "name": "cluster_inspect_stop", "arguments": { "session_id": "inspect-999" } }
            }),
            // Validation errors -> -32602.
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": { "name": "cluster_pcap", "arguments": { "cluster": "@", "output": "-" } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": { "name": "gdb", "arguments": { "run": "@", "step": 0 } }
            }),
            // Batch rejected under 2025-06-18.
            json!([
                { "jsonrpc": "2.0", "id": 20, "method": "ping" },
                { "jsonrpc": "2.0", "id": 21, "method": "ping" }
            ]),
            // Server stays usable after all errors.
            json!({ "jsonrpc": "2.0", "id": 13, "method": "ping" }),
        ];

        let responses = run_session_lines(&messages, &test_exe(), Path::new("/tmp"));
        let by_id: BTreeMap<i64, &Value> = responses
            .iter()
            .filter_map(|r| r.get("id").and_then(Value::as_i64).map(|id| (id, r)))
            .collect();

        assert_eq!(by_id[&1]["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(by_id[&2]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(by_id[&3]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(by_id[&4]["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(
            by_id[&5]["result"]["tools"].as_array().unwrap().len(),
            catalog().len()
        );
        assert_eq!(by_id[&6]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(by_id[&7]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(by_id[&8]["result"]["isError"], false);
        assert_eq!(by_id[&9]["result"]["isError"], false);
        assert_eq!(by_id[&10]["result"]["isError"], true);
        assert_eq!(by_id[&11]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(by_id[&12]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(by_id[&13]["result"], json!({}));

        // Null-id errors: null-id ping, malformed object, rejected 2025-06-18 batch.
        let null_errs: Vec<&Value> = responses
            .iter()
            .filter(|r| r.get("id") == Some(&Value::Null))
            .collect();
        assert_eq!(null_errs.len(), 3, "null_errs: {null_errs:?}");
        for e in null_errs {
            assert_eq!(e["error"]["code"], ERR_INVALID_REQUEST);
        }
    }

    #[test]
    fn march_2025_batch_returns_single_response_array_excluding_notifications() {
        let messages = vec![
            init_msg(1, "2025-03-26"),
            // Batch of 2 pings + 1 notification -> ONE array response of length 2.
            json!([
                { "jsonrpc": "2.0", "id": 10, "method": "ping" },
                { "jsonrpc": "2.0", "method": "notifications/initialized" },
                { "jsonrpc": "2.0", "id": 11, "method": "ping" }
            ]),
            // Notification-only batch -> NO response frame emitted.
            json!([
                { "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 999 } }
            ]),
            // Follow-up standalone ping.
            json!({ "jsonrpc": "2.0", "id": 12, "method": "ping" }),
        ];

        let responses = run_session_lines(&messages, &test_exe(), Path::new("/tmp"));
        assert_eq!(responses.len(), 3, "responses: {responses:?}");
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
        let batch_resp = responses[1]
            .as_array()
            .expect("batch reply must be JSON array");
        assert_eq!(batch_resp.len(), 2);
        let ids: BTreeSet<i64> = batch_resp
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, BTreeSet::from([10, 11]));
        assert_eq!(responses[2]["id"], 12);
        assert_eq!(responses[2]["result"], json!({}));
    }

    #[test]
    fn malformed_json_and_invalid_utf8_recover_cleanly() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"{not valid json\n");
        raw.extend_from_slice(b"\xff\xfeinvalid-utf8\n");
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");

        let responses = run_session_raw(&raw, &test_exe(), Path::new("/tmp"));
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["error"]["code"], ERR_PARSE);
        assert_eq!(responses[1]["error"]["code"], ERR_PARSE);
        assert_eq!(responses[2]["id"], 1);
        assert_eq!(responses[2]["result"], json!({}));
    }

    #[test]
    fn pre_initialize_batch_is_rejected_and_leaves_server_uninitialized() {
        let messages = vec![
            // Sending initialize inside an initial batch must be rejected so
            // 2025-06-18 clients cannot bypass the no-batch rule.
            json!([
                init_msg(1, "2025-06-18"),
                { "jsonrpc": "2.0", "id": 2, "method": "tools/list" }
            ]),
            // Server must still be uninitialized afterward.
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
            // Standalone initialize still succeeds cleanly.
            init_msg(4, "2025-06-18"),
        ];

        let responses = run_session_lines(&messages, &test_exe(), Path::new("/tmp"));
        assert_eq!(responses.len(), 3, "responses: {responses:?}");
        assert_eq!(responses[0]["id"], Value::Null);
        assert_eq!(responses[0]["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(responses[1]["id"], 3);
        assert_eq!(responses[1]["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(responses[2]["id"], 4);
        assert_eq!(responses[2]["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn november_2024_rejects_batches() {
        let messages = vec![
            init_msg(1, "2024-11-05"),
            json!([
                { "jsonrpc": "2.0", "id": 10, "method": "ping" },
                { "jsonrpc": "2.0", "id": 11, "method": "ping" }
            ]),
            json!({ "jsonrpc": "2.0", "id": 12, "method": "ping" }),
        ];

        let responses = run_session_lines(&messages, &test_exe(), Path::new("/tmp"));
        assert_eq!(responses.len(), 3, "responses: {responses:?}");
        assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(responses[1]["id"], Value::Null);
        assert_eq!(responses[1]["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(responses[2]["id"], 12);
        assert_eq!(responses[2]["result"], json!({}));
    }

    #[test]
    fn oversized_batch_rejected_and_batch_byte_cap_preserves_every_id_outcome() {
        let oversized: Vec<Value> = (0..=MAX_BATCH_ITEMS)
            .map(|i| json!({ "jsonrpc": "2.0", "id": i, "method": "ping" }))
            .collect();
        let messages = vec![
            init_msg(1, "2025-03-26"),
            Value::Array(oversized),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        ];

        let responses = run_session_lines(&messages, &test_exe(), Path::new("/tmp"));
        assert_eq!(responses.len(), 3, "responses: {responses:?}");
        assert_eq!(responses[1]["id"], Value::Null);
        assert_eq!(responses[1]["error"]["code"], ERR_INVALID_REQUEST);
        assert_eq!(responses[2]["id"], 2);
        assert_eq!(responses[2]["result"], json!({}));

        // Exercise BatchCollector byte-cap compaction directly: item 1 is huge,
        // item 2 is small. Both IDs MUST appear in the batch response array
        // with their exact outcomes, and total bytes stay within `max_bytes`.
        let output_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let ctx = ServerContext {
            exe: test_exe(),
            workdir: PathBuf::from("/tmp"),
            tool_names: Arc::new(HashSet::new()),
            writer: Arc::new(Mutex::new(Box::new(BufWriter(Arc::clone(&output_buf))))),
            active: ActiveRequests::new(),
            sessions: SessionManager::new().unwrap(),
            disconnected: Arc::new(AtomicBool::new(false)),
            wake_write: None,
            input_queue: None,
        };
        let r1 = compact_reserve_for_id(Some(&json!(1)));
        let r2 = compact_reserve_for_id(Some(&json!(2)));
        let r3 = compact_reserve_for_id(Some(&json!(3)));
        let r4 = compact_reserve_for_id(Some(&json!(4)));
        let max_bytes = r1 + r2 + r3 + r4 + 64;
        let batch = BatchCollector::with_limit(ctx, max_bytes, 4, r1 + r2 + r3 + r4);
        // Item 1: oversized tool result with a newly created session_id -> preserves handle!
        batch.push(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [{ "type": "text", "text": "x".repeat(4000) }],
                "structuredContent": {
                    "session_id": "inspect-7",
                    "kind": "cluster_inspect",
                    "pid": 999
                },
                "isError": false
            }
        }));
        // Item 2: oversized non-tool result (`tools/list`) -> per-ID JSON-RPC error!
        batch.push(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "tools": vec![json!({ "name": "t", "description": "y".repeat(4000) })]
            }
        }));
        // Item 3: oversized tool result whose 160-byte `written_path` expands
        // past the 512-byte reserve under JSON escaping (`\u0001` / `\"`).
        // Collector must strip `written_path` while preserving `session_id` and
        // keeping the entire batch within `max_bytes`.
        let escaped_path = "\x01\"".repeat(80);
        assert_eq!(escaped_path.len(), 160);
        batch.push(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "content": [{ "type": "text", "text": "z".repeat(4000) }],
                "structuredContent": {
                    "exit_code": 0,
                    "session_id": "serve-12",
                    "kind": "cluster_serve",
                    "pid": 1234,
                    "written_path": escaped_path
                },
                "isError": false
            }
        }));
        // Item 4: small normal result -> fits untouched.
        batch.push(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "result": {
                "content": [{ "type": "text", "text": "ok" }],
                "structuredContent": { "exit_code": 0 },
                "isError": false
            }
        }));
        batch.seal();
        let line = String::from_utf8(output_buf.lock().unwrap().clone()).unwrap();
        let trimmed = line.trim();
        assert!(
            trimmed.len() <= max_bytes,
            "batch response ({} bytes) exceeded cap ({max_bytes})",
            trimmed.len()
        );
        let parsed: Value = serde_json::from_str(trimmed).unwrap();
        let arr = parsed.as_array().expect("batch reply must remain an array");
        assert_eq!(arr.len(), 4, "{parsed}");
        assert_eq!(arr[0]["id"], 1);
        assert_eq!(arr[0]["result"]["isError"], false);
        assert_eq!(
            arr[0]["result"]["structuredContent"]["batch_truncated"],
            true
        );
        assert_eq!(
            arr[0]["result"]["structuredContent"]["session_id"],
            "inspect-7"
        );
        assert_eq!(
            arr[0]["result"]["structuredContent"]["kind"],
            "cluster_inspect"
        );
        assert_eq!(arr[0]["result"]["structuredContent"]["pid"], 999);
        assert_eq!(arr[1]["id"], 2);
        assert_eq!(arr[1]["error"]["code"], ERR_INTERNAL);
        assert!(arr[1].get("result").is_none());
        assert_eq!(arr[2]["id"], 3);
        assert_eq!(arr[2]["result"]["isError"], false);
        assert_eq!(
            arr[2]["result"]["structuredContent"]["session_id"],
            "serve-12"
        );
        assert_eq!(arr[3]["id"], 4);
        assert_eq!(arr[3]["result"]["isError"], false);

        // Now test the exact reserve boundary (`max_bytes == reserve + 2`,
        // leaving ZERO slack) with a 160-byte `written_path` of `\x01` (960
        // bytes once JSON-escaped): `written_path` MUST be stripped while
        // `session_id` is preserved and total bytes stay strictly `<= max_bytes`.
        let tight_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let tight_ctx = ServerContext {
            exe: test_exe(),
            workdir: PathBuf::from("/tmp"),
            tool_names: Arc::new(HashSet::new()),
            writer: Arc::new(Mutex::new(Box::new(BufWriter(Arc::clone(&tight_buf))))),
            active: ActiveRequests::new(),
            sessions: SessionManager::new().unwrap(),
            disconnected: Arc::new(AtomicBool::new(false)),
            wake_write: None,
            input_queue: None,
        };
        let tight_reserve = compact_reserve_for_id(Some(&json!(9)));
        let tight_max = tight_reserve + 2;
        let tight_batch = BatchCollector::with_limit(tight_ctx, tight_max, 1, tight_reserve);
        let control_path = "\x01".repeat(160);
        tight_batch.push(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "result": {
                "content": [{ "type": "text", "text": "w".repeat(4000) }],
                "structuredContent": {
                    "exit_code": 0,
                    "session_id": "serve-99",
                    "kind": "cluster_serve",
                    "pid": 4321,
                    "written_path": control_path
                },
                "isError": false
            }
        }));
        tight_batch.seal();
        let tight_line = String::from_utf8(tight_buf.lock().unwrap().clone()).unwrap();
        let tight_trimmed = tight_line.trim();
        assert!(
            tight_trimmed.len() <= tight_max,
            "tight batch ({} bytes) exceeded cap ({tight_max}): {tight_trimmed}",
            tight_trimmed.len()
        );
        let tight_arr: Value = serde_json::from_str(tight_trimmed).unwrap();
        assert_eq!(tight_arr[0]["id"], 9);
        assert_eq!(tight_arr[0]["result"]["isError"], false);
        assert!(
            tight_arr[0]["result"]["structuredContent"]
                .get("written_path")
                .is_none(),
            "escaped written_path exceeding tight budget must be stripped: {}",
            tight_arr[0]
        );
        assert_eq!(
            tight_arr[0]["result"]["structuredContent"]["session_id"],
            "serve-99"
        );
    }

    #[test]
    fn strict_request_ids_optional_params_and_duplicate_active_id_rejection() {
        let messages = vec![
            init_msg(1, "2025-06-18"),
            // Fractional request id rejected with -32600.
            json!({ "jsonrpc": "2.0", "id": 1.5, "method": "ping" }),
            // Scalar / null params on ping and tools/list rejected with -32602.
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping", "params": 42 }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": "bad" }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": null }),
            // Explicit null optional tool arg rejected with -32602.
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "gc", "arguments": { "dry_run": null } }
            }),
            // Explicit null `arguments` field rejected with -32602.
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "gc", "arguments": null }
            }),
        ];

        let responses = run_session_lines(&messages, &test_exe(), Path::new("/tmp"));
        assert_eq!(responses.len(), 7, "responses: {responses:?}");
        assert_eq!(responses[1]["id"], Value::Null);
        assert_eq!(responses[1]["error"]["code"], ERR_INVALID_REQUEST);
        for (idx, expected_id) in [(2, 2), (3, 3), (4, 4), (5, 5), (6, 6)] {
            assert_eq!(responses[idx]["id"], expected_id);
            assert_eq!(responses[idx]["error"]["code"], ERR_INVALID_PARAMS);
        }

        // Duplicate active ID is rejected even for immediate handlers (`ping`, `tools/list`).
        let output_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let active = ActiveRequests::new();
        let _inflight = active.try_register("42".into(), 4).unwrap();
        let ctx = ServerContext {
            exe: test_exe(),
            workdir: PathBuf::from("/tmp"),
            tool_names: Arc::new(HashSet::new()),
            writer: Arc::new(Mutex::new(Box::new(BufWriter(Arc::clone(&output_buf))))),
            active: Arc::clone(&active),
            sessions: SessionManager::new().unwrap(),
            disconnected: Arc::new(AtomicBool::new(false)),
            wake_write: None,
            input_queue: None,
        };
        let mut phase = ConnectionPhase::Initialized {
            protocol_version: "2025-06-18",
        };
        let mut workers = Vec::new();
        let sink = ResponseSink::Single(ctx.clone());
        let ping_obj = json!({ "jsonrpc": "2.0", "id": 42, "method": "ping" })
            .as_object()
            .unwrap()
            .clone();
        handle_message(&ctx, &mut phase, ping_obj, &sink, &mut workers);
        let line = String::from_utf8(output_buf.lock().unwrap().clone()).unwrap();
        let parsed: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(parsed["id"], 42);
        assert_eq!(parsed["error"]["code"], ERR_INVALID_REQUEST);
    }

    #[test]
    fn broken_writer_marks_disconnected_and_exits_cleanly() {
        struct BrokenPipeWriter;
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe",
                ))
            }
        }

        let input = format!(
            "{}\n{}\n",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        );
        serve_io(
            std::io::Cursor::new(input.into_bytes()),
            BrokenPipeWriter,
            test_exe(),
            PathBuf::from("/tmp"),
        )
        .unwrap();
    }

    fn make_blocking_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid two-element buffer for `pipe`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `fds[0]` and `fds[1]` are fresh exclusively owned pipe fds.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is a fresh exclusively owned pipe fd.
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        (read_fd, write_fd)
    }

    #[test]
    fn poll_stdout_writer_detects_eof_wake_while_stdout_pipe_is_full() {
        let (out_read, out_write) = make_blocking_pipe();
        let (shutdown_read, _shutdown_write) = make_wake_pipe().unwrap();
        let (eof_read, eof_write) = make_wake_pipe().unwrap();
        let shutdown_read = Arc::new(shutdown_read);
        let eof_read = Arc::new(eof_read);
        let stdin_eof = Arc::new(AtomicBool::new(false));
        let reader_blocked = Arc::new(AtomicBool::new(false));

        let mut writer = PollStdoutWriter::new(
            out_write.as_raw_fd(),
            Arc::clone(&shutdown_read),
            Arc::clone(&eof_read),
            Arc::clone(&stdin_eof),
            Arc::clone(&reader_blocked),
        );

        let eof_flag = Arc::clone(&stdin_eof);
        let notifier = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(120));
            eof_flag.store(true, Ordering::Release);
            let byte = [1u8];
            // SAFETY: writing one byte to our owned non-blocking pipe fd.
            unsafe {
                libc::write(eof_write.as_raw_fd(), byte.as_ptr().cast(), byte.len());
            }
        });

        let payload = vec![b'x'; 256 * 1024];
        let started = std::time::Instant::now();
        let err = writer
            .write_all(&payload)
            .expect_err("full undrained stdout pipe must abort once stdin EOF fires");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        notifier.join().unwrap();
        drop(out_read);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "PollStdoutWriter took too long to notice stdin EOF: {:?}",
            started.elapsed()
        );
    }

    fn spawn_deterministic_managed_session(sessions: &Arc<SessionManager>) -> i32 {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("echo '{\"listen\":\"127.0.0.1:1\"}'; sleep 30")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let info = sessions
            .start_command(
                sessions::SessionKind::ClusterServe,
                cmd,
                std::time::Duration::from_secs(5),
                None,
            )
            .expect("starting deterministic managed session");
        let pid = info.pid as i32;
        // SAFETY: signal 0 checks whether our newly started managed child is alive.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        pid
    }

    fn assert_pid_reaped(pid: i32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            // SAFETY: signal 0 checks whether the managed child still exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "managed session child {pid} survived server shutdown"
            );
            thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn half_closed_unix_socket_eof_exits_and_reaps_managed_session_with_full_stdout() {
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;

        let (server_sock, mut client_sock) = UnixStream::pair().unwrap();
        let (out_read, out_write) = make_blocking_pipe();
        let (shutdown_read, shutdown_write) = make_wake_pipe().unwrap();
        let (eof_read, eof_write) = make_wake_pipe().unwrap();
        let shutdown_read = Arc::new(shutdown_read);
        let shutdown_write = Arc::new(shutdown_write);
        let eof_read = Arc::new(eof_read);
        let eof_write = Arc::new(eof_write);
        let stdin_eof = Arc::new(AtomicBool::new(false));
        let reader_blocked = Arc::new(AtomicBool::new(false));

        let sessions = SessionManager::new().unwrap();
        let managed_pid = spawn_deterministic_managed_session(&sessions);

        let reader = PollStdinReader::new(server_sock.as_raw_fd(), Arc::clone(&shutdown_read));
        let writer = PollStdoutWriter::new(
            out_write.as_raw_fd(),
            Arc::clone(&shutdown_read),
            Arc::clone(&eof_read),
            Arc::clone(&stdin_eof),
            Arc::clone(&reader_blocked),
        );

        let client_thread = thread::spawn(move || {
            writeln!(client_sock, "{}", init_msg(1, "2025-06-18")).unwrap();
            // Send enough `tools/list` requests to fill the OS stdout pipe
            // buffer so the dispatcher blocks inside `PollStdoutWriter::write`.
            for id in 2..=18 {
                writeln!(
                    client_sock,
                    "{}",
                    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" })
                )
                .unwrap();
            }
            client_sock.flush().unwrap();
            thread::sleep(std::time::Duration::from_millis(120));
            // Half-close write direction ONLY (keeps socket open so Linux
            // reports POLLIN without POLLHUP).
            client_sock.shutdown(Shutdown::Write).unwrap();
            client_sock
        });

        let started = std::time::Instant::now();
        serve_io_with_sessions(
            reader,
            writer,
            test_exe(),
            PathBuf::from("/tmp"),
            sessions,
            IoWakeWiring {
                shutdown_wake_write: Some(shutdown_write),
                eof_wake_write: Some(eof_write),
                stdin_eof,
                reader_blocked,
            },
        )
        .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "server hung after half-closed Unix socket EOF with full stdout: {:?}",
            started.elapsed()
        );
        assert_pid_reaped(managed_pid);

        let _client_sock = client_thread.join().unwrap();
        drop(server_sock);
        drop(out_read);
        drop(out_write);
    }

    #[test]
    fn regular_file_eof_exits_and_reaps_managed_session_with_full_stdout_and_drains_normally() {
        let dir = std::env::temp_dir().join(format!("rewind-mcp-regfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let req_path = dir.join("requests.jsonl");
        let mut req_data = format!("{}\n", init_msg(1, "2025-06-18"));
        for id in 2..=18 {
            req_data.push_str(&format!(
                "{}\n",
                json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" })
            ));
        }
        std::fs::write(&req_path, &req_data).unwrap();

        // 1. Regular file at EOF + full undrained stdout pipe -> exits cleanly
        // and reaps the live managed child.
        let req_file = std::fs::File::open(&req_path).unwrap();
        let (out_read, out_write) = make_blocking_pipe();
        let (shutdown_read, shutdown_write) = make_wake_pipe().unwrap();
        let (eof_read, eof_write) = make_wake_pipe().unwrap();
        let shutdown_read = Arc::new(shutdown_read);
        let shutdown_write = Arc::new(shutdown_write);
        let eof_read = Arc::new(eof_read);
        let eof_write = Arc::new(eof_write);
        let stdin_eof = Arc::new(AtomicBool::new(false));
        let reader_blocked = Arc::new(AtomicBool::new(false));

        let sessions = SessionManager::new().unwrap();
        let managed_pid = spawn_deterministic_managed_session(&sessions);

        let reader = PollStdinReader::new(req_file.as_raw_fd(), Arc::clone(&shutdown_read));
        let writer = PollStdoutWriter::new(
            out_write.as_raw_fd(),
            Arc::clone(&shutdown_read),
            Arc::clone(&eof_read),
            Arc::clone(&stdin_eof),
            Arc::clone(&reader_blocked),
        );

        let started = std::time::Instant::now();
        serve_io_with_sessions(
            reader,
            writer,
            test_exe(),
            PathBuf::from("/tmp"),
            sessions,
            IoWakeWiring {
                shutdown_wake_write: Some(shutdown_write),
                eof_wake_write: Some(eof_write),
                stdin_eof,
                reader_blocked,
            },
        )
        .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "server hung on regular-file EOF with full stdout: {:?}",
            started.elapsed()
        );
        assert_pid_reaped(managed_pid);
        drop(req_file);
        drop(out_read);
        drop(out_write);

        // 2. Regular file at EOF + actively drained stdout pipe -> delivers ALL
        // 18 responses cleanly without early truncation.
        let req_file2 = std::fs::File::open(&req_path).unwrap();
        let (out_read2, out_write2) = make_blocking_pipe();
        let (shutdown_read2, shutdown_write2) = make_wake_pipe().unwrap();
        let (eof_read2, eof_write2) = make_wake_pipe().unwrap();
        let shutdown_read2 = Arc::new(shutdown_read2);
        let shutdown_write2 = Arc::new(shutdown_write2);
        let eof_read2 = Arc::new(eof_read2);
        let eof_write2 = Arc::new(eof_write2);
        let stdin_eof2 = Arc::new(AtomicBool::new(false));
        let reader_blocked2 = Arc::new(AtomicBool::new(false));

        let drain_thread = thread::spawn(move || {
            let mut file = std::fs::File::from(out_read2);
            let mut out = String::new();
            file.read_to_string(&mut out).unwrap();
            out
        });

        let reader2 = PollStdinReader::new(req_file2.as_raw_fd(), Arc::clone(&shutdown_read2));
        let writer2 = PollStdoutWriter::new(
            out_write2.as_raw_fd(),
            Arc::clone(&shutdown_read2),
            Arc::clone(&eof_read2),
            Arc::clone(&stdin_eof2),
            Arc::clone(&reader_blocked2),
        );
        serve_io_with_sessions(
            reader2,
            writer2,
            test_exe(),
            PathBuf::from("/tmp"),
            SessionManager::new().unwrap(),
            IoWakeWiring {
                shutdown_wake_write: Some(shutdown_write2),
                eof_wake_write: Some(eof_write2),
                stdin_eof: stdin_eof2,
                reader_blocked: reader_blocked2,
            },
        )
        .unwrap();
        drop(out_write2);
        drop(req_file2);
        let drained = drain_thread.join().unwrap();
        let parsed_lines: Vec<Value> = drained
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            parsed_lines.len(),
            18,
            "all 18 responses must flush cleanly"
        );
        assert_eq!(parsed_lines[0]["id"], 1);
        assert_eq!(parsed_lines[17]["id"], 18);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn full_input_queue_and_full_stdout_exits_and_reaps_managed_session() {
        // Fill BOTH the OS stdout pipe AND the entire 4 MiB / 4096-entry
        // InputQueue before EOF so the reader thread blocks inside
        // `InputQueue::push` while the dispatcher blocks in
        // `PollStdoutWriter::write`. The server must still break the circular
        // wait cleanly and reap its live managed child.
        let dir = std::env::temp_dir().join(format!("rewind-mcp-fullq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let req_path = dir.join("burst.jsonl");
        let mut req_data = format!("{}\n", init_msg(1, "2025-06-18"));
        // 16 `tools/list` frames fill stdout; 5,000 additional frames saturate
        // `MAX_QUEUED_FRAMES` (4096) so the reader pauses before seeing EOF.
        for id in 2..=18 {
            req_data.push_str(&format!(
                "{}\n",
                json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" })
            ));
        }
        for id in 19..=5_050 {
            req_data.push_str(&format!(
                "{}\n",
                json!({ "jsonrpc": "2.0", "id": id, "method": "ping" })
            ));
        }
        std::fs::write(&req_path, &req_data).unwrap();

        let req_file = std::fs::File::open(&req_path).unwrap();
        let (out_read, out_write) = make_blocking_pipe();
        let (shutdown_read, shutdown_write) = make_wake_pipe().unwrap();
        let (eof_read, eof_write) = make_wake_pipe().unwrap();
        let shutdown_read = Arc::new(shutdown_read);
        let shutdown_write = Arc::new(shutdown_write);
        let eof_read = Arc::new(eof_read);
        let eof_write = Arc::new(eof_write);
        let stdin_eof = Arc::new(AtomicBool::new(false));
        let reader_blocked = Arc::new(AtomicBool::new(false));

        let sessions = SessionManager::new().unwrap();
        let managed_pid = spawn_deterministic_managed_session(&sessions);

        let reader = PollStdinReader::new(req_file.as_raw_fd(), Arc::clone(&shutdown_read));
        let writer = PollStdoutWriter::new(
            out_write.as_raw_fd(),
            Arc::clone(&shutdown_read),
            Arc::clone(&eof_read),
            Arc::clone(&stdin_eof),
            Arc::clone(&reader_blocked),
        );

        let started = std::time::Instant::now();
        serve_io_with_sessions(
            reader,
            writer,
            test_exe(),
            PathBuf::from("/tmp"),
            sessions,
            IoWakeWiring {
                shutdown_wake_write: Some(shutdown_write),
                eof_wake_write: Some(eof_write),
                stdin_eof,
                reader_blocked,
            },
        )
        .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "full input queue + full stdout deadlocked for {:?}",
            started.elapsed()
        );
        assert_pid_reaped(managed_pid);
        drop(req_file);
        drop(out_read);
        drop(out_write);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn input_queue_enforces_incoming_size_and_close_drops_queued_items() {
        let stdin_eof = Arc::new(AtomicBool::new(false));
        let reader_blocked = Arc::new(AtomicBool::new(false));
        let queue = InputQueue::new(Arc::clone(&stdin_eof), Arc::clone(&reader_blocked), None);

        // First 3 MiB frame fits immediately.
        assert!(queue.push(
            QueuedInput::Frame(FrameRead::Line("a".into())),
            3 * 1024 * 1024
        ));
        // Second 2 MiB frame would push total past 4 MiB -> blocks and sets
        // `reader_blocked = true` until `close()` wakes it.
        let q2 = Arc::clone(&queue);
        let pusher = thread::spawn(move || {
            q2.push(
                QueuedInput::Frame(FrameRead::Line("b".into())),
                2 * 1024 * 1024,
            )
        });
        let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !reader_blocked.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < wait_deadline,
                "incoming 2 MiB frame did not block against 3 MiB queued frame"
            );
            thread::sleep(std::time::Duration::from_millis(5));
        }

        // Closing the queue immediately unblocks the pusher (returning false)
        // AND makes `pop()` return `None` without draining stale queued items.
        queue.close();
        assert!(!pusher.join().unwrap());
        assert!(queue.pop().is_none());
    }
}
