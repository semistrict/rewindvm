//! Managed long-lived CLI subprocesses for `rewind cluster inspect`,
//! `rewind cluster serve`, and `rewind gdb --listen`.
//!
//! Each command prints one JSON ready line on standard output once listening
//! and runs in a dedicated process group. Startup is stage-then-commit: a
//! session slot is reserved before spawning and committed only after its ready
//! line parses as valid JSON; any failed, timed-out, or cancelled startup
//! terminates the process group and reaps the child. A single background
//! reaper thread reaps spontaneously exited sessions independently of `list`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rewind_trace::failure::Failure;
use serde_json::{Value, json};

use super::exec::{
    RequestGuard, configure_process_group, drain_lines_bounded, kill_group_and_reap,
    peek_child_exited, process_group_alive, signal_process_group,
};

/// Default timeout waiting for a managed session to print its ready JSON line.
pub(crate) const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum simultaneous managed sessions (including in-flight startups).
pub(crate) const MAX_SESSIONS: usize = 16;

/// Maximum bytes read while waiting for the single JSON ready line.
const MAX_READY_LINE_BYTES: usize = 256 * 1024;

/// Maximum lines of stderr retained per managed session for diagnostics.
const MAX_STDERR_LINES: usize = 128;

/// Grace period after closing stdin or sending SIGTERM before escalating.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Grace period for process-group descendants after leader exits on SIGTERM.
const DESCENDANT_GRACE: Duration = Duration::from_millis(200);

/// Poll interval while waiting for a starting or stopping session child.
const SHUTDOWN_POLL: Duration = Duration::from_millis(25);

/// Poll interval for the background spontaneous-exit reaper while sessions exist.
const REAPER_POLL: Duration = Duration::from_millis(75);

/// Kind of managed background CLI session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionKind {
    ClusterInspect,
    ClusterServe,
    GdbListen,
}

impl SessionKind {
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            SessionKind::ClusterInspect => "inspect",
            SessionKind::ClusterServe => "serve",
            SessionKind::GdbListen => "gdb",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            SessionKind::ClusterInspect => "cluster_inspect",
            SessionKind::ClusterServe => "cluster_serve",
            SessionKind::GdbListen => "gdb_listen",
        }
    }
}

/// Summary of an active managed session returned to MCP callers.
#[derive(Clone, Debug)]
pub(crate) struct SessionInfo {
    pub(crate) session_id: String,
    pub(crate) kind: SessionKind,
    pub(crate) pid: u32,
    pub(crate) ready: Value,
}

impl SessionInfo {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "kind": self.kind.label(),
            "pid": self.pid,
            "ready": self.ready,
        })
    }
}

#[derive(Debug)]
struct SessionHandle {
    info: SessionInfo,
    stdin: Option<ChildStdin>,
    child: Option<Child>,
}

#[derive(Debug, Default)]
struct SessionTable {
    next_id: u64,
    in_flight_starts: usize,
    shutdown: bool,
    sessions: BTreeMap<String, Arc<Mutex<SessionHandle>>>,
}

#[derive(Debug, Default)]
struct SessionState {
    table: Mutex<SessionTable>,
    reaper_cv: Condvar,
}

/// Owns all long-lived background CLI sessions started through MCP tools.
/// Call `shutdown()` explicitly to stop the reaper and propagate any reap
/// errors; `Drop` runs the same cleanup as a fallback.
#[derive(Debug)]
pub(crate) struct SessionManager {
    state: Arc<SessionState>,
    reaper_thread: Mutex<Option<JoinHandle<()>>>,
}

struct StartReservation<'a> {
    state: &'a SessionState,
    active: bool,
}

impl<'a> StartReservation<'a> {
    fn acquire(state: &'a SessionState) -> Result<Self> {
        let mut table = state.table.lock().unwrap_or_else(|e| e.into_inner());
        if table.shutdown {
            bail!("session manager is shutting down");
        }
        if table.sessions.len() + table.in_flight_starts >= MAX_SESSIONS {
            bail!(
                "maximum active managed sessions reached ({MAX_SESSIONS}); stop an existing session first"
            );
        }
        table.in_flight_starts += 1;
        Ok(Self {
            state,
            active: true,
        })
    }

    fn release(mut self) {
        if self.active {
            self.active = false;
            let mut table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
            table.in_flight_starts = table.in_flight_starts.saturating_sub(1);
        }
    }
}

impl Drop for StartReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let mut table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
            table.in_flight_starts = table.in_flight_starts.saturating_sub(1);
        }
    }
}

impl SessionManager {
    pub(crate) fn new() -> Result<Arc<Self>> {
        let state = Arc::new(SessionState::default());
        let reaper_state = Arc::clone(&state);
        let reaper_handle = thread::Builder::new()
            .name("mcp-session-reaper".into())
            .spawn(move || reaper_loop(reaper_state))
            .context("spawning MCP session reaper thread")?;
        Ok(Arc::new(Self {
            state,
            reaper_thread: Mutex::new(Some(reaper_handle)),
        }))
    }

    /// Starts a managed CLI session, waits for its single JSON ready line on
    /// standard output, and commits it to the session table only on success.
    pub(crate) fn start(
        self: &Arc<Self>,
        kind: SessionKind,
        exe: &Path,
        workdir: &Path,
        cli_args: &[String],
        startup_timeout: Duration,
        guard: &RequestGuard,
    ) -> Result<SessionInfo> {
        if guard.is_cancelled() {
            bail!("{} startup cancelled by client", kind.label());
        }
        let mut cmd = Command::new(exe);
        cmd.current_dir(workdir)
            .arg("--color")
            .arg("never")
            .arg("--errors")
            .arg("json")
            .args(cli_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        self.start_command(kind, cmd, startup_timeout, Some(guard))
    }

    pub(super) fn start_command(
        self: &Arc<Self>,
        kind: SessionKind,
        mut cmd: Command,
        startup_timeout: Duration,
        guard: Option<&RequestGuard>,
    ) -> Result<SessionInfo> {
        let deadline = Instant::now().checked_add(startup_timeout).ok_or_else(|| {
            anyhow::anyhow!("startup_timeout_seconds is out of representable range")
        })?;
        self.reap_exited();
        let reservation = StartReservation::acquire(&self.state)?;

        configure_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning child for {}", kind.label()))?;
        let pid = child.id();

        let stdin = child.stdin.take();
        let stdout = match child.stdout.take() {
            Some(p) => p,
            None => {
                kill_group_and_reap(&mut child);
                bail!("managed session child missing stdout pipe");
            }
        };
        let stderr = match child.stderr.take() {
            Some(p) => p,
            None => {
                kill_group_and_reap(&mut child);
                bail!("managed session child missing stderr pipe");
            }
        };

        let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_collector = Arc::clone(&stderr_lines);
        if let Err(err) = thread::Builder::new()
            .name("mcp-session-stderr".into())
            .spawn(move || {
                drain_lines_bounded(stderr, |line| {
                    let mut g = stderr_collector.lock().unwrap_or_else(|e| e.into_inner());
                    if g.len() >= MAX_STDERR_LINES {
                        g.remove(0);
                    }
                    g.push(line);
                });
            })
        {
            drop(stdin);
            kill_group_and_reap(&mut child);
            return Err(err).context("spawning session stderr reader thread");
        }

        let (ready_tx, ready_rx) = mpsc::channel::<Result<String>>();
        let weak_state: Weak<SessionState> = Arc::downgrade(&self.state);
        if let Err(err) = thread::Builder::new()
            .name("mcp-session-stdout".into())
            .spawn(move || {
                let mut reader = stdout;
                match read_first_line_bounded(&mut reader, MAX_READY_LINE_BYTES) {
                    Ok(Some(first_line)) => {
                        let _ = ready_tx.send(Ok(first_line));
                    }
                    Ok(None) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "session exited before printing its ready line"
                        )));
                        return;
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                }
                // Keep draining stdout in bounded chunks so the child never
                // blocks on a full pipe; wake the reaper on EOF.
                let mut discard = [0u8; 4096];
                while reader.read(&mut discard).is_ok_and(|n| n > 0) {}
                if let Some(state) = weak_state.upgrade() {
                    state.reaper_cv.notify_one();
                }
            })
        {
            drop(stdin);
            kill_group_and_reap(&mut child);
            return Err(err).context("spawning session stdout reader thread");
        }

        let ready_line = loop {
            if guard.is_some_and(RequestGuard::is_cancelled) {
                drop(stdin);
                let _ = terminate_group_and_reap(&mut child);
                bail!("{} startup cancelled by client", kind.label());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(stdin);
                let _ = terminate_group_and_reap(&mut child);
                let detail = format_startup_stderr(&stderr_lines);
                if detail.is_empty() {
                    bail!(
                        "{} did not become ready within {}s",
                        kind.label(),
                        startup_timeout.as_secs()
                    );
                }
                bail!(
                    "{} did not become ready within {}s: {detail}",
                    kind.label(),
                    startup_timeout.as_secs()
                );
            }
            match ready_rx.recv_timeout(remaining.min(SHUTDOWN_POLL)) {
                Ok(Ok(line)) => break line,
                Ok(Err(err)) => {
                    drop(stdin);
                    let _ = terminate_group_and_reap(&mut child);
                    let detail = format_startup_stderr(&stderr_lines);
                    if detail.is_empty() {
                        return Err(err);
                    }
                    bail!("{detail}");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    drop(stdin);
                    let _ = terminate_group_and_reap(&mut child);
                    let detail = format_startup_stderr(&stderr_lines);
                    if detail.is_empty() {
                        bail!("{} exited before becoming ready", kind.label());
                    }
                    bail!("{detail}");
                }
            }
        };

        let ready: Value = match serde_json::from_str(ready_line.trim()) {
            Ok(val) => val,
            Err(err) => {
                drop(stdin);
                let _ = terminate_group_and_reap(&mut child);
                bail!(
                    "{} printed invalid JSON ready line ({err}): {}",
                    kind.label(),
                    ready_line.trim()
                );
            }
        };

        // Commit into the session table only after startup succeeded.
        let mut table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
        if table.shutdown {
            drop(table);
            drop(stdin);
            let _ = terminate_group_and_reap(&mut child);
            bail!("session manager is shutting down");
        }
        table.next_id = table.next_id.saturating_add(1);
        let session_id = format!("{}-{}", kind.prefix(), table.next_id);
        let info = SessionInfo {
            session_id: session_id.clone(),
            kind,
            pid,
            ready,
        };
        table.sessions.insert(
            session_id,
            Arc::new(Mutex::new(SessionHandle {
                info: info.clone(),
                stdin,
                child: Some(child),
            })),
        );
        drop(table);
        reservation.release();
        self.state.reaper_cv.notify_one();
        Ok(info)
    }

    /// Reaps any sessions whose leader exited spontaneously, cleaning up any
    /// surviving process-group descendants before final reaping.
    pub(crate) fn reap_exited(&self) {
        reap_exited_state(&self.state);
    }

    /// Lists active sessions of `kind`, reaping any that have already exited.
    pub(crate) fn list(&self, kind: SessionKind) -> Vec<SessionInfo> {
        self.reap_exited();
        let handles: Vec<Arc<Mutex<SessionHandle>>> = {
            let table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
            table.sessions.values().cloned().collect()
        };
        handles
            .into_iter()
            .filter_map(|h| {
                let sess = h.lock().unwrap_or_else(|e| e.into_inner());
                if sess.child.is_some() && sess.info.kind == kind {
                    Some(sess.info.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Stops and reaps a session by id, keeping ownership in the table until
    /// termination and reaping are confirmed so a reap error can be retried.
    pub(crate) fn stop(
        &self,
        kind: SessionKind,
        session_id: &str,
        guard: Option<&RequestGuard>,
    ) -> Result<Value> {
        if guard.is_some_and(RequestGuard::is_cancelled) {
            bail!("stop request cancelled by client");
        }
        let handle = {
            let table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
            table.sessions.get(session_id).cloned().ok_or_else(|| {
                anyhow::anyhow!("no active {} session with id {session_id:?}", kind.label())
            })?
        };

        let (info, exit_code) = {
            let mut sess = handle.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_some_and(RequestGuard::is_cancelled) {
                bail!("stop request cancelled by client");
            }
            if sess.info.kind != kind {
                bail!(
                    "session {session_id:?} is {}, not {}",
                    sess.info.kind.label(),
                    kind.label()
                );
            }
            if sess.child.is_none() {
                bail!("no active {} session with id {session_id:?}", kind.label());
            }
            // Drop stdin first so `--exit-on-stdin-eof` exits cleanly.
            drop(sess.stdin.take());
            let child = sess.child.as_mut().expect("checked present above");
            let status = stop_child_gracefully(child)
                .with_context(|| format!("stopping {} session {session_id:?}", kind.label()))?;
            sess.child = None;
            (sess.info.clone(), status.code())
        };

        // Remove from the table ONLY after termination and reaping succeeded.
        let mut table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
        table.sessions.remove(session_id);

        Ok(json!({
            "session_id": info.session_id,
            "kind": info.kind.label(),
            "stopped": true,
            "exit_code": exit_code,
        }))
    }

    /// Stops and reaps all remaining sessions without discarding handles whose
    /// reaping failed, propagating any errors to explicit callers.
    pub(crate) fn stop_all(&self) -> Result<()> {
        let entries: Vec<(String, Arc<Mutex<SessionHandle>>)> = {
            let table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
            table
                .sessions
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        for (id, handle) in entries {
            let mut sess = handle.lock().unwrap_or_else(|e| e.into_inner());
            drop(sess.stdin.take());
            if let Some(child) = sess.child.as_mut() {
                match stop_child_gracefully(child) {
                    Ok(_) => {
                        sess.child = None;
                        removed.push(id);
                    }
                    Err(err) => {
                        errors.push(format!("{id}: {err}"));
                    }
                }
            } else {
                removed.push(id);
            }
        }
        if !removed.is_empty() {
            let mut table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
            for id in removed {
                table.sessions.remove(&id);
            }
        }
        if !errors.is_empty() {
            bail!("failed to reap session(s): {}", errors.join("; "));
        }
        Ok(())
    }

    /// Explicitly stops the background reaper thread and terminates/reaps all
    /// remaining sessions, propagating any reap errors to the caller.
    pub(crate) fn shutdown(&self) -> Result<()> {
        {
            let mut table = self.state.table.lock().unwrap_or_else(|e| e.into_inner());
            table.shutdown = true;
        }
        self.state.reaper_cv.notify_all();
        let handle = {
            let mut guard = self.reaper_thread.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
        self.stop_all()
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn reap_exited_state(state: &SessionState) {
    let entries: Vec<(String, Arc<Mutex<SessionHandle>>)> = {
        let table = state.table.lock().unwrap_or_else(|e| e.into_inner());
        table
            .sessions
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    };
    let mut exited = Vec::new();
    for (id, handle) in entries {
        let Ok(mut sess) = handle.try_lock() else {
            continue;
        };
        let is_done = match sess.child.as_mut() {
            None => true,
            Some(child) => match peek_child_exited(child.id()) {
                Ok(true) => finish_exited_child(child).is_ok(),
                Ok(false) => false,
                Err(_) => false,
            },
        };
        if is_done {
            sess.child = None;
            sess.stdin = None;
            exited.push(id);
        }
    }
    if !exited.is_empty() {
        let mut table = state.table.lock().unwrap_or_else(|e| e.into_inner());
        for id in exited {
            table.sessions.remove(&id);
        }
    }
}

fn reaper_loop(state: Arc<SessionState>) {
    loop {
        {
            let mut table = state.table.lock().unwrap_or_else(|e| e.into_inner());
            if table.shutdown {
                return;
            }
            if table.sessions.is_empty() {
                table = state
                    .reaper_cv
                    .wait(table)
                    .unwrap_or_else(|e| e.into_inner());
                if table.shutdown {
                    return;
                }
            } else {
                let (t, _) = state
                    .reaper_cv
                    .wait_timeout(table, REAPER_POLL)
                    .unwrap_or_else(|e| e.into_inner());
                if t.shutdown {
                    return;
                }
            }
        }
        reap_exited_state(&state);
    }
}

fn read_first_line_bounded(reader: &mut impl Read, max_bytes: usize) -> Result<Option<String>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                if line.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    if line.ends_with(b"\r") {
                        line.pop();
                    }
                    return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
                }
                if line.len() >= max_bytes {
                    bail!("session ready line exceeded {max_bytes} bytes");
                }
                line.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(anyhow::Error::new(e)),
        }
    }
}

fn format_startup_stderr(lines: &Arc<Mutex<Vec<String>>>) -> String {
    thread::sleep(Duration::from_millis(20));
    let text = {
        let guard = lines.lock().unwrap_or_else(|e| e.into_inner());
        guard.join("\n")
    };
    if let Some(failure) = Failure::last_in(&text) {
        return failure.message;
    }
    text.trim().to_string()
}

/// Cleans up any surviving descendants in an already-exited leader's process
/// group while the leader's PID/PGID is still reserved (`WNOWAIT`), then reaps
/// the leader.
fn finish_exited_child(child: &mut Child) -> std::io::Result<ExitStatus> {
    let pgid = child.id();
    let desc_deadline = Instant::now() + DESCENDANT_GRACE;
    while Instant::now() < desc_deadline {
        if !process_group_alive(pgid) {
            break;
        }
        thread::sleep(SHUTDOWN_POLL);
    }
    if process_group_alive(pgid) {
        signal_process_group(pgid, libc::SIGTERM);
        let term_deadline = Instant::now() + DESCENDANT_GRACE;
        while Instant::now() < term_deadline {
            if !process_group_alive(pgid) {
                break;
            }
            thread::sleep(SHUTDOWN_POLL);
        }
        signal_process_group(pgid, libc::SIGKILL);
    }
    child.wait()
}

fn stop_child_gracefully(child: &mut Child) -> std::io::Result<ExitStatus> {
    if let Some(status) = wait_until(child, SHUTDOWN_GRACE)? {
        return Ok(status);
    }
    terminate_group_and_reap(child)
}

fn terminate_group_and_reap(child: &mut Child) -> std::io::Result<ExitStatus> {
    let pgid = child.id();
    if peek_child_exited(pgid).unwrap_or(false) {
        return finish_exited_child(child);
    }
    signal_process_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    loop {
        if peek_child_exited(pgid).unwrap_or(false) {
            return finish_exited_child(child);
        }
        if Instant::now() >= deadline {
            signal_process_group(pgid, libc::SIGKILL);
            return child.wait();
        }
        thread::sleep(SHUTDOWN_POLL);
    }
}

fn wait_until(child: &mut Child, limit: Duration) -> std::io::Result<Option<ExitStatus>> {
    let pgid = child.id();
    let deadline = Instant::now() + limit;
    loop {
        if peek_child_exited(pgid)? {
            return finish_exited_child(child).map(Some);
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(SHUTDOWN_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::mcp::exec::ActiveRequests;

    fn sh_cmd(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    #[test]
    fn session_lifecycle_kind_guard_cancel_stop_and_background_reap() {
        let mgr = SessionManager::new().unwrap();

        // Start a session that prints a JSON ready line and waits for stdin EOF.
        let info = mgr
            .start_command(
                SessionKind::ClusterInspect,
                sh_cmd(r#"printf '{"at_ms":10,"forwards":[]}\n'; cat >/dev/null"#),
                Duration::from_secs(5),
                None,
            )
            .unwrap();
        assert_eq!(info.session_id, "inspect-1");
        assert_eq!(info.ready["at_ms"], 10);
        assert_eq!(mgr.list(SessionKind::ClusterInspect).len(), 1);
        assert_eq!(mgr.list(SessionKind::ClusterServe).len(), 0);

        // Pre-cancelled stop request must NOT terminate the live session.
        let active = ActiveRequests::new();
        let stop_guard = active.try_register("stop-1".into(), 4).unwrap();
        active.cancel("stop-1");
        assert!(
            mgr.stop(
                SessionKind::ClusterInspect,
                &info.session_id,
                Some(&stop_guard)
            )
            .is_err()
        );
        assert_eq!(mgr.list(SessionKind::ClusterInspect).len(), 1);

        // Wrong kind cannot stop or remove the live session.
        let wrong = mgr.stop(SessionKind::ClusterServe, &info.session_id, None);
        assert!(wrong.is_err());
        assert_eq!(mgr.list(SessionKind::ClusterInspect).len(), 1);

        // Failed startup with invalid JSON does not commit a session or leak slot.
        let bad = mgr.start_command(
            SessionKind::ClusterServe,
            sh_cmd("printf 'not-json\\n'"),
            Duration::from_secs(5),
            None,
        );
        assert!(bad.is_err());
        assert_eq!(mgr.list(SessionKind::ClusterServe).len(), 0);

        // Unrepresentable timeout fails BEFORE spawning.
        let overflow = mgr.start_command(
            SessionKind::GdbListen,
            sh_cmd("sleep 30"),
            Duration::from_secs(u64::MAX),
            None,
        );
        assert!(overflow.is_err());

        // Correct kind stops cleanly via stdin EOF.
        let stopped = mgr
            .stop(SessionKind::ClusterInspect, &info.session_id, None)
            .unwrap();
        assert_eq!(stopped["stopped"], true);
        assert_eq!(stopped["exit_code"], 0);
        assert_eq!(mgr.list(SessionKind::ClusterInspect).len(), 0);

        // Spontaneously exiting session (spawns a background descendant and
        // exits 80ms later) is reaped automatically by the background reaper
        // WITHOUT calling `list()`, AND terminates the descendant first.
        let pid_file = std::env::temp_dir().join(format!(
            "rewind-mcp-session-desc-{}.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pid_file);
        let script = format!(
            "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}'; printf '{{\"listen\":\"127.0.0.1:9999\"}}\\n'; exec 1>&-; sleep 0.08",
            pid_file.display()
        );
        let _ephemeral = mgr
            .start_command(
                SessionKind::GdbListen,
                sh_cmd(&script),
                Duration::from_secs(5),
                None,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let count = mgr.state.table.lock().unwrap().sessions.len();
            if count == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "background reaper did not reap spontaneous exit without list()"
            );
            thread::sleep(Duration::from_millis(25));
        }
        let desc_pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = std::fs::remove_file(&pid_file);
        // SAFETY: signal 0 checks whether the descendant process still exists.
        let desc_alive = unsafe { libc::kill(desc_pid, 0) };
        assert_ne!(
            desc_alive, 0,
            "surviving descendant {desc_pid} must be terminated before reaping session leader"
        );

        // Dropping the last Arc<SessionManager> must stop and join the reaper
        // thread cleanly (no Arc reference cycle holding SessionManager alive).
        let weak_state = Arc::downgrade(&mgr.state);
        drop(mgr);
        assert!(
            weak_state.upgrade().is_none(),
            "SessionManager drop must stop and join the reaper thread so state is freed"
        );
    }
}
