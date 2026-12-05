//! Subprocess execution engine for MCP tool calls.
//!
//! Each tool call runs the current `rewind` executable in a dedicated process
//! group (`setpgid(0, 0)`) with `--color never --errors json` (and
//! `--progress json` for commands that replay). Only the thread owning the
//! `Child` handle sends signals or reaps the process, and the leader stays
//! unreaped (`WNOWAIT`) until pipe drains or process-group teardown completes.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rewind_trace::failure::Failure;
use rewind_trace::replaying::Replaying;
use rewind_trace::searching::Searching;

/// Default maximum stdout bytes buffered in memory per tool call (256 KiB).
pub(crate) const DEFAULT_MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Hard upper bound for caller-requested `max_output_bytes` (16 MiB).
pub(crate) const HARD_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum stderr bytes retained per tool call (128 KiB).
const MAX_STDERR_BYTES: usize = 128 * 1024;

/// Maximum bytes buffered per single stderr line before clipping and draining
/// the rest of the line to EOF.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Grace period after SIGTERM before SIGKILL on cancel or timeout.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Short grace period for descendants in the process group after the leader
/// exits while pipes are still open.
const DESCENDANT_GRACE: Duration = Duration::from_millis(200);

/// Poll interval while waiting for a running tool child.
const WAIT_POLL: Duration = Duration::from_millis(25);

/// Callback invoked for monotonic replay and search progress updates.
pub(crate) type ProgressCallback = Arc<dyn Fn(u64, String) + Send + Sync>;

/// Result of attempting to admit a new in-flight request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegisterError {
    DuplicateId,
    TooManyRequests,
}

/// Tracks in-flight tool calls so MCP `notifications/cancelled` and server
/// shutdown can request cancellation without touching OS PIDs directly.
#[derive(Debug, Default)]
pub(crate) struct ActiveRequests {
    requests: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

/// Guard that removes a request entry when its execution finishes.
#[derive(Debug)]
pub(crate) struct RequestGuard {
    key: String,
    cancelled: Arc<AtomicBool>,
    registry: Arc<ActiveRequests>,
}

impl RequestGuard {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut map = self
            .registry
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&self.key);
    }
}

impl ActiveRequests {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn contains(&self, key: &str) -> bool {
        let map = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        map.contains_key(key)
    }

    /// Registers a request synchronously before worker dispatch, enforcing
    /// unique active request IDs and the concurrent request cap.
    pub(crate) fn try_register(
        self: &Arc<Self>,
        key: String,
        max_concurrent: usize,
    ) -> std::result::Result<RequestGuard, RegisterError> {
        let mut map = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&key) {
            return Err(RegisterError::DuplicateId);
        }
        if map.len() >= max_concurrent {
            return Err(RegisterError::TooManyRequests);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        map.insert(key.clone(), Arc::clone(&cancelled));
        Ok(RequestGuard {
            key,
            cancelled,
            registry: Arc::clone(self),
        })
    }

    pub(crate) fn cancel(&self, key: &str) {
        let flag = {
            let map = self.requests.lock().unwrap_or_else(|e| e.into_inner());
            map.get(key).cloned()
        };
        if let Some(cancelled) = flag {
            cancelled.store(true, Ordering::Release);
        }
    }

    pub(crate) fn cancel_all(&self) {
        let flags: Vec<Arc<AtomicBool>> = {
            let map = self.requests.lock().unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };
        for cancelled in flags {
            cancelled.store(true, Ordering::Release);
        }
    }
}

/// Destination for parent-staged stdout export files.
#[derive(Debug)]
pub(crate) enum OutputTarget {
    /// Publish to this exact host file path.
    Path(PathBuf),
    /// Stage inside `dir` and publish to `<dir>/<export_id>.rwd` using the
    /// `export_id=<id>` marker emitted on stderr by `rewind export --output=-`.
    DefaultRwdInDir(PathBuf),
}

/// Parent-owned staged path argument (used by `cluster_video`) so the MCP
/// parent owns the temporary file and publishes it only after the child exits 0
/// with non-empty output and without cancellation or timeout.
#[derive(Debug)]
pub(crate) struct StagedPathArg {
    /// CLI option name such as `"--output"`.
    pub(crate) flag: &'static str,
    /// Caller-requested final host destination path.
    pub(crate) target: PathBuf,
}

/// Specification for executing one `rewind` CLI command as a child process.
#[derive(Debug)]
pub(crate) struct RunSpec {
    pub(crate) args: Vec<String>,
    pub(crate) stdin_data: Option<Vec<u8>>,
    /// Stream child stdout into a parent-owned staged file and rename to this
    /// target on success (used by `cat_export`, `cluster_pcap`, `time_perfetto`,
    /// and `export`).
    pub(crate) output_file: Option<OutputTarget>,
    /// Allocate a parent-owned private temp file with the target's extension,
    /// pass `--<flag>=<temp>` to the child, and publish on success (used by
    /// `cluster_video`).
    pub(crate) staged_path_arg: Option<StagedPathArg>,
    pub(crate) replays_progress: bool,
    pub(crate) timeout: Option<Duration>,
    pub(crate) max_output_bytes: usize,
}

/// Captured result of running a CLI child process.
#[derive(Debug)]
pub(crate) struct RunOutput {
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stdout_total_bytes: u64,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr: String,
    pub(crate) failure: Option<Failure>,
    pub(crate) written_file: Option<(PathBuf, u64)>,
    pub(crate) timed_out: bool,
    pub(crate) cancelled: bool,
}

/// Places a child process into its own process group (`pgid == pid`) so all
/// descendants can be signaled together without touching the MCP server.
pub(crate) fn configure_process_group(cmd: &mut Command) {
    // SAFETY: `setpgid(0, 0)` is async-signal-safe and moves only the forked
    // child into a new process group whose id equals the child's own pid.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Sends `signal` to the process group `pgid` (only called by the child's sole
/// owner while the process-group leader has not yet been reaped).
pub(crate) fn signal_process_group(pgid: u32, signal: i32) {
    if let Ok(raw) = i32::try_from(pgid)
        && raw > 0
    {
        // SAFETY: negative pid targets the child's dedicated process group
        // while the leader is still unreaped, so `pgid` cannot be reused.
        unsafe {
            libc::kill(-raw, signal);
        }
    }
}

/// Returns `true` if any process still exists in process group `pgid` (called
/// only while the leader has not yet been reaped).
pub(crate) fn process_group_alive(pgid: u32) -> bool {
    let Ok(raw) = i32::try_from(pgid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks whether any process in `-raw` exists.
    let rc = unsafe { libc::kill(-raw, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Peeks whether direct child `pid` has exited without reaping it (`WNOWAIT`),
/// keeping its PID/PGID reserved until pipe drains and descendants finish.
pub(crate) fn peek_child_exited(pid: u32) -> std::io::Result<bool> {
    let raw = i32::try_from(pid)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "pid out of range"))?;
    // SAFETY: `siginfo_t` is plain C data and zeroing it before `waitid` is
    // required by POSIX to distinguish a non-blocking no-event return (`si_pid == 0`).
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `waitid` with `WNOWAIT | WNOHANG | WEXITED` inspects child state
    // without reaping it.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            raw as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `si_pid()` is valid on `siginfo_t` after `waitid` succeeds.
    let si_pid = unsafe { info.si_pid() };
    Ok(si_pid == raw)
}

/// Executes `spec` using `exe` with working directory `workdir`.
pub(crate) fn run_cli(
    exe: &Path,
    workdir: &Path,
    spec: RunSpec,
    guard: &RequestGuard,
    progress: Option<ProgressCallback>,
) -> Result<RunOutput> {
    if guard.is_cancelled() {
        return Ok(cancelled_output());
    }

    // Compute and validate the deadline BEFORE spawning any child process.
    let deadline =
        match spec.timeout {
            Some(d) => Some(Instant::now().checked_add(d).ok_or_else(|| {
                anyhow::anyhow!("timeout duration is out of representable range")
            })?),
            None => None,
        };

    // Prepare any parent-owned staged path argument before building argv.
    // Close our file handle immediately so the child can overwrite or rename
    // over the staging path without keeping an unlinked inode open.
    let staged_arg_file = match &spec.staged_path_arg {
        Some(arg) => {
            let mut staged = StagedFile::create_preserving_ext(&arg.target)?;
            staged.close_handle();
            Some((arg.flag, staged))
        }
        None => None,
    };

    let mut cmd = Command::new(exe);
    cmd.current_dir(workdir)
        .arg("--color")
        .arg("never")
        .arg("--errors")
        .arg("json");
    if spec.replays_progress {
        cmd.arg("--progress").arg("json");
    } else {
        cmd.arg("--progress").arg("off");
    }

    if let Some((flag, ref staged)) = staged_arg_file {
        // Insert `--flag=<temp>` right before any `--` positional delimiter.
        let mut injected = Vec::with_capacity(spec.args.len() + 1);
        let flag_arg = format!("{flag}={}", staged.temp_path().to_string_lossy());
        if let Some(pos) = spec.args.iter().position(|a| a == "--") {
            injected.extend_from_slice(&spec.args[..pos]);
            injected.push(flag_arg);
            injected.extend_from_slice(&spec.args[pos..]);
        } else {
            injected.extend_from_slice(&spec.args);
            injected.push(flag_arg);
        }
        cmd.args(&injected);
    } else {
        cmd.args(&spec.args);
    }

    configure_process_group(&mut cmd);

    if spec.stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    // Stage output_file into a private sibling temp file before spawning so a
    // failed or cancelled command never leaves behind a partial target.
    let (staged_stdout_file, default_rwd_dir) = match &spec.output_file {
        Some(OutputTarget::Path(target)) => (Some(StagedFile::create(target)?), None),
        Some(OutputTarget::DefaultRwdInDir(dir)) => {
            (Some(StagedFile::create_in_dir(dir)?), Some(dir.clone()))
        }
        None => (None, None),
    };

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", exe.display()))?;

    let stop_pipes = Arc::new(AtomicBool::new(false));
    let stdin_done = Arc::new(AtomicBool::new(spec.stdin_data.is_none()));
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stderr_done = Arc::new(AtomicBool::new(false));
    let stdout_aborted = Arc::new(AtomicBool::new(false));
    let stderr_aborted = Arc::new(AtomicBool::new(false));

    let stdin_thread = if let Some(data) = spec.stdin_data {
        let child_stdin = child.stdin.take();
        let stop_in = Arc::clone(&stop_pipes);
        let done_in = Arc::clone(&stdin_done);
        match thread::Builder::new()
            .name("mcp-stdin".into())
            .spawn(move || {
                if let Some(stdin) = child_stdin {
                    write_stdin_stoppable(stdin, &data, &stop_in);
                }
                done_in.store(true, Ordering::Release);
            }) {
            Ok(h) => Some(h),
            Err(err) => {
                stop_pipes.store(true, Ordering::Release);
                kill_group_and_reap(&mut child);
                return Err(err).context("spawning stdin writer thread");
            }
        }
    } else {
        None
    };

    let stdout_pipe = match child.stdout.take() {
        Some(p) => p,
        None => {
            stop_pipes.store(true, Ordering::Release);
            kill_group_and_reap(&mut child);
            if let Some(h) = stdin_thread {
                let _ = h.join();
            }
            bail!("child process missing stdout pipe");
        }
    };
    let stderr_pipe = match child.stderr.take() {
        Some(p) => p,
        None => {
            stop_pipes.store(true, Ordering::Release);
            kill_group_and_reap(&mut child);
            if let Some(h) = stdin_thread {
                let _ = h.join();
            }
            bail!("child process missing stderr pipe");
        }
    };

    let max_stdout = spec.max_output_bytes.min(HARD_MAX_OUTPUT_BYTES);
    let stdout_done_flag = Arc::clone(&stdout_done);
    let stdout_reader = StoppableFdReader::new(
        stdout_pipe,
        Arc::clone(&stop_pipes),
        Arc::clone(&stdout_aborted),
    );
    let stdout_thread = if let Some(staged) = staged_stdout_file {
        thread::Builder::new()
            .name("mcp-stdout-file".into())
            .spawn(move || {
                let res = drain_stdout_to_file(stdout_reader, staged);
                stdout_done_flag.store(true, Ordering::Release);
                res
            })
    } else {
        thread::Builder::new()
            .name("mcp-stdout".into())
            .spawn(move || {
                let res = drain_stdout_bounded(stdout_reader, max_stdout);
                stdout_done_flag.store(true, Ordering::Release);
                res
            })
    };
    let stdout_thread = match stdout_thread {
        Ok(h) => h,
        Err(err) => {
            stop_pipes.store(true, Ordering::Release);
            kill_group_and_reap(&mut child);
            if let Some(h) = stdin_thread {
                let _ = h.join();
            }
            return Err(err).context("spawning stdout reader thread");
        }
    };

    let stderr_done_flag = Arc::clone(&stderr_done);
    let stderr_reader = StoppableFdReader::new(
        stderr_pipe,
        Arc::clone(&stop_pipes),
        Arc::clone(&stderr_aborted),
    );
    let stderr_thread = match thread::Builder::new()
        .name("mcp-stderr".into())
        .spawn(move || {
            let res = drain_stderr(stderr_reader, progress);
            stderr_done_flag.store(true, Ordering::Release);
            res
        }) {
        Ok(h) => h,
        Err(err) => {
            stop_pipes.store(true, Ordering::Release);
            kill_group_and_reap(&mut child);
            if let Some(h) = stdin_thread {
                let _ = h.join();
            }
            let _ = stdout_thread.join();
            return Err(err).context("spawning stderr reader thread");
        }
    };

    let (status, timed_out, cancelled) = wait_with_controls(
        &mut child,
        guard,
        deadline,
        &stdin_done,
        &stdout_done,
        &stderr_done,
        &stop_pipes,
    )?;

    if let Some(handle) = stdin_thread {
        let _ = handle.join();
    }

    let stdout_res = stdout_thread
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("stdout reader thread panicked")))?;
    let (stderr, failure, export_id) = stderr_thread
        .join()
        .unwrap_or_else(|_| (String::new(), None, None));

    let exit_code = status.code();
    let signal = status.signal();
    let succeeded = !timed_out && !cancelled && exit_code == Some(0);
    let stdout_cut_short = stdout_aborted.load(Ordering::Acquire);

    let (stdout, stdout_total_bytes, stdout_truncated, mut written_file) = match stdout_res {
        StdoutCapture::Memory {
            bytes,
            total_bytes,
            truncated,
        } => {
            if !timed_out && !cancelled && stdout_cut_short {
                bail!(
                    "stdout stream did not reach EOF cleanly (a background descendant retained stdout)"
                );
            }
            (bytes, total_bytes, truncated, None)
        }
        StdoutCapture::File { staged, bytes } => {
            if succeeded && !stdout_cut_short {
                if guard.is_cancelled() {
                    staged.discard();
                    return Ok(cancelled_output());
                }
                let path = if let Some(dir) = default_rwd_dir {
                    let Some(export_id) = export_id else {
                        staged.discard();
                        bail!("export completed without reporting a valid run id");
                    };
                    match staged
                        .commit_to_cancellable(&dir.join(format!("{export_id}.rwd")), guard)?
                    {
                        Some(path) => path,
                        None => return Ok(cancelled_output()),
                    }
                } else {
                    staged.commit()?
                };
                (Vec::new(), bytes, false, Some((path, bytes)))
            } else {
                staged.discard();
                if succeeded && stdout_cut_short {
                    bail!("export stdout stream did not reach EOF cleanly before publication");
                }
                (Vec::new(), bytes, false, None)
            }
        }
    };

    if let Some((_, staged)) = staged_arg_file {
        if succeeded {
            if guard.is_cancelled() {
                staged.discard();
                return Ok(cancelled_output());
            }
            let bytes = std::fs::metadata(staged.temp_path())
                .map(|m| m.len())
                .unwrap_or(0);
            if bytes == 0 {
                let target = staged.target.clone();
                staged.discard();
                bail!(
                    "export command exited 0 without writing any bytes to {}",
                    target.display()
                );
            }
            let path = staged.commit()?;
            written_file = Some((path, bytes));
        } else {
            staged.discard();
        }
    }

    Ok(RunOutput {
        exit_code,
        signal,
        stdout,
        stdout_total_bytes,
        stdout_truncated,
        stderr,
        failure,
        written_file,
        timed_out,
        cancelled,
    })
}

fn cancelled_output() -> RunOutput {
    RunOutput {
        exit_code: None,
        signal: Some(libc::SIGTERM),
        stdout: Vec::new(),
        stdout_total_bytes: 0,
        stdout_truncated: false,
        stderr: "cancelled by client".to_string(),
        failure: None,
        written_file: None,
        timed_out: false,
        cancelled: true,
    }
}

/// Reader wrapper over a pipe fd that polls with a short timeout and exits
/// immediately once `stop` is raised (even if an escaped process keeps writing
/// to the pipe), recording `aborted = true` so incomplete staged exports are
/// never published.
struct StoppableFdReader<R: Read + AsRawFd> {
    inner: R,
    stop: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
}

impl<R: Read + AsRawFd> StoppableFdReader<R> {
    fn new(inner: R, stop: Arc<AtomicBool>, aborted: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            stop,
            aborted,
        }
    }
}

impl<R: Read + AsRawFd> Read for StoppableFdReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let fd = self.inner.as_raw_fd();
        loop {
            if self.stop.load(Ordering::Acquire) {
                self.aborted.store(true, Ordering::Release);
                return Ok(0);
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` points to one valid `pollfd` for our owned fd.
            let ready = unsafe { libc::poll(&mut pfd, 1, 25) };
            if ready < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if ready == 0 {
                continue;
            }
            return self.inner.read(buf);
        }
    }
}

/// Writes `data` to `stdin` in small POSIX-atomic pipe chunks (`<= 512` bytes)
/// gated by `poll(POLLOUT, 25ms)` so shutdown or cancellation can abort even if
/// the child stops reading stdin.
fn write_stdin_stoppable(mut stdin: ChildStdin, data: &[u8], stop: &AtomicBool) {
    const CHUNK: usize = 512;
    let fd = stdin.as_raw_fd();
    let mut offset = 0usize;
    while offset < data.len() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd` for our owned stdin fd.
        let ready = unsafe { libc::poll(&mut pfd, 1, 25) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if ready == 0 {
            continue;
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return;
        }
        let end = (offset + CHUNK).min(data.len());
        match stdin.write(&data[offset..end]) {
            Ok(0) => return,
            Ok(n) => offset += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    let _ = stdin.flush();
}

/// Immediately sends SIGKILL to `child`'s process group and reaps `child`.
pub(crate) fn kill_group_and_reap(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    signal_process_group(child.id(), libc::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
}

/// Waits for `child` using `WNOWAIT` so the leader's PID/PGID stays reserved
/// until all pipe workers finish (or any surviving descendants are terminated).
/// Sets `stop_pipes` if any pipe remains open after process-group cleanup so
/// `join()` on stdin/stdout/stderr workers always completes promptly.
fn wait_with_controls(
    child: &mut Child,
    guard: &RequestGuard,
    deadline: Option<Instant>,
    stdin_done: &AtomicBool,
    stdout_done: &AtomicBool,
    stderr_done: &AtomicBool,
    stop_pipes: &AtomicBool,
) -> Result<(ExitStatus, bool, bool)> {
    let pgid = child.id();
    let mut timed_out = false;
    let mut cancelled = false;
    let mut stop_sent_at: Option<Instant> = None;

    let all_pipes_done = || {
        stdin_done.load(Ordering::Acquire)
            && stdout_done.load(Ordering::Acquire)
            && stderr_done.load(Ordering::Acquire)
    };

    loop {
        let leader_exited = peek_child_exited(pgid).unwrap_or(false);
        if leader_exited {
            // Wait briefly for pipes to drain naturally once the leader exits.
            let drain_deadline = Instant::now() + DESCENDANT_GRACE;
            while Instant::now() < drain_deadline {
                if all_pipes_done() {
                    break;
                }
                thread::sleep(WAIT_POLL);
            }
            // If a descendant is still holding any pipe open (or we are
            // stopping due to cancel/timeout), tear down the process group
            // BEFORE reaping the leader so `pgid` cannot be reused.
            let pipes_open = !all_pipes_done();
            if pipes_open || stop_sent_at.is_some() {
                if stop_sent_at.is_none() {
                    signal_process_group(pgid, libc::SIGTERM);
                    let desc_deadline = Instant::now() + DESCENDANT_GRACE;
                    while Instant::now() < desc_deadline {
                        if !process_group_alive(pgid) || all_pipes_done() {
                            break;
                        }
                        thread::sleep(WAIT_POLL);
                    }
                }
                if !all_pipes_done() || process_group_alive(pgid) {
                    signal_process_group(pgid, libc::SIGKILL);
                }
            }
            let status = child.wait()?;
            // Give killed descendants a brief moment to close fds; if a helper
            // in a separate process group still holds a pipe open, wake all
            // pipe workers so `join()` stays bounded.
            let final_deadline = Instant::now() + Duration::from_millis(50);
            while Instant::now() < final_deadline {
                if all_pipes_done() {
                    break;
                }
                thread::sleep(WAIT_POLL);
            }
            if !all_pipes_done() {
                stop_pipes.store(true, Ordering::Release);
            }
            let was_cancelled = cancelled || (stop_sent_at.is_none() && guard.is_cancelled());
            return Ok((status, timed_out, was_cancelled));
        }

        if stop_sent_at.is_none() {
            if guard.is_cancelled() {
                cancelled = true;
                signal_process_group(pgid, libc::SIGTERM);
                stop_sent_at = Some(Instant::now());
            } else if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                signal_process_group(pgid, libc::SIGTERM);
                stop_sent_at = Some(Instant::now());
            }
        } else if stop_sent_at.is_some_and(|t| t.elapsed() >= STOP_GRACE) {
            signal_process_group(pgid, libc::SIGKILL);
            let status = child.wait()?;
            stop_pipes.store(true, Ordering::Release);
            return Ok((status, timed_out, cancelled));
        }

        thread::sleep(WAIT_POLL);
    }
}

enum StdoutCapture {
    Memory {
        bytes: Vec<u8>,
        total_bytes: u64,
        truncated: bool,
    },
    File {
        staged: StagedFile,
        bytes: u64,
    },
}

fn drain_stdout_bounded(mut reader: impl Read, limit: usize) -> Result<StdoutCapture> {
    let mut bytes = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut truncated = false;
    let mut buf = [0u8; 8192];

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        if bytes.len() < limit {
            let take = (limit - bytes.len()).min(n);
            bytes.extend_from_slice(&buf[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }

    Ok(StdoutCapture::Memory {
        bytes,
        total_bytes,
        truncated,
    })
}

fn drain_stdout_to_file(mut reader: impl Read, mut staged: StagedFile) -> Result<StdoutCapture> {
    let mut total_bytes: u64 = 0;
    let mut buf = [0u8; 16384];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if let Err(err) = staged.write_all(&buf[..n]) {
            staged.discard();
            return Err(err);
        }
        total_bytes = total_bytes.saturating_add(n as u64);
    }
    if let Err(err) = staged.flush() {
        staged.discard();
        return Err(err);
    }
    Ok(StdoutCapture::File {
        staged,
        bytes: total_bytes,
    })
}

/// Reads raw bytes in fixed-size chunks, splits on `\n`, bounds each line to
/// `MAX_LINE_BYTES`, converts invalid UTF-8 lossily, and always drains to EOF.
pub(crate) fn drain_lines_bounded(mut reader: impl Read, mut on_line: impl FnMut(String)) {
    let mut chunk = [0u8; 8192];
    let mut line_buf: Vec<u8> = Vec::new();

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                if !line_buf.is_empty() {
                    if line_buf.ends_with(b"\r") {
                        line_buf.pop();
                    }
                    on_line(String::from_utf8_lossy(&line_buf).into_owned());
                    line_buf.clear();
                }
                break;
            }
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' {
                        if line_buf.ends_with(b"\r") {
                            line_buf.pop();
                        }
                        on_line(String::from_utf8_lossy(&line_buf).into_owned());
                        line_buf.clear();
                    } else if line_buf.len() < MAX_LINE_BYTES {
                        line_buf.push(b);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Tracks strictly monotonic MCP progress values across multiple replay and
/// search phases emitted on one request's progress token.
#[derive(Debug, Default)]
struct ProgressTracker {
    emitted: u64,
    phase_offset: u64,
    current_phase_max: u64,
    active_replay: Option<(String, u64, u64)>,
    in_search: bool,
}

impl ProgressTracker {
    fn on_replay(&mut self, r: &Replaying) -> u64 {
        let key = (r.run.clone(), r.from, r.to);
        if self.in_search || self.active_replay.as_ref() != Some(&key) {
            self.phase_offset = self.phase_offset.saturating_add(self.current_phase_max);
            self.current_phase_max = 0;
            self.active_replay = Some(key);
            self.in_search = false;
        }
        let local = r.at.saturating_sub(r.from);
        self.current_phase_max = self.current_phase_max.max(local);
        let candidate = self.phase_offset.saturating_add(self.current_phase_max);
        let next = candidate.max(self.emitted.saturating_add(1));
        self.emitted = next;
        next
    }

    fn on_search(&mut self, s: &Searching) -> u64 {
        if !self.in_search {
            self.phase_offset = self.phase_offset.saturating_add(self.current_phase_max);
            self.current_phase_max = 0;
            self.active_replay = None;
            self.in_search = true;
        }
        self.current_phase_max = self.current_phase_max.max(s.steps);
        let candidate = self.phase_offset.saturating_add(self.current_phase_max);
        let next = candidate.max(self.emitted.saturating_add(1));
        self.emitted = next;
        next
    }
}

fn drain_stderr(
    reader: impl Read,
    progress: Option<ProgressCallback>,
) -> (String, Option<Failure>, Option<String>) {
    let mut kept = String::new();
    let mut failure: Option<Failure> = None;
    let mut export_id: Option<String> = None;
    let mut tracker = ProgressTracker::default();

    drain_lines_bounded(reader, |line| {
        if let Some(replaying) = Replaying::parse(&line) {
            if let Some(cb) = &progress {
                let monotonic = tracker.on_replay(&replaying);
                let msg = format!(
                    "replaying run {} from step {} to {} (at step {})",
                    replaying.run, replaying.from, replaying.to, replaying.at
                );
                cb(monotonic, msg);
            }
            return;
        }
        if let Some(searching) = Searching::parse(&line) {
            if let Some(cb) = &progress {
                let monotonic = tracker.on_search(&searching);
                let msg = format!(
                    "{:?} window {}..{} (reached step {}, {} writes, {} reads)",
                    searching.phase,
                    searching.window.0,
                    searching.window.1,
                    searching.reached,
                    searching.writes,
                    searching.reads
                );
                cb(monotonic, msg);
            }
            return;
        }
        if let Some(parsed) = Failure::parse(&line) {
            failure = Some(parsed);
            return;
        }
        if let Some(id) = line.strip_prefix("export_id=") {
            let trimmed = id.trim();
            if rewind_trace::manifest::RunId::parse(trimmed).is_some() {
                export_id = Some(trimmed.to_string());
                return;
            }
        }
        if kept.len() < MAX_STDERR_BYTES {
            if !kept.is_empty() {
                kept.push('\n');
            }
            let remaining = MAX_STDERR_BYTES - kept.len();
            if line.len() <= remaining {
                kept.push_str(&line);
            } else {
                let mut cut = remaining;
                while cut > 0 && !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                kept.push_str(&line[..cut]);
            }
        }
    });

    (kept, failure, export_id)
}

/// Private sibling temporary file for stage-then-commit writes. Follows
/// symlinks to their regular destination, rejects unsupported special files
/// (directories, FIFOs, sockets, devices) before spawning, keeps cleanup armed
/// until publication succeeds, and preserves existing regular-file permissions.
struct StagedFile {
    target: PathBuf,
    resolved_target: PathBuf,
    pending_temp: Option<PathBuf>,
    file: Option<File>,
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn resolve_symlink_chain(target: &Path) -> Result<PathBuf> {
    let mut current = target.to_path_buf();
    for _ in 0..32 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = std::fs::read_link(&current)
                    .with_context(|| format!("reading symlink {}", current.display()))?;
                if link.is_absolute() {
                    current = link;
                } else {
                    let base = current.parent().unwrap_or_else(|| Path::new("."));
                    current = base.join(link);
                }
            }
            _ => return Ok(current),
        }
    }
    bail!("too many levels of symbolic links: {}", target.display())
}

impl StagedFile {
    fn create(target: &Path) -> Result<Self> {
        Self::create_inner(target, None)
    }

    /// Creates a private staged file in `dir` before the final filename is
    /// known (used by `rewind export` when `output` is omitted).
    fn create_in_dir(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating directory {}", dir.display()))?;
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let temp = dir.join(format!(".rewind-mcp-{pid}-{seq}.tmp"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
            {
                Ok(file) => {
                    return Ok(Self {
                        target: dir.to_path_buf(),
                        resolved_target: dir.to_path_buf(),
                        pending_temp: Some(temp),
                        file: Some(file),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("creating staging file in {}", dir.display()));
                }
            }
        }
        bail!("could not allocate staging file in {}", dir.display());
    }

    /// Creates a private staged file preserving `target`'s extension (so
    /// format-by-extension tools such as `cluster video` pick the right format).
    fn create_preserving_ext(target: &Path) -> Result<Self> {
        let ext = target
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()));
        Self::create_inner(target, ext)
    }

    fn validate_regular_target(target: &Path) -> Result<PathBuf> {
        if let Ok(meta) = std::fs::metadata(target) {
            if meta.is_dir() {
                bail!("{} is a directory", target.display());
            }
            if !meta.is_file() {
                bail!(
                    "{} is not a regular file (FIFOs, sockets, and devices are not supported for staged exports)",
                    target.display()
                );
            }
        }
        resolve_symlink_chain(target)
    }

    fn create_inner(target: &Path, preserve_ext: Option<&str>) -> Result<Self> {
        let resolved_target = Self::validate_regular_target(target)?;
        let parent = resolved_target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        std::fs::create_dir_all(&parent)
            .with_context(|| format!("creating parent directory {}", parent.display()))?;

        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = match preserve_ext {
                Some(ext) => format!(".rewind-mcp-{pid}-{seq}.{ext}"),
                None => format!(".rewind-mcp-{pid}-{seq}.tmp"),
            };
            let temp = parent.join(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
            {
                Ok(file) => {
                    return Ok(Self {
                        target: target.to_path_buf(),
                        resolved_target,
                        pending_temp: Some(temp),
                        file: Some(file),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("creating staging file for {}", target.display())
                    });
                }
            }
        }
        bail!(
            "could not allocate staging file next to {}",
            target.display()
        );
    }

    fn close_handle(&mut self) {
        drop(self.file.take());
    }

    fn temp_path(&self) -> &Path {
        self.pending_temp
            .as_deref()
            .expect("staging file path present before commit/discard")
    }

    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        let file = self
            .file
            .as_mut()
            .context("staging file already closed before write")?;
        file.write_all(data)
            .with_context(|| format!("writing staging file for {}", self.target.display()))
    }

    fn flush(&mut self) -> Result<()> {
        let file = self
            .file
            .as_mut()
            .context("staging file already closed before flush")?;
        file.flush()
            .with_context(|| format!("flushing staging file for {}", self.target.display()))
    }

    fn commit(self) -> Result<PathBuf> {
        let target = self.target.clone();
        let resolved = self.resolved_target.clone();
        self.commit_resolved(&target, &resolved)
    }

    /// Validates `target` (rejecting directories and special files, following
    /// symlinks) and durably publishes the staged file to it. Uses a direct
    /// rename whenever the staging directory and resolved destination share a
    /// filesystem (`st_dev`), and only streams into a sibling staging file next
    /// to `resolved` on a true cross-volume destination, checking `guard`
    /// cancellation throughout the copy.
    fn commit_to_cancellable(self, target: &Path, guard: &RequestGuard) -> Result<Option<PathBuf>> {
        if guard.is_cancelled() {
            self.discard();
            return Ok(None);
        }
        let resolved = Self::validate_regular_target(target)?;
        let temp_dir = self.pending_temp.as_deref().and_then(Path::parent);
        let resolved_dir = resolved
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(resolved_dir)
            .with_context(|| format!("creating parent directory {}", resolved_dir.display()))?;
        let same_fs = match (
            temp_dir.and_then(|p| std::fs::metadata(p).ok()),
            std::fs::metadata(resolved_dir).ok(),
        ) {
            (Some(a), Some(b)) => a.dev() == b.dev(),
            _ => false,
        };
        if !same_fs {
            return self.copy_to_sibling_and_commit(target, guard);
        }
        if guard.is_cancelled() {
            self.discard();
            return Ok(None);
        }
        self.commit_resolved(target, &resolved).map(Some)
    }

    fn copy_to_sibling_and_commit(
        mut self,
        target: &Path,
        guard: &RequestGuard,
    ) -> Result<Option<PathBuf>> {
        if guard.is_cancelled() {
            self.discard();
            return Ok(None);
        }
        drop(self.file.take());
        let temp_path = self
            .pending_temp
            .as_deref()
            .context("staging file already discarded")?;
        let mut src = File::open(temp_path)
            .with_context(|| format!("opening staging file {}", temp_path.display()))?;
        let mut sibling = Self::create(target)?;
        let mut buf = [0u8; 16384];
        loop {
            if guard.is_cancelled() {
                sibling.discard();
                self.discard();
                return Ok(None);
            }
            let n = src
                .read(&mut buf)
                .with_context(|| format!("reading staging file {}", temp_path.display()))?;
            if n == 0 {
                break;
            }
            sibling.write_all(&buf[..n])?;
        }
        sibling.flush()?;
        if guard.is_cancelled() {
            sibling.discard();
            self.discard();
            return Ok(None);
        }
        let committed = sibling.commit()?;
        self.discard();
        Ok(Some(committed))
    }

    fn commit_resolved(mut self, target: &Path, resolved_target: &Path) -> Result<PathBuf> {
        drop(self.file.take());
        let temp = self
            .pending_temp
            .as_ref()
            .context("staging file already discarded")?;

        // Preserve existing regular file permissions when replacing an existing
        // target; brand-new files stay private (0o600). `place_with_permissions`
        // opens `temp` before applying permissions so write-only targets (such
        // as `0200`) still sync cleanly, and opens the destination parent
        // directory before rename so `0300` directories fail without mutating
        // `resolved_target`.
        let preserved_perms = std::fs::symlink_metadata(resolved_target)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| m.permissions());
        rewind_core::image::place_with_permissions(temp, resolved_target, preserved_perms)
            .with_context(|| {
                format!(
                    "committing {} to {}",
                    temp.display(),
                    resolved_target.display()
                )
            })?;
        // Disarm cleanup ONLY after durable placement succeeds.
        self.pending_temp = None;
        Ok(target.to_path_buf())
    }

    fn discard(mut self) {
        drop(self.file.take());
        if let Some(temp) = self.pending_temp.take() {
            let _ = std::fs::remove_file(temp);
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some(temp) = self.pending_temp.take() {
            let _ = std::fs::remove_file(temp);
        }
    }
}

/// Encodes `bytes` as standard RFC 4648 base64 (with `=` padding).
pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let (chunks, rem) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    #[test]
    fn base64_encodes_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_base64(&[0x00, 0xff, 0x80]), "AP+A");
    }

    #[test]
    fn staged_file_preserves_permissions_symlinks_extensions_and_cleans_up_on_failed_rename() {
        let dir = std::env::temp_dir().join(format!("rewind-mcp-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Abandoned staged file is removed on Drop and created 0o600.
        let abandoned = dir.join("abandoned.mp4");
        {
            let mut staged = StagedFile::create_preserving_ext(&abandoned).unwrap();
            assert_eq!(
                staged.temp_path().extension().and_then(|e| e.to_str()),
                Some("mp4")
            );
            let temp_mode = std::fs::metadata(staged.temp_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(temp_mode, 0o600, "temp file must be private 0o600");
            staged.write_all(b"partial").unwrap();
        }
        assert!(!abandoned.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // 2. Replacing an existing private file preserves its mode.
        let private = dir.join("private.bin");
        std::fs::write(&private, b"old").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mut staged = StagedFile::create(&private).unwrap();
        staged.write_all(b"new").unwrap();
        staged.flush().unwrap();
        staged.commit().unwrap();
        assert_eq!(std::fs::read(&private).unwrap(), b"new");
        let final_mode = std::fs::metadata(&private).unwrap().permissions().mode() & 0o777;
        assert_eq!(final_mode, 0o640);

        // 3. Symlink destination updates the target while keeping the symlink intact.
        let link = dir.join("latest.bin");
        symlink(&private, &link).unwrap();
        let mut staged = StagedFile::create(&link).unwrap();
        staged.write_all(b"via-link").unwrap();
        staged.flush().unwrap();
        staged.commit().unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&private).unwrap(), b"via-link");

        // 4. Failed commit over a directory (created after staging) cleans up temp.
        let racer = dir.join("race-target");
        let mut staged = StagedFile::create(&racer).unwrap();
        staged.write_all(b"cannot-replace-dir").unwrap();
        staged.flush().unwrap();
        std::fs::create_dir(&racer).unwrap();
        assert!(staged.commit().is_err());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".rewind-mcp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        // 5. Special files (FIFOs) are rejected immediately without blocking.
        let fifo = dir.join("export.fifo");
        let fifo_c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: `fifo_c` is a valid NUL-terminated path for `mkfifo`.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert!(
            StagedFile::create(&fifo).is_err(),
            "FIFO destination must be rejected before spawning"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn leader_exiting_first_still_cleans_up_descendant_holding_pipes_open() {
        // Leader exits 0 immediately while a background `sleep 30` keeps stdout
        // and stderr open. Worker must NOT hang in `join()`.
        let active = ActiveRequests::new();
        let guard = active.try_register("leader-first".into(), 4).unwrap();
        let mut cmd = Command::new("/bin/sh");
        configure_process_group(&mut cmd);
        cmd.arg("-c")
            .arg("sleep 30 & echo leader-done; exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let stdout_pipe = child.stdout.take().unwrap();
        let stderr_pipe = child.stderr.take().unwrap();
        let stop_pipes = Arc::new(AtomicBool::new(false));
        let stdin_done = AtomicBool::new(true);
        let stdout_done = Arc::new(AtomicBool::new(false));
        let stderr_done = Arc::new(AtomicBool::new(false));
        let out_flag = Arc::clone(&stdout_done);
        let err_flag = Arc::clone(&stderr_done);
        let out_reader = StoppableFdReader::new(
            stdout_pipe,
            Arc::clone(&stop_pipes),
            Arc::new(AtomicBool::new(false)),
        );
        let err_reader = StoppableFdReader::new(
            stderr_pipe,
            Arc::clone(&stop_pipes),
            Arc::new(AtomicBool::new(false)),
        );
        let out_t = thread::spawn(move || {
            let res = drain_stdout_bounded(out_reader, 1024);
            out_flag.store(true, Ordering::Release);
            res
        });
        let err_t = thread::spawn(move || {
            let res = drain_stderr(err_reader, None);
            err_flag.store(true, Ordering::Release);
            res
        });

        let started = Instant::now();
        let (status, timed_out, cancelled) = wait_with_controls(
            &mut child,
            &guard,
            None,
            &stdin_done,
            &stdout_done,
            &stderr_done,
            &stop_pipes,
        )
        .unwrap();
        let out = out_t.join().unwrap().unwrap();
        let _ = err_t.join().unwrap();

        assert_eq!(status.code(), Some(0));
        assert!(!timed_out);
        assert!(!cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "descendant held pipes open too long after leader exit: {:?}",
            started.elapsed()
        );
        if let StdoutCapture::Memory { bytes, .. } = out {
            assert!(String::from_utf8_lossy(&bytes).contains("leader-done"));
        }
    }

    #[test]
    fn separate_session_descendant_holding_stderr_does_not_hang_pipe_joins() {
        // Create an OS pipe shared between the leader (`/bin/true`) and a
        // separate-pgrp helper (`/bin/sleep 30`) so the helper survives the
        // leader's process-group cleanup and keeps the pipe open;
        // StoppableFdReader must finish promptly once `stop_pipes` is raised.
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid two-element buffer for `pipe`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: fresh exclusively owned pipe descriptors.
        let pipe_read = unsafe { File::from_raw_fd(fds[0]) };
        // SAFETY: fresh exclusively owned pipe descriptor.
        let pipe_write = unsafe { File::from_raw_fd(fds[1]) };
        let helper_write = pipe_write.try_clone().unwrap();

        let mut helper_cmd = Command::new("/bin/sleep");
        configure_process_group(&mut helper_cmd);
        let mut helper = helper_cmd
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(helper_write))
            .spawn()
            .unwrap();

        let active = ActiveRequests::new();
        let guard = active.try_register("setsid-test".into(), 4).unwrap();
        let mut cmd = Command::new("/bin/sh");
        configure_process_group(&mut cmd);
        cmd.arg("-c")
            .arg("exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(pipe_write));
        let mut child = cmd.spawn().unwrap();

        let stop_pipes = Arc::new(AtomicBool::new(false));
        let stdin_done = AtomicBool::new(true);
        let stdout_done = AtomicBool::new(true);
        let stderr_done = Arc::new(AtomicBool::new(false));
        let err_flag = Arc::clone(&stderr_done);
        let err_aborted = Arc::new(AtomicBool::new(false));
        let err_reader =
            StoppableFdReader::new(pipe_read, Arc::clone(&stop_pipes), Arc::clone(&err_aborted));
        let err_t = thread::spawn(move || {
            let res = drain_stderr(err_reader, None);
            err_flag.store(true, Ordering::Release);
            res
        });

        let started = Instant::now();
        let _ = wait_with_controls(
            &mut child,
            &guard,
            None,
            &stdin_done,
            &stdout_done,
            &stderr_done,
            &stop_pipes,
        )
        .unwrap();
        let _ = err_t.join().unwrap();
        assert!(
            err_aborted.load(Ordering::Acquire),
            "escaped helper holding pipe open must mark reader aborted"
        );

        let _ = helper.kill();
        let _ = helper.wait();

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "escaped separate-pgrp helper hung pipe joins for {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn stoppable_reader_exits_immediately_even_when_pipe_stays_continuously_readable() {
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid two-element buffer for `pipe`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: fresh exclusively owned pipe descriptors.
        let pipe_read = unsafe { File::from_raw_fd(fds[0]) };
        // SAFETY: fresh exclusively owned pipe descriptor.
        let mut pipe_write = unsafe { File::from_raw_fd(fds[1]) };
        pipe_write.write_all(b"continuous-bytes").unwrap();

        let stop = Arc::new(AtomicBool::new(true));
        let aborted = Arc::new(AtomicBool::new(false));
        let mut reader = StoppableFdReader::new(pipe_read, stop, Arc::clone(&aborted));
        let mut buf = [0u8; 64];
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
        assert!(aborted.load(Ordering::Acquire));
    }

    #[test]
    fn cancellation_and_timeout_kill_descendants_holding_pipes_open() {
        let active = ActiveRequests::new();
        let guard = active.try_register("pgid-test".into(), 4).unwrap();
        let mut cmd = Command::new("/bin/sh");
        configure_process_group(&mut cmd);
        cmd.arg("-c")
            .arg("sleep 30 & echo started; wait")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let stdout_pipe = child.stdout.take().unwrap();
        let stderr_pipe = child.stderr.take().unwrap();
        let stop_pipes = Arc::new(AtomicBool::new(false));
        let stdin_done = AtomicBool::new(true);
        let stdout_done = Arc::new(AtomicBool::new(false));
        let stderr_done = Arc::new(AtomicBool::new(false));
        let out_flag = Arc::clone(&stdout_done);
        let err_flag = Arc::clone(&stderr_done);
        let out_reader = StoppableFdReader::new(
            stdout_pipe,
            Arc::clone(&stop_pipes),
            Arc::new(AtomicBool::new(false)),
        );
        let err_reader = StoppableFdReader::new(
            stderr_pipe,
            Arc::clone(&stop_pipes),
            Arc::new(AtomicBool::new(false)),
        );
        let out_t = thread::spawn(move || {
            let res = drain_stdout_bounded(out_reader, 1024);
            out_flag.store(true, Ordering::Release);
            res
        });
        let err_t = thread::spawn(move || {
            let res = drain_stderr(err_reader, None);
            err_flag.store(true, Ordering::Release);
            res
        });

        let started = Instant::now();
        let deadline = Some(Instant::now() + Duration::from_millis(120));
        let (_status, timed_out, cancelled) = wait_with_controls(
            &mut child,
            &guard,
            deadline,
            &stdin_done,
            &stdout_done,
            &stderr_done,
            &stop_pipes,
        )
        .unwrap();
        let _ = out_t.join().unwrap().unwrap();
        let _ = err_t.join().unwrap();

        assert!(timed_out);
        assert!(!cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "descendant held pipes open too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cancellation_terminates_running_child_promptly() {
        let active = ActiveRequests::new();
        let guard = active.try_register("42".to_string(), 4).unwrap();
        let mut cmd = Command::new("/bin/sleep");
        configure_process_group(&mut cmd);
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let done = AtomicBool::new(true);
        let stop = AtomicBool::new(false);

        let active_c = Arc::clone(&active);
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            active_c.cancel("42");
        });

        let started = Instant::now();
        let (_status, timed_out, cancelled) =
            wait_with_controls(&mut child, &guard, None, &done, &done, &done, &stop).unwrap();
        cancel_thread.join().unwrap();
        assert!(cancelled);
        assert!(!timed_out);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn drain_stderr_tolerates_binary_and_long_lines_and_keeps_progress_monotonic() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"binary:\xff\xfe\xfd\n");
        let r1 = Replaying {
            run: "runA".into(),
            from: 10,
            at: 15,
            to: 20,
            elapsed_ms: 100,
        };
        let r2 = Replaying {
            run: "runA".into(),
            from: 10,
            at: 20,
            to: 20,
            elapsed_ms: 200,
        };
        let r3 = Replaying {
            run: "runB".into(),
            from: 0,
            at: 0,
            to: 50,
            elapsed_ms: 10,
        };
        let r4 = Replaying {
            run: "runB".into(),
            from: 0,
            at: 25,
            to: 50,
            elapsed_ms: 100,
        };
        payload.extend_from_slice(
            format!(
                "{}\n{}\n{}\n{}\n",
                r1.line(),
                r2.line(),
                r3.line(),
                r4.line()
            )
            .as_bytes(),
        );
        payload.extend(std::iter::repeat_n(b'x', 100_000));
        payload.push(b'\n');
        let fail = Failure {
            kind: rewind_trace::failure::Kind::Other,
            message: "final error preserved".into(),
        };
        payload.extend_from_slice(format!("{}\n", fail.line()).as_bytes());

        let seen: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let cb: ProgressCallback = Arc::new(move |val, _msg| {
            seen_cb.lock().unwrap().push(val);
        });

        let (stderr, parsed_failure, export_id) = drain_stderr(&payload[..], Some(cb));
        assert!(export_id.is_none());
        assert!(stderr.contains("binary:"));
        assert_eq!(
            parsed_failure.map(|f| f.message),
            Some("final error preserved".into())
        );
        let vals = seen.lock().unwrap().clone();
        assert_eq!(vals.len(), 4);
        for w in vals.windows(2) {
            assert!(w[1] > w[0], "progress must strictly increase: {vals:?}");
        }
    }

    #[test]
    fn drain_stderr_captures_valid_export_id_after_exhausting_stderr_cap_and_rejects_invalid() {
        let mut payload = Vec::new();
        // Exceed MAX_STDERR_BYTES (128 KiB) with verbose diagnostics before
        // emitting the final export_id marker.
        for _ in 0..3_000 {
            payload
                .extend_from_slice(b"verbose diagnostic line filling stderr retention buffer...\n");
        }
        payload.extend_from_slice(b"export_id=not-a-valid-run-id\n");
        payload.extend_from_slice(b"export_id=0123456789abcdef\n");

        let (stderr, failure, export_id) = drain_stderr(&payload[..], None);
        assert!(failure.is_none());
        assert_eq!(stderr.len(), MAX_STDERR_BYTES);
        assert_eq!(export_id.as_deref(), Some("0123456789abcdef"));

        // Invalid or truncated run IDs are never accepted as export_id.
        let (_, _, bad_id) = drain_stderr(&b"export_id=01234567\nexport_id=../escape\n"[..], None);
        assert!(bad_id.is_none());
    }

    #[test]
    fn staged_file_commit_to_renames_same_volume_handles_modes_and_cancels_copy() {
        let base = std::env::temp_dir().join(format!("rewind-mcp-xdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let workdir = base.join("workdir");
        let dest_dir = base.join("other-dir");
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let active = ActiveRequests::new();
        let guard = active.try_register("commit-test".into(), 4).unwrap();

        // 1. Same-volume cross-directory symlink renames directly (exact same
        // inode, zero copy) while preserving target mode and symlink.
        let real_target = dest_dir.join("archive.rwd");
        std::fs::write(&real_target, b"old-archive").unwrap();
        std::fs::set_permissions(&real_target, std::fs::Permissions::from_mode(0o640)).unwrap();

        let link = workdir.join("0123456789abcdef.rwd");
        symlink(&real_target, &link).unwrap();

        let mut staged = StagedFile::create_in_dir(&workdir).unwrap();
        let staged_ino = std::fs::metadata(staged.temp_path()).unwrap().ino();
        staged.write_all(b"new-archive-bytes").unwrap();
        staged.flush().unwrap();
        let published = staged.commit_to_cancellable(&link, &guard).unwrap();

        assert_eq!(published, Some(link.clone()));
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&real_target).unwrap(), b"new-archive-bytes");
        let final_meta = std::fs::metadata(&real_target).unwrap();
        assert_eq!(
            final_meta.ino(),
            staged_ino,
            "same-volume cross-directory symlink must rename directly without copying"
        );
        assert_eq!(final_meta.permissions().mode() & 0o777, 0o640);

        // 2. Replacing a write-only (0200) target succeeds and preserves 0200.
        let write_only = dest_dir.join("write-only.rwd");
        std::fs::write(&write_only, b"before-0200").unwrap();
        std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o200)).unwrap();
        let mut staged_wo = StagedFile::create(&write_only).unwrap();
        staged_wo.write_all(b"after-0200").unwrap();
        staged_wo.flush().unwrap();
        staged_wo.commit().unwrap();
        assert_eq!(
            std::fs::metadata(&write_only).unwrap().permissions().mode() & 0o777,
            0o200
        );
        std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&write_only).unwrap(), b"after-0200");

        // 3. Cross-volume copy helper honors cancellation and leaves target intact.
        let cancel_guard = active.try_register("cancel-copy".into(), 4).unwrap();
        active.cancel("cancel-copy");
        let mut staged_cancel = StagedFile::create_in_dir(&workdir).unwrap();
        staged_cancel.write_all(b"should-not-commit").unwrap();
        staged_cancel.flush().unwrap();
        let res = staged_cancel
            .copy_to_sibling_and_commit(&real_target, &cancel_guard)
            .unwrap();
        assert!(res.is_none(), "cancelled cross-volume copy must abort");
        assert_eq!(std::fs::read(&real_target).unwrap(), b"new-archive-bytes");

        // 4. Unreadable 0300 destination directory fails BEFORE replacing the
        // existing destination when running unprivileged.
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let restricted_dir = base.join("dir-0300");
            std::fs::create_dir_all(&restricted_dir).unwrap();
            let existing = restricted_dir.join("keep.rwd");
            std::fs::write(&existing, b"keep-intact").unwrap();
            let mut staged_0300 = StagedFile::create(&existing).unwrap();
            staged_0300.write_all(b"must-not-replace").unwrap();
            staged_0300.flush().unwrap();
            std::fs::set_permissions(&restricted_dir, std::fs::Permissions::from_mode(0o300))
                .unwrap();
            let err = staged_0300.commit();
            std::fs::set_permissions(&restricted_dir, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            assert!(
                err.is_err(),
                "0300 unreadable parent dir must fail durable placement"
            );
            assert_eq!(
                std::fs::read(&existing).unwrap(),
                b"keep-intact",
                "0300 parent open failure must happen before rename mutates target"
            );
        }

        // No leftover temp files in either directory.
        for dir in [&workdir, &dest_dir] {
            let leftovers: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().contains(".rewind-mcp-"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "leftover temp files in {dir:?}: {leftovers:?}"
            );
        }

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn drain_stdout_honors_zero_and_small_limits() {
        let zero = drain_stdout_bounded(&b"hello"[..], 0).unwrap();
        let StdoutCapture::Memory {
            bytes,
            total_bytes,
            truncated,
        } = zero
        else {
            panic!("expected memory capture");
        };
        assert_eq!(bytes, b"");
        assert_eq!(total_bytes, 5);
        assert!(truncated);

        let three = drain_stdout_bounded(&b"hello"[..], 3).unwrap();
        let StdoutCapture::Memory {
            bytes,
            total_bytes,
            truncated,
        } = three
        else {
            panic!("expected memory capture");
        };
        assert_eq!(bytes, b"hel");
        assert_eq!(total_bytes, 5);
        assert!(truncated);
    }

    #[test]
    fn duplicate_and_capacity_limits_enforced_in_active_requests() {
        let active = ActiveRequests::new();
        let _g1 = active.try_register("1".into(), 2).unwrap();
        assert!(active.contains("1"));
        assert_eq!(
            active.try_register("1".into(), 2).unwrap_err(),
            RegisterError::DuplicateId
        );
        let _g2 = active.try_register("2".into(), 2).unwrap();
        assert_eq!(
            active.try_register("3".into(), 2).unwrap_err(),
            RegisterError::TooManyRequests
        );
    }
}
