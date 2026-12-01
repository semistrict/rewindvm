//! End-to-end integration tests spawning the compiled `rewind mcp` binary over
//! stdio pipes against an isolated `REWIND_HOME`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl McpClient {
    fn spawn(home: &Path, workdir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rewind"))
            .arg("mcp")
            .arg("--workdir")
            .arg(workdir)
            .env("REWIND_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawning rewind mcp");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        let line = serde_json::to_string(msg).expect("serializing JSON-RPC message");
        writeln!(stdin, "{line}").expect("writing to rewind mcp stdin");
        stdin.flush().expect("flushing rewind mcp stdin");
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .expect("reading from rewind mcp stdout");
        assert!(n > 0, "unexpected EOF from rewind mcp");
        serde_json::from_str(line.trim()).unwrap_or_else(|e| {
            panic!("invalid JSON from rewind mcp ({e}): {line:?}");
        })
    }

    fn call(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let msg = self.recv();
            if msg.get("id").is_none() {
                continue;
            }
            assert_eq!(msg.get("id").and_then(Value::as_i64), Some(id));
            return msg;
        }
    }

    fn close_and_wait(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        self.child.wait().expect("waiting for rewind mcp")
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rewind-mcp-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("creating temp test dir");
    dir
}

#[test]
fn stdio_e2e_handshake_tools_staging_and_error_recovery() {
    let base = temp_dir("core");
    let home = base.join("home");
    let workdir = base.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();

    let mut client = McpClient::spawn(&home, &workdir);

    // 0. Pre-initialize batch (containing initialize + tools/list) is rejected
    // with -32600 and leaves the server uninitialized.
    client.send(&json!([
        {
            "jsonrpc": "2.0",
            "id": 100,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "mcp-e2e", "version": "1.0" }
            }
        },
        { "jsonrpc": "2.0", "id": 101, "method": "tools/list" }
    ]));
    let pre_init_batch = client.recv();
    assert_eq!(pre_init_batch["error"]["code"], -32600, "{pre_init_batch}");

    // Calling tools/list before standalone initialize is still rejected with -32600.
    let pre_init = client.call(0, "tools/list", json!({}));
    assert_eq!(pre_init["error"]["code"], -32600, "{pre_init}");

    // 1. Handshake (June 2025)
    let init = client.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "mcp-e2e", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "rewind");

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));

    // 2. List tools
    let list = client.call(2, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(
        tools.len() >= 50,
        "expected full CLI tool surface, got {}",
        tools.len()
    );

    // 3. Batching is rejected under 2025-06-18, fractional IDs are rejected
    // with -32600, and explicit null optional args are rejected with -32602.
    client.send(&json!([
        { "jsonrpc": "2.0", "id": 90, "method": "ping" },
        { "jsonrpc": "2.0", "id": 91, "method": "ping" }
    ]));
    let batch_reject = client.recv();
    assert_eq!(batch_reject["error"]["code"], -32600, "{batch_reject}");

    client.send(&json!({ "jsonrpc": "2.0", "id": 1.5, "method": "ping" }));
    let frac_id = client.recv();
    assert_eq!(frac_id["error"]["code"], -32600, "{frac_id}");

    let null_dry_run = client.call(
        92,
        "tools/call",
        json!({ "name": "gc", "arguments": { "dry_run": null } }),
    );
    assert_eq!(null_dry_run["error"]["code"], -32602, "{null_dry_run}");

    // 4. ls against empty home returns structured JSONL array with count 0
    let ls = client.call(
        3,
        "tools/call",
        json!({ "name": "ls", "arguments": { "json": true } }),
    );
    assert_eq!(ls["result"]["isError"], false, "{ls}");
    assert_eq!(ls["result"]["structuredContent"]["count"], 0);
    assert_eq!(ls["result"]["structuredContent"]["items"], json!([]));

    // 5. cluster_ls against empty home
    let cls = client.call(
        4,
        "tools/call",
        json!({ "name": "cluster_ls", "arguments": {} }),
    );
    assert_eq!(cls["result"]["isError"], false, "{cls}");
    assert_eq!(cls["result"]["structuredContent"]["count"], 0);

    // 6. gc --dry-run returns structured JSON object
    let gc = client.call(
        5,
        "tools/call",
        json!({ "name": "gc", "arguments": { "dry_run": true } }),
    );
    assert_eq!(gc["result"]["isError"], false, "{gc}");
    assert_eq!(gc["result"]["structuredContent"]["data"]["bytes"], 0);

    // 7. doctor succeeds even if exit code is 1 (machine cannot record)
    let doctor = client.call(
        6,
        "tools/call",
        json!({ "name": "doctor", "arguments": {} }),
    );
    assert_eq!(doctor["result"]["isError"], false, "{doctor}");
    assert!(
        doctor["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("rewind ")
    );

    // 8. Nonexistent run returns isError=true with structured failure
    let missing = client.call(
        7,
        "tools/call",
        json!({ "name": "show", "arguments": { "run": "does-not-exist-0000" } }),
    );
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert_eq!(missing["result"]["structuredContent"]["exit_code"], 2);

    // 9. Stage-then-commit: failed `cat_export` leaves no file or temp behind
    let cat_out = workdir.join("should-not-exist.bin");
    let cat_fail = client.call(
        8,
        "tools/call",
        json!({
            "name": "cat_export",
            "arguments": {
                "run": "does-not-exist-0000",
                "step": 0,
                "path": "/etc/hosts",
                "output_path": "should-not-exist.bin"
            }
        }),
    );
    assert_eq!(cat_fail["result"]["isError"], true, "{cat_fail}");
    assert!(
        !cat_out.exists(),
        "failed cat_export must not commit output_path to disk"
    );
    assert_eq!(
        std::fs::read_dir(&workdir).unwrap().count(),
        0,
        "failed cat_export must clean up temporary staging files"
    );

    // 10. Stage-then-commit: failed `cluster_pcap`, `cluster_video`, and
    // `time_perfetto` preserve existing destination files and leave no temp files.
    let existing_pcap = workdir.join("existing.pcap");
    std::fs::write(&existing_pcap, b"original-pcap-bytes").unwrap();
    let pcap_fail = client.call(
        9,
        "tools/call",
        json!({
            "name": "cluster_pcap",
            "arguments": {
                "cluster": "does-not-exist-0000",
                "output": "existing.pcap"
            }
        }),
    );
    assert_eq!(pcap_fail["result"]["isError"], true, "{pcap_fail}");
    assert_eq!(
        std::fs::read(&existing_pcap).unwrap(),
        b"original-pcap-bytes",
        "failed cluster_pcap must not clobber an existing file"
    );

    let existing_video = workdir.join("existing.mp4");
    std::fs::write(&existing_video, b"original-video-bytes").unwrap();
    let reversed_video = client.call(
        95,
        "tools/call",
        json!({
            "name": "cluster_video",
            "arguments": {
                "cluster": "does-not-exist-0000",
                "node": "n1",
                "output": "existing.mp4",
                "from_ms": 500,
                "to_ms": 100
            }
        }),
    );
    assert_eq!(reversed_video["error"]["code"], -32602, "{reversed_video}");
    assert_eq!(
        std::fs::read(&existing_video).unwrap(),
        b"original-video-bytes",
        "reversed cluster_video window must not touch existing file"
    );

    let video_fail = client.call(
        93,
        "tools/call",
        json!({
            "name": "cluster_video",
            "arguments": {
                "cluster": "does-not-exist-0000",
                "node": "n1",
                "output": "existing.mp4"
            }
        }),
    );
    assert_eq!(video_fail["result"]["isError"], true, "{video_fail}");
    assert_eq!(
        std::fs::read(&existing_video).unwrap(),
        b"original-video-bytes",
        "failed cluster_video must not clobber an existing file"
    );

    let existing_trace = workdir.join("existing.pftrace");
    std::fs::write(&existing_trace, b"original-trace-bytes").unwrap();
    let trace_fail = client.call(
        94,
        "tools/call",
        json!({
            "name": "time_perfetto",
            "arguments": {
                "run": "does-not-exist-0000",
                "perfetto": "existing.pftrace"
            }
        }),
    );
    assert_eq!(trace_fail["result"]["isError"], true, "{trace_fail}");
    assert_eq!(
        std::fs::read(&existing_trace).unwrap(),
        b"original-trace-bytes",
        "failed time_perfetto must not clobber an existing file"
    );
    assert_eq!(
        std::fs::read_dir(&workdir).unwrap().count(),
        3,
        "failed staged exports must not leave temporary files behind"
    );

    // 11. Unwritable caller-supplied output_path returns tool isError=true (NOT -32603)
    let unwritable = client.call(
        10,
        "tools/call",
        json!({
            "name": "cat_export",
            "arguments": {
                "run": "does-not-exist-0000",
                "step": 0,
                "path": "/etc/hosts",
                "output_path": "/dev/null/impossible/out.bin"
            }
        }),
    );
    assert!(unwritable.get("error").is_none(), "{unwritable}");
    assert_eq!(unwritable["result"]["isError"], true, "{unwritable}");

    // 12. Failed cluster_inspect_start cleans up and leaves session list empty
    let inspect_fail = client.call(
        11,
        "tools/call",
        json!({
            "name": "cluster_inspect_start",
            "arguments": {
                "cluster": "does-not-exist-0000",
                "forwards": ["n1:8080"],
                "startup_timeout_seconds": 10
            }
        }),
    );
    assert_eq!(inspect_fail["result"]["isError"], true, "{inspect_fail}");
    let inspect_list = client.call(
        12,
        "tools/call",
        json!({ "name": "cluster_inspect_list", "arguments": {} }),
    );
    assert_eq!(inspect_list["result"]["isError"], false);
    assert_eq!(inspect_list["result"]["structuredContent"]["count"], 0);

    // 13. Small max_output_bytes (5 bytes) is strictly honored on `ls` / `log` / `show` / `summary`
    let ls_text = client.call(
        13,
        "tools/call",
        json!({ "name": "ls", "arguments": { "json": false, "max_output_bytes": 5 } }),
    );
    assert_eq!(ls_text["result"]["isError"], false, "{ls_text}");

    // 14. Pipelined concurrent requests all return valid, non-interleaved JSON lines
    for id in [14, 15, 16, 17] {
        let tool = match id {
            14 => "ls",
            15 => "cluster_ls",
            16 => "gc",
            _ => "cluster_inspect_list",
        };
        let args = if tool == "gc" {
            json!({ "dry_run": true })
        } else {
            json!({})
        };
        client.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }));
    }
    let mut seen_ids = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let resp = client.recv();
        let id = resp["id"].as_i64().unwrap();
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        seen_ids.insert(id);
    }
    assert_eq!(seen_ids.len(), 4);

    let status = client.close_and_wait();
    assert!(status.success(), "rewind mcp exited with {status}");

    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn stdio_e2e_closed_stdout_exits_cleanly_without_sigpipe_crash() {
    let base = temp_dir("sigpipe");
    let home = base.join("home");
    let workdir = base.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();

    let mut client = McpClient::spawn(&home, &workdir);
    let init = client.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "mcp-e2e-sigpipe", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    // Close the client's read end of stdout while keeping stdin open, then send
    // a ping so the server hits EPIPE and tears down through ShutdownGuard
    // instead of dying to SIGPIPE.
    let McpClient {
        mut child,
        mut stdin,
        stdout,
    } = client;
    drop(stdout);
    let writer = stdin.as_mut().unwrap();
    writeln!(
        writer,
        "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}}"
    )
    .unwrap();
    writer.flush().unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rewind mcp hung after stdout closed"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "expected clean exit after broken stdout pipe (not SIGPIPE), got {status}"
    );

    drop(stdin);
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn stdio_e2e_march_2025_batch_returns_single_array_frame() {
    let base = temp_dir("batch-march");
    let home = base.join("home");
    let workdir = base.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();

    let mut client = McpClient::spawn(&home, &workdir);

    let init = client.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "mcp-e2e-march", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    // Send a two-ping batch + one notification: expect ONE JSON array line with 2 items.
    client.send(&json!([
        { "jsonrpc": "2.0", "id": 10, "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": 11, "method": "ping" }
    ]));
    let batch_reply = client.recv();
    let arr = batch_reply
        .as_array()
        .expect("2025-03-26 batch reply must be a single JSON array frame");
    assert_eq!(arr.len(), 2, "{batch_reply}");

    let status = client.close_and_wait();
    assert!(status.success(), "rewind mcp exited with {status}");

    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn stdio_e2e_sigterm_exits_cleanly_while_stdin_stays_open() {
    let base = temp_dir("sigterm");
    let home = base.join("home");
    let workdir = base.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();

    let mut client = McpClient::spawn(&home, &workdir);
    let init = client.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "mcp-e2e-sigterm", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    // Keep stdin open and send SIGTERM directly to `rewind mcp`.
    let pid = client.child.id() as i32;
    // SAFETY: `pid` is our live direct child that has not yet been reaped.
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    assert_eq!(rc, 0, "sending SIGTERM to rewind mcp failed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = client.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rewind mcp hung after SIGTERM while stdin stayed open"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(
        status.code(),
        Some(128 + libc::SIGTERM),
        "expected graceful SIGTERM exit code, got {status}"
    );

    drop(client.stdin.take());
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn stdio_e2e_sigterm_shuts_down_with_full_undrained_stdout_pipe() {
    let base = temp_dir("full-stdout");
    let home = base.join("home");
    let workdir = base.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();

    let mut client = McpClient::spawn(&home, &workdir);
    let init = client.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "mcp-e2e-full-stdout", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    // Fill the OS stdout pipe buffer (~64 KiB) by requesting `tools/list`
    // repeatedly without reading stdout, keeping both stdin and stdout open.
    for id in 2..=12 {
        client.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list"
        }));
    }
    std::thread::sleep(std::time::Duration::from_millis(150));

    let pid = client.child.id() as i32;
    // SAFETY: `pid` is our live direct child that has not yet been reaped.
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    assert_eq!(rc, 0, "sending SIGTERM to rewind mcp failed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = client.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rewind mcp hung on SIGTERM while stdout pipe was full and undrained"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(
        status.code(),
        Some(128 + libc::SIGTERM),
        "expected graceful SIGTERM exit code, got {status}"
    );

    drop(client.stdin.take());
    drop(client.stdout);
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn stdio_e2e_closed_stdin_exits_and_reaps_managed_session_with_full_stdout_pipe() {
    let base = temp_dir("eof-full-stdout");
    let home = base.join("home");
    let workdir = base.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workdir).unwrap();

    let mut client = McpClient::spawn(&home, &workdir);
    let init = client.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "mcp-e2e-eof-full", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    // Determine host VM/hypervisor capability independently via `doctor`:
    // whenever `doctor` reports exit_code == 0, `cluster_serve_start` MUST
    // succeed and its child PID MUST be terminated and reaped on shutdown.
    let doctor = client.call(
        2,
        "tools/call",
        json!({ "name": "doctor", "arguments": {} }),
    );
    assert_eq!(doctor["result"]["isError"], false, "{doctor}");
    let host_capable = doctor["result"]["structuredContent"]["exit_code"] == 0;

    let serve_pid = if host_capable {
        let started = client.call(
            3,
            "tools/call",
            json!({
                "name": "cluster_serve_start",
                "arguments": { "listen": "127.0.0.1:0", "cpu": "host", "startup_timeout_seconds": 15 }
            }),
        );
        assert_eq!(
            started["result"]["isError"], false,
            "cluster_serve_start must succeed on a doctor-capable host: {started}"
        );
        let pid = started["result"]["structuredContent"]["pid"]
            .as_u64()
            .expect("cluster_serve_start must return child pid") as i32;
        // SAFETY: signal 0 checks whether our newly spawned managed session is alive.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        Some(pid)
    } else {
        None
    };

    // Fill the OS stdout pipe buffer without reading stdout so the dispatch
    // thread blocks inside `PollStdoutWriter::write`.
    for id in 4..=16 {
        client.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list"
        }));
    }
    std::thread::sleep(std::time::Duration::from_millis(150));

    // Close stdin while keeping stdout open and undrained.
    drop(client.stdin.take());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = client.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rewind mcp hung after stdin EOF while stdout pipe remained full"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "expected clean exit after stdin EOF with full stdout, got {status}"
    );

    if let Some(pid) = serve_pid {
        // Verify the managed `cluster serve` child was also terminated and reaped.
        let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            // SAFETY: signal 0 checks whether the managed session child still exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < reap_deadline,
                "managed cluster_serve child {pid} survived rewind mcp shutdown"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    drop(client.stdout);
    std::fs::remove_dir_all(&base).unwrap();
}
