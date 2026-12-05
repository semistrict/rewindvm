//! MCP tool catalog, JSON Schema definitions, argument validation, CLI argv
//! builders, and result formatting covering all non-hidden `rewind` CLI
//! commands.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use super::exec::{
    DEFAULT_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES, OutputTarget, RunOutput, RunSpec,
    StagedPathArg, encode_base64,
};
use super::sessions::{DEFAULT_STARTUP_TIMEOUT, SessionKind};

/// Default timeout for non-interactive `shell` and `gdb` tool calls.
const DEFAULT_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum allowed caller-supplied timeout in seconds (24 hours), preventing
/// `Instant` overflow panics.
pub(crate) const MAX_TIMEOUT_SECONDS: u64 = 86_400;

/// How a tool's exit code maps to MCP `isError`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitPolicy {
    /// Only exit 0 is non-error.
    ZeroOnly,
    /// Exit 0 or 1 (`exit::DIFFERS`) is a valid answer when no structured
    /// `rewind` failure was reported on stderr.
    ZeroOrDiffers,
    /// Any guest exit code is a valid recorded outcome unless a structured
    /// `rewind` failure was reported (or clap rejected the command with empty
    /// stdout).
    JobStatus,
    /// `cat`, `cat_export`, and `files`: exit 0 succeeds; exit 3 (not found),
    /// 4 (wrong kind), and 2 (error) are returned as `isError: true`.
    InspectPath,
}

/// How stdout of the CLI child should be interpreted into MCP content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Single JSON document on stdout.
    Json,
    /// Newline-delimited JSON objects on stdout (may be empty).
    JsonLines,
    /// Plain UTF-8 text on stdout (falling back to stderr when stdout is empty
    /// on commands like `export`, `cluster video`, `time_perfetto`).
    Text,
    /// Raw file bytes from read-only `cat` (UTF-8 text or base64 for binary).
    CatBytes,
    /// Staged file export (`cat_export`, `cluster_pcap`, `cluster_video`,
    /// `time_perfetto`, `export`).
    WrittenFile,
}

/// Action produced by validating and translating a tool call's arguments.
#[derive(Debug)]
pub(crate) enum ToolAction {
    /// Run a one-shot CLI child process.
    RunCli {
        spec: RunSpec,
        output_mode: OutputMode,
        exit_policy: ExitPolicy,
    },
    /// Start a managed background session (`cluster inspect`, `cluster serve`,
    /// or `gdb --listen`).
    StartSession {
        kind: SessionKind,
        cli_args: Vec<String>,
        startup_timeout: Duration,
    },
    /// List active managed sessions of `kind`.
    ListSessions { kind: SessionKind },
    /// Stop an active managed session by id.
    StopSession {
        kind: SessionKind,
        session_id: String,
    },
}

/// Metadata for one MCP tool exposed in `tools/list`.
#[derive(Clone, Debug)]
pub(crate) struct ToolDef {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) input_schema: Value,
    pub(crate) read_only: bool,
    pub(crate) destructive: bool,
    pub(crate) idempotent: bool,
    pub(crate) open_world: bool,
}

impl ToolDef {
    pub(crate) fn to_mcp_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": {
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.idempotent,
                "openWorldHint": self.open_world,
            }
        })
    }
}

/// Returns the complete MCP tool catalog.
pub(crate) fn catalog() -> Vec<ToolDef> {
    vec![
        // Single-VM recording and execution.
        ToolDef {
            name: "run",
            description: "Run a command inside a deterministic Linux VM with a root filesystem (directory, erofs image, or tarball) and record a replayable run.",
            input_schema: schema_run(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "nix",
            description: "Build a Nix derivation (.drv path or installable such as nixpkgs#hello) inside the deterministic VM and compare its outputs with the Nix store and binary caches.",
            input_schema: schema_nix(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "build",
            description: "Run a Nix external-builder JSON build description inside the deterministic VM and copy its outputs into the Nix store.",
            input_schema: schema_build(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "check",
            description: "Search schedules, RNG seeds, and directory orders to find flakiness or property violations in a Nix derivation, rootfs command, or existing run, narrowing to the deciding step.",
            input_schema: schema_check(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "fork",
            description: "Branch a recorded run at a step under a different thread schedule or RNG seed.",
            input_schema: schema_fork(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        // Run management and transfer.
        ToolDef {
            name: "ls",
            description: "List recorded runs (newest first) with optional filtering by limit, name, status, parent family, or creation time.",
            input_schema: schema_ls(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "show",
            description: "Show a run's details and the reproducible command chain for it and its parent forks.",
            input_schema: schema_show(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "summary",
            description: "Plain-text summary of whether a run passed, how it ended, its last output lines, and an optional comparison with another run.",
            input_schema: schema_summary(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "prune",
            description: "Remove forks of a run whose trace is identical to an older run in the family.",
            input_schema: schema_prune(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: false,
        },
        ToolDef {
            name: "remove",
            description: "Remove one or more recorded runs along with every run forked from them.",
            input_schema: schema_remove(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: false,
        },
        ToolDef {
            name: "gc",
            description: "Garbage-collect cached images, page-store pages, source caches, and debuginfod caches no run references.",
            input_schema: schema_gc(),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "export",
            description: "Export a recorded run to a .rwd archive file on disk (optionally replayable or with precomputed answers).",
            input_schema: schema_export(),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "import",
            description: "Import a .rwd archive from a local path or HTTP(S) URL into the local rewind home.",
            input_schema: schema_import(),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: true,
        },
        // Single-VM and cluster-node inspection, debugging, and analysis.
        ToolDef {
            name: "log",
            description: "Print console output of a run (or a node inside a cluster run) up to an optional step.",
            input_schema: schema_log(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "ps",
            description: "List processes and threads alive at a step (or end) of a run or cluster node.",
            input_schema: schema_ps(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "events",
            description: "Read trace events of a run or cluster node within an optional step range.",
            input_schema: schema_events(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "replay",
            description: "Replay a recorded run to verify determinism, or bisect the exact instruction where replay diverged.",
            input_schema: schema_replay(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "diff",
            description: "Compare two runs' trace events, a specific file (--file), or all output files (--outputs).",
            input_schema: schema_diff(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "blame_file",
            description: "Explain why a file differs between two runs: which program wrote the first differing byte, at which step, what it read, and the likely cause.",
            input_schema: schema_blame_file(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "blame_memory",
            description: "Explain who last wrote (or read/wrote) memory values or addresses in a process at a step via host GDB expression evaluation, with source lines, threads, and sibling thread positions.",
            input_schema: schema_blame_memory(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "cat",
            description: "Read a guest file as it existed inside the VM at a step of a run or cluster node (read-only; returns UTF-8 text or base64).",
            input_schema: schema_cat(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cat_export",
            description: "Export a guest file or directory tree (with archive='tar') at a step of a run or cluster node directly to a host file path using atomic staged publication.",
            input_schema: schema_cat_export(),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "files",
            description: "List files, directories, and symlinks under a guest directory at a step of a run or cluster node.",
            input_schema: schema_files(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "where",
            description: "Show where in the program's own code a thread was at a step (frames, source, arguments, locals, or right after a memory write/access).",
            input_schema: schema_where(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "threads",
            description: "Show which thread held the CPU across a step window of a run.",
            input_schema: schema_threads(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "time",
            description: "Analyze a run's critical-path execution time, inspect a single process, or emit folded flamegraph stacks (read-only).",
            input_schema: schema_time(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "time_perfetto",
            description: "Write a run's scheduling and critical-path trace as a Perfetto file to a host path using atomic staged publication.",
            input_schema: schema_time_perfetto(),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "shell",
            description: "Run shell commands inside a throwaway fork of the VM at a step of a run or cluster node (optional --with packages may build or fetch Nix closures on the host).",
            input_schema: schema_shell(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "gdb",
            description: "Run host GDB commands in non-interactive batch mode against a throwaway fork of a run at a step.",
            input_schema: schema_gdb(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "gdb_listen_start",
            description: "Start a managed GDB remote-protocol listener (`rewind gdb --listen`) on a throwaway fork of a run at a step. Returns a session_id, bound address, and gdb connect arguments.",
            input_schema: schema_gdb_listen_start(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "gdb_listen_list",
            description: "List active managed gdb_listen sessions.",
            input_schema: empty_schema(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "gdb_listen_stop",
            description: "Stop a managed gdb_listen session by session_id.",
            input_schema: schema_stop_session("gdb_listen"),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        // Host diagnostics, bugreport, desktop app.
        ToolDef {
            name: "doctor",
            description: "Check whether this host can record and inspect Rewind VM runs (KVM/HVF, guest kernel/initrd, PMU clock, gdb, debuginfod, nix, disk usage).",
            input_schema: empty_schema(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "pmu_status",
            description: "Check host CPU vendor, AMD Zen branch-counter workaround state, perf_event_paranoid, and run the PMU counter self-test.",
            input_schema: empty_schema(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "pmu_enable",
            description: "Apply the AMD Zen branch-counter workaround on every host CPU until reboot (requires root privileges on Linux).",
            input_schema: empty_schema(),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "bugreport",
            description: "Gather a bug report directory (report.md, doctor/replay diagnostics, trace .rwd, optional bisect or replayable export).",
            input_schema: schema_bugreport(),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "open",
            description: "Start the Rewind desktop application launcher (`rewind open`) for a run or cluster node at an optional step and comparison run.",
            input_schema: schema_open(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        // Multi-node cluster commands.
        ToolDef {
            name: "cluster_run",
            description: "Boot and run a deterministic multi-node networked cluster from a JSON spec file.",
            input_schema: schema_cluster_run(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "cluster_check",
            description: "Explore cluster schedules, seeds, and nemesis faults by running a host test script in parallel and bisecting the deciding fault window.",
            input_schema: schema_cluster_check(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "cluster_explore",
            description: "Explore a cluster spec from a warm root over parallel workers (coverage-guided or flat seed sweep) with optional failure recording and delta-debugging minimization.",
            input_schema: schema_cluster_explore(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        ToolDef {
            name: "cluster_replay",
            description: "Replay a recorded multi-node cluster run and verify every node and network event matches deterministically.",
            input_schema: schema_cluster_replay(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_fork",
            description: "Fork a recorded cluster run at a virtual timestamp (at_ms) under a different schedule or seed.",
            input_schema: schema_cluster_fork(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        ToolDef {
            name: "cluster_ls",
            description: "List recorded multi-node cluster runs.",
            input_schema: schema_cluster_ls(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_show",
            description: "Show details, node outcomes, and network summary of a recorded cluster run.",
            input_schema: schema_cluster_show(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_net",
            description: "Inspect the deterministic network packet and fault timeline of a recorded cluster run.",
            input_schema: schema_cluster_net(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_pcap",
            description: "Reconstruct a full Ethernet .pcap capture file by replaying a recorded cluster run, published atomically via a staged temporary file.",
            input_schema: schema_cluster_pcap(),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_video",
            description: "Render a deterministic desktop screencast or frame (.mp4, .webm, .gif, .png, .bmp, or .raw) from a cluster node's framebuffer.",
            input_schema: schema_cluster_video(),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_frames",
            description: "Build a low-res deduplicated WebP scrub frame strip for a cluster node.",
            input_schema: schema_cluster_frames(),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_remove",
            description: "Remove one or more recorded multi-node cluster runs.",
            input_schema: schema_cluster_remove(),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: false,
        },
        // Managed background cluster sessions.
        ToolDef {
            name: "cluster_inspect_start",
            description: "Start a managed read-only in-memory fork of a recorded cluster at a virtual timestamp with host TCP port forwards to guest services. Returns a session_id and bound host endpoints.",
            input_schema: schema_cluster_inspect_start(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        ToolDef {
            name: "cluster_inspect_list",
            description: "List active managed cluster_inspect port-forwarding sessions.",
            input_schema: empty_schema(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_inspect_stop",
            description: "Stop a managed cluster_inspect session by session_id.",
            input_schema: schema_stop_session("cluster_inspect"),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_serve_start",
            description: "Start a managed local gRPC cluster control server (`rewind cluster serve`) on a Unix socket or TCP address. Returns a session_id and connection endpoint.",
            input_schema: schema_cluster_serve_start(),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        ToolDef {
            name: "cluster_serve_list",
            description: "List active managed cluster_serve gRPC controller sessions.",
            input_schema: empty_schema(),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "cluster_serve_stop",
            description: "Stop a managed cluster_serve gRPC controller session by session_id.",
            input_schema: schema_stop_session("cluster_serve"),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
    ]
}

/// Validates tool arguments and translates them into a [`ToolAction`].
/// Any returned `Err` is a parameter validation error (`-32602 Invalid params`).
pub(crate) fn build_action(
    tool_name: &str,
    raw_args: &Map<String, Value>,
    workdir: &Path,
) -> Result<ToolAction> {
    let mut r = ArgReader::new(tool_name, raw_args);
    let action = match tool_name {
        "run" => build_run(&mut r, workdir)?,
        "nix" => build_nix(&mut r)?,
        "build" => build_nix_external(&mut r, workdir)?,
        "check" => build_check(&mut r, workdir)?,
        "fork" => build_fork(&mut r)?,
        "prune" => build_prune(&mut r)?,
        "remove" => build_remove(&mut r)?,
        "gc" => build_gc(&mut r)?,
        "cat" => build_cat(&mut r)?,
        "cat_export" => build_cat_export(&mut r, workdir)?,
        "files" => build_files(&mut r)?,
        "shell" => build_shell(&mut r)?,
        "gdb" => build_gdb(&mut r)?,
        "gdb_listen_start" => build_gdb_listen_start(&mut r)?,
        "gdb_listen_list" => ToolAction::ListSessions {
            kind: SessionKind::GdbListen,
        },
        "gdb_listen_stop" => {
            let session_id = r.req_string("session_id")?;
            ToolAction::StopSession {
                kind: SessionKind::GdbListen,
                session_id,
            }
        }
        "where" => build_where(&mut r)?,
        "threads" => build_threads(&mut r)?,
        "time" => build_time(&mut r)?,
        "time_perfetto" => build_time_perfetto(&mut r, workdir)?,
        "open" => build_open(&mut r)?,
        "doctor" => ToolAction::RunCli {
            spec: simple_spec(vec!["doctor".into()], false, DEFAULT_MAX_OUTPUT_BYTES),
            output_mode: OutputMode::Text,
            exit_policy: ExitPolicy::ZeroOrDiffers,
        },
        "pmu_status" => ToolAction::RunCli {
            spec: simple_spec(
                vec!["pmu".into(), "status".into()],
                false,
                DEFAULT_MAX_OUTPUT_BYTES,
            ),
            output_mode: OutputMode::Text,
            exit_policy: ExitPolicy::ZeroOrDiffers,
        },
        "pmu_enable" => ToolAction::RunCli {
            spec: simple_spec(
                vec!["pmu".into(), "enable".into()],
                false,
                DEFAULT_MAX_OUTPUT_BYTES,
            ),
            output_mode: OutputMode::Text,
            exit_policy: ExitPolicy::ZeroOnly,
        },
        "export" => build_export(&mut r, workdir)?,
        "import" => build_import(&mut r, workdir)?,
        "ls" => build_ls(&mut r)?,
        "show" => build_show(&mut r)?,
        "summary" => build_summary(&mut r)?,
        "log" => build_log(&mut r)?,
        "ps" => build_ps(&mut r)?,
        "events" => build_events(&mut r)?,
        "replay" => build_replay(&mut r)?,
        "bugreport" => build_bugreport(&mut r, workdir)?,
        "diff" => build_diff(&mut r)?,
        "blame_file" => build_blame_file(&mut r)?,
        "blame_memory" => build_blame_memory(&mut r)?,
        "cluster_run" => build_cluster_run(&mut r, workdir)?,
        "cluster_check" => build_cluster_check(&mut r)?,
        "cluster_explore" => build_cluster_explore(&mut r, workdir)?,
        "cluster_replay" => build_cluster_replay(&mut r)?,
        "cluster_fork" => build_cluster_fork(&mut r)?,
        "cluster_ls" => build_cluster_ls(&mut r)?,
        "cluster_show" => build_cluster_show(&mut r)?,
        "cluster_net" => build_cluster_net(&mut r)?,
        "cluster_pcap" => build_cluster_pcap(&mut r, workdir)?,
        "cluster_video" => build_cluster_video(&mut r, workdir)?,
        "cluster_frames" => build_cluster_frames(&mut r)?,
        "cluster_remove" => build_cluster_remove(&mut r)?,
        "cluster_inspect_start" => build_cluster_inspect_start(&mut r)?,
        "cluster_inspect_list" => ToolAction::ListSessions {
            kind: SessionKind::ClusterInspect,
        },
        "cluster_inspect_stop" => {
            let session_id = r.req_string("session_id")?;
            ToolAction::StopSession {
                kind: SessionKind::ClusterInspect,
                session_id,
            }
        }
        "cluster_serve_start" => build_cluster_serve_start(&mut r, workdir)?,
        "cluster_serve_list" => ToolAction::ListSessions {
            kind: SessionKind::ClusterServe,
        },
        "cluster_serve_stop" => {
            let session_id = r.req_string("session_id")?;
            ToolAction::StopSession {
                kind: SessionKind::ClusterServe,
                session_id,
            }
        }
        _ => bail!("unknown tool: {tool_name}"),
    };
    r.finish()?;
    Ok(action)
}

/// Formats a [`RunOutput`] into an MCP `CallToolResult` JSON object.
pub(crate) fn format_cli_result(
    output: &RunOutput,
    output_mode: OutputMode,
    exit_policy: ExitPolicy,
) -> Value {
    if output.cancelled {
        return error_result(
            "tool call cancelled by client",
            json!({ "cancelled": true, "exit_code": output.exit_code }),
        );
    }
    if output.timed_out {
        return error_result(
            "tool call timed out",
            json!({
                "timed_out": true,
                "exit_code": output.exit_code,
                "stderr": output.stderr,
            }),
        );
    }

    let is_error = classify_error(output, output_mode, exit_policy);
    if is_error {
        let message = if let Some(failure) = &output.failure {
            failure.message.clone()
        } else if !output.stderr.trim().is_empty() {
            output.stderr.trim().to_string()
        } else if !output.stdout.is_empty() {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        } else if let Some(sig) = output.signal {
            format!("command terminated by signal {sig}")
        } else {
            format!(
                "command exited with status {}",
                output.exit_code.unwrap_or(-1)
            )
        };
        let mut details = Map::new();
        details.insert("error".into(), json!(message));
        if let Some(code) = output.exit_code {
            details.insert("exit_code".into(), json!(code));
        }
        if let Some(sig) = output.signal {
            details.insert("signal".into(), json!(sig));
        }
        if let Some(failure) = &output.failure {
            details.insert(
                "failure".into(),
                serde_json::to_value(failure).unwrap_or(Value::Null),
            );
        }
        if !output.stderr.trim().is_empty() {
            details.insert("stderr".into(), json!(output.stderr.trim()));
        }
        return error_result(&message, Value::Object(details));
    }

    match output_mode {
        OutputMode::WrittenFile => {
            if let Some((path, bytes)) = &output.written_file {
                let mut structured = Map::new();
                structured.insert("written_path".into(), json!(path));
                structured.insert("bytes".into(), json!(bytes));
                structured.insert("exit_code".into(), json!(output.exit_code.unwrap_or(0)));
                if !output.stderr.trim().is_empty() {
                    structured.insert("stderr".into(), json!(output.stderr.trim()));
                }
                let text = format!("wrote {} ({bytes} bytes)", path.display());
                return ok_result(text, Value::Object(structured));
            }
            error_result(
                "export completed without writing output file",
                json!({ "exit_code": output.exit_code }),
            )
        }
        OutputMode::CatBytes => {
            let mut structured = Map::new();
            structured.insert("exit_code".into(), json!(output.exit_code.unwrap_or(0)));
            structured.insert("total_bytes".into(), json!(output.stdout_total_bytes));
            structured.insert("truncated".into(), json!(output.stdout_truncated));
            if !output.stderr.trim().is_empty() {
                structured.insert("stderr".into(), json!(output.stderr.trim()));
            }
            match utf8_or_truncated(&output.stdout, output.stdout_truncated) {
                Some(text) => {
                    structured.insert("encoding".into(), json!("utf-8"));
                    structured.insert("content".into(), json!(text));
                    let display = if output.stdout_truncated {
                        format!(
                            "{text}\n\n[output truncated: showing {} of {} bytes; use cat_export or increase max_output_bytes]",
                            text.len(),
                            output.stdout_total_bytes
                        )
                    } else {
                        text.to_string()
                    };
                    ok_result(display, Value::Object(structured))
                }
                None => {
                    let b64 = encode_base64(&output.stdout);
                    structured.insert("encoding".into(), json!("base64"));
                    structured.insert("content_base64".into(), json!(b64));
                    let summary = format!(
                        "binary file ({} of {} bytes, base64 encoded; use cat_export to write directly to disk):\n{b64}",
                        output.stdout.len(),
                        output.stdout_total_bytes
                    );
                    ok_result(summary, Value::Object(structured))
                }
            }
        }
        OutputMode::Json => {
            let raw = String::from_utf8_lossy(&output.stdout);
            let trimmed = raw.trim();
            let parsed = serde_json::from_str::<Value>(trimmed).ok();
            let mut structured = Map::new();
            structured.insert("exit_code".into(), json!(output.exit_code.unwrap_or(0)));
            if output.stdout_truncated {
                structured.insert("truncated".into(), json!(true));
                structured.insert("total_bytes".into(), json!(output.stdout_total_bytes));
            }
            if !output.stderr.trim().is_empty() {
                structured.insert("stderr".into(), json!(output.stderr.trim()));
            }
            let text = match parsed {
                Some(val) => {
                    structured.insert("data".into(), val.clone());
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| trimmed.to_string())
                }
                None => {
                    structured.insert("output".into(), json!(trimmed));
                    trimmed.to_string()
                }
            };
            ok_result(text, Value::Object(structured))
        }
        OutputMode::JsonLines => {
            let raw = String::from_utf8_lossy(&output.stdout);
            let mut items = Vec::new();
            let mut cut = false;
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    if val.as_object().is_some_and(|m| {
                        m.len() == 1 && m.get("cut").and_then(Value::as_bool) == Some(true)
                    }) {
                        cut = true;
                        continue;
                    }
                    items.push(val);
                }
            }
            let count = items.len();
            let mut structured = Map::new();
            structured.insert("exit_code".into(), json!(output.exit_code.unwrap_or(0)));
            structured.insert("count".into(), json!(count));
            structured.insert("items".into(), Value::Array(items));
            if cut {
                structured.insert("cut".into(), json!(true));
            }
            if output.stdout_truncated {
                structured.insert("truncated".into(), json!(true));
                structured.insert("total_bytes".into(), json!(output.stdout_total_bytes));
            }
            if !output.stderr.trim().is_empty() {
                structured.insert("stderr".into(), json!(output.stderr.trim()));
            }
            let structured_val = Value::Object(structured);
            let text = serde_json::to_string_pretty(&structured_val)
                .unwrap_or_else(|_| raw.trim().to_string());
            ok_result(text, structured_val)
        }
        OutputMode::Text => {
            let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
            let primary = if !stdout_text.is_empty() {
                stdout_text.clone()
            } else {
                output.stderr.trim().to_string()
            };
            let mut structured = Map::new();
            structured.insert("exit_code".into(), json!(output.exit_code.unwrap_or(0)));
            structured.insert("output".into(), json!(primary));
            if !output.stderr.trim().is_empty() && !stdout_text.is_empty() {
                structured.insert("stderr".into(), json!(output.stderr.trim()));
            }
            if output.stdout_truncated {
                structured.insert("truncated".into(), json!(true));
                structured.insert("total_bytes".into(), json!(output.stdout_total_bytes));
            }
            let display = if output.stdout_truncated {
                format!(
                    "{primary}\n\n[output truncated: showing {} of {} bytes]",
                    output.stdout.len(),
                    output.stdout_total_bytes
                )
            } else {
                primary
            };
            ok_result(display, Value::Object(structured))
        }
    }
}

pub(crate) fn ok_result(text: String, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": false,
    })
}

/// Decodes `bytes` as UTF-8, tolerating an incomplete trailing multi-byte
/// sequence when `truncated` is true so truncated UTF-8 files stay text.
fn utf8_or_truncated(bytes: &[u8], truncated: bool) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

pub(crate) fn error_result(message: &str, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "structuredContent": structured,
        "isError": true,
    })
}

fn classify_error(output: &RunOutput, mode: OutputMode, policy: ExitPolicy) -> bool {
    if output.failure.is_some() {
        return true;
    }
    let Some(code) = output.exit_code else {
        return true;
    };
    match policy {
        ExitPolicy::ZeroOnly | ExitPolicy::InspectPath => code != 0,
        ExitPolicy::ZeroOrDiffers => code != 0 && code != 1,
        ExitPolicy::JobStatus => {
            if code == 0 {
                return false;
            }
            if mode == OutputMode::Json && output.stdout_total_bytes == 0 {
                return true;
            }
            if code == 2 && output.stdout_total_bytes == 0 && !output.stderr.trim().is_empty() {
                return true;
            }
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Argument reader and path helpers
// ---------------------------------------------------------------------------

struct ArgReader<'a> {
    tool: &'a str,
    map: &'a Map<String, Value>,
    seen: BTreeSet<&'static str>,
}

impl<'a> ArgReader<'a> {
    fn new(tool: &'a str, map: &'a Map<String, Value>) -> Self {
        Self {
            tool,
            map,
            seen: BTreeSet::new(),
        }
    }

    fn finish(self) -> Result<()> {
        let unknown: Vec<&str> = self
            .map
            .keys()
            .filter(|k| !self.seen.contains(k.as_str()))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            bail!(
                "unknown argument(s) for tool {}: {}",
                self.tool,
                unknown.join(", ")
            );
        }
        Ok(())
    }

    fn raw(&mut self, key: &'static str) -> Option<&'a Value> {
        self.seen.insert(key);
        self.map.get(key)
    }

    fn req_string(&mut self, key: &'static str) -> Result<String> {
        self.opt_string(key)?
            .ok_or_else(|| anyhow::anyhow!("tool {} requires string argument {key:?}", self.tool))
    }

    fn opt_string(&mut self, key: &'static str) -> Result<Option<String>> {
        match self.raw(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => bail!("argument {key:?} for tool {} must be a string", self.tool),
        }
    }

    fn opt_enum(&mut self, key: &'static str, allowed: &[&str]) -> Result<Option<String>> {
        let Some(val) = self.opt_string(key)? else {
            return Ok(None);
        };
        if !allowed.contains(&val.as_str()) {
            bail!(
                "argument {key:?} for tool {} must be one of [{}], got {val:?}",
                self.tool,
                allowed.join(", ")
            );
        }
        Ok(Some(val))
    }

    fn req_u64(&mut self, key: &'static str) -> Result<u64> {
        self.opt_u64(key)?
            .ok_or_else(|| anyhow::anyhow!("tool {} requires integer argument {key:?}", self.tool))
    }

    fn opt_u64(&mut self, key: &'static str) -> Result<Option<u64>> {
        match self.raw(key) {
            None => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                anyhow::anyhow!(
                    "argument {key:?} for tool {} must be a non-negative integer",
                    self.tool
                )
            }),
        }
    }

    fn opt_u64_max(&mut self, key: &'static str, max: u64) -> Result<Option<u64>> {
        match self.opt_u64(key)? {
            None => Ok(None),
            Some(n) if n > max => bail!(
                "argument {key:?} for tool {} must be at most {max}",
                self.tool
            ),
            Some(n) => Ok(Some(n)),
        }
    }

    fn opt_timeout(&mut self, key: &'static str, default: Duration) -> Result<Duration> {
        match self.opt_u64(key)? {
            None => Ok(default),
            Some(0) => bail!(
                "argument {key:?} for tool {} must be between 1 and {MAX_TIMEOUT_SECONDS}",
                self.tool
            ),
            Some(secs) if secs > MAX_TIMEOUT_SECONDS => bail!(
                "argument {key:?} for tool {} must be at most {MAX_TIMEOUT_SECONDS} seconds",
                self.tool
            ),
            Some(secs) => Ok(Duration::from_secs(secs)),
        }
    }

    fn opt_u32(&mut self, key: &'static str) -> Result<Option<u32>> {
        match self.opt_u64(key)? {
            None => Ok(None),
            Some(n) => u32::try_from(n).map(Some).map_err(|_| {
                anyhow::anyhow!(
                    "argument {key:?} for tool {} is out of u32 range",
                    self.tool
                )
            }),
        }
    }

    fn opt_usize(&mut self, key: &'static str) -> Result<Option<usize>> {
        match self.opt_u64(key)? {
            None => Ok(None),
            Some(n) => usize::try_from(n).map(Some).map_err(|_| {
                anyhow::anyhow!(
                    "argument {key:?} for tool {} is out of usize range",
                    self.tool
                )
            }),
        }
    }

    fn opt_bool(&mut self, key: &'static str) -> Result<Option<bool>> {
        match self.raw(key) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => bail!("argument {key:?} for tool {} must be a boolean", self.tool),
        }
    }

    fn bool_or(&mut self, key: &'static str, default: bool) -> Result<bool> {
        Ok(self.opt_bool(key)?.unwrap_or(default))
    }

    fn opt_string_vec(&mut self, key: &'static str) -> Result<Vec<String>> {
        match self.raw(key) {
            None => Ok(Vec::new()),
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        bail!(
                            "every element of {key:?} for tool {} must be a string",
                            self.tool
                        );
                    };
                    out.push(s.to_string());
                }
                Ok(out)
            }
            Some(_) => bail!(
                "argument {key:?} for tool {} must be an array of strings",
                self.tool
            ),
        }
    }

    fn req_string_vec(&mut self, key: &'static str) -> Result<Vec<String>> {
        let items = self.opt_string_vec(key)?;
        if items.is_empty() {
            bail!(
                "tool {} requires a non-empty string array for {key:?}",
                self.tool
            );
        }
        Ok(items)
    }

    fn max_output_bytes(&mut self) -> Result<usize> {
        match self.opt_usize("max_output_bytes")? {
            None => Ok(DEFAULT_MAX_OUTPUT_BYTES),
            Some(n) if n > HARD_MAX_OUTPUT_BYTES => bail!(
                "argument \"max_output_bytes\" for tool {} must be at most {HARD_MAX_OUTPUT_BYTES}",
                self.tool
            ),
            Some(n) => Ok(n),
        }
    }
}

/// Resolves a host path argument against the MCP server's working directory.
pub(crate) fn resolve_host_path(workdir: &Path, raw: &str) -> Result<PathBuf> {
    if raw.is_empty() {
        bail!("host path must not be empty");
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(workdir.join(path))
    }
}

/// Rejects a positional string starting with `-` in commands whose trailing
/// `#[arg(last = true)]` prevents placing `--` before earlier positionals.
fn reject_leading_hyphen(tool: &str, field: &str, value: &str) -> Result<()> {
    if value.starts_with('-') {
        bail!(
            "argument {field:?} for tool {tool} cannot start with '-' (use an explicit path such as './{value}' if naming a directory)"
        );
    }
    Ok(())
}

fn simple_spec(args: Vec<String>, replays_progress: bool, max_output_bytes: usize) -> RunSpec {
    RunSpec {
        args,
        stdin_data: None,
        output_file: None,
        staged_path_arg: None,
        replays_progress,
        timeout: None,
        max_output_bytes,
    }
}

/// Pushes `--flag=value` so clap never misinterprets a hyphen-leading value as
/// another CLI flag.
fn push_opt<T: ToString>(args: &mut Vec<String>, flag: &str, value: Option<T>) {
    if let Some(v) = value {
        args.push(format!("{flag}={}", v.to_string()));
    }
}

fn push_kv(args: &mut Vec<String>, flag: &str, value: &str) {
    args.push(format!("{flag}={value}"));
}

fn push_flag(args: &mut Vec<String>, flag: &str, enabled: bool) {
    if enabled {
        args.push(flag.to_string());
    }
}

// ---------------------------------------------------------------------------
// Shared CLI argument translators
// ---------------------------------------------------------------------------

fn push_machine_args(r: &mut ArgReader<'_>, args: &mut Vec<String>) -> Result<()> {
    push_opt(args, "--seed", r.opt_u64("seed")?);
    push_opt(args, "--schedule", r.opt_u64("schedule")?);
    push_opt(args, "--schedule-from", r.opt_u64("schedule_from")?);
    push_opt(args, "--schedule-until", r.opt_u64("schedule_until")?);
    push_opt(args, "--stall-max", r.opt_string("stall_max")?);
    push_opt(
        args,
        "--cpu",
        r.opt_enum("cpu", &["v3", "v3-compat", "host"])?,
    );
    push_opt(
        args,
        "--clock",
        r.opt_enum("clock", &["auto", "exits", "branches"])?,
    );
    push_opt(args, "--mem", r.opt_u64("mem")?);
    push_opt(args, "--cores", r.opt_u32("cores")?);
    push_opt(args, "--epoch", r.opt_u64("epoch")?);
    push_opt(args, "--name", r.opt_string("name")?);
    push_flag(args, "--quiet", r.bool_or("quiet", false)?);
    push_flag(args, "--no-keyframes", r.bool_or("no_keyframes", false)?);
    push_opt(
        args,
        "--timeout",
        r.opt_u64_max("timeout", MAX_TIMEOUT_SECONDS)?,
    );
    push_opt(args, "--kernel-args", r.opt_string("kernel_args")?);
    Ok(())
}

fn push_image_args(
    r: &mut ArgReader<'_>,
    args: &mut Vec<String>,
    workdir: &Path,
    require_root_and_argv: bool,
) -> Result<Vec<String>> {
    let root = if require_root_and_argv {
        Some(r.req_string("root")?)
    } else {
        r.opt_string("root")?
    };
    if let Some(root) = root {
        let resolved = resolve_host_path(workdir, &root)?;
        push_kv(args, "--root", &resolved.to_string_lossy());
    }
    for kv in r.opt_string_vec("env")? {
        push_kv(args, "--env", &kv);
    }
    push_opt(args, "--cwd", r.opt_string("cwd")?);
    push_flag(args, "--tty", r.bool_or("tty", false)?);
    let argv = if require_root_and_argv {
        r.req_string_vec("argv")?
    } else {
        r.opt_string_vec("argv")?
    };
    Ok(argv)
}

fn push_cluster_common_args(r: &mut ArgReader<'_>, args: &mut Vec<String>) -> Result<()> {
    push_opt(args, "--seed", r.opt_u64("seed")?);
    push_opt(args, "--schedule", r.opt_u64("schedule")?);
    push_opt(args, "--epoch", r.opt_u64("epoch")?);
    push_opt(
        args,
        "--cpu",
        r.opt_enum("cpu", &["v3", "v3-compat", "host"])?,
    );
    push_opt(
        args,
        "--clock",
        r.opt_enum("clock", &["exits", "branches"])?,
    );
    push_opt(args, "--mem", r.opt_u64("mem")?);
    push_opt(args, "--cores", r.opt_u32("cores")?);
    push_opt(args, "--max-virtual-ms", r.opt_u64("max_virtual_ms")?);
    push_flag(args, "--nemesis", r.bool_or("nemesis", false)?);
    push_flag(args, "--buggify", r.bool_or("buggify", false)?);
    push_opt(
        args,
        "--timeout",
        r.opt_u64_max("timeout", MAX_TIMEOUT_SECONDS)?,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-tool builders
// ---------------------------------------------------------------------------

fn build_run(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["run".into()];
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--json", want_json);
    let argv = push_image_args(r, &mut args, workdir, true)?;
    push_machine_args(r, &mut args)?;
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.extend(argv);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::JobStatus,
    })
}

fn build_nix(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["nix".into()];
    let installable = r.req_string("installable")?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--json", want_json);
    for url in r.opt_string_vec("compare_with")? {
        push_kv(&mut args, "--compare-with", &url);
    }
    push_flag(&mut args, "--no-compare", r.bool_or("no_compare", false)?);
    push_machine_args(r, &mut args)?;
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(installable);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::JobStatus,
    })
}

fn build_nix_external(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["build".into()];
    let description = resolve_host_path(workdir, &r.req_string("description")?)?;
    push_flag(
        &mut args,
        "--external-builder",
        r.bool_or("external_builder", false)?,
    );
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(description.to_string_lossy().into_owned());
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::JobStatus,
    })
}

fn build_check(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["check".into()];
    let installable = r.opt_string("installable")?;
    if let Some(inst) = &installable {
        reject_leading_hyphen("check", "installable", inst)?;
    }
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--json", want_json);
    push_opt(&mut args, "--run", r.opt_string("run")?);
    push_opt(&mut args, "--schedules", r.opt_u64("schedules")?);
    push_opt(&mut args, "--seeds", r.opt_u64("seeds")?);
    push_opt(&mut args, "--dirents", r.opt_u64("dirents")?);
    for prop in r.opt_string_vec("properties")? {
        push_kv(&mut args, "--property", &prop);
    }
    if let Some(pfile) = r.opt_string("properties_file")? {
        let resolved = resolve_host_path(workdir, &pfile)?;
        push_kv(&mut args, "--properties", &resolved.to_string_lossy());
    }
    push_flag(&mut args, "--all", r.bool_or("all", false)?);
    push_flag(&mut args, "--no-narrow", r.bool_or("no_narrow", false)?);
    push_opt(&mut args, "--jobs", r.opt_usize("jobs")?);
    push_flag(&mut args, "--where", r.bool_or("where", false)?);
    let argv = push_image_args(r, &mut args, workdir, false)?;
    push_machine_args(r, &mut args)?;
    let max_bytes = r.max_output_bytes()?;
    if let Some(inst) = installable {
        args.push(inst);
    }
    if !argv.is_empty() {
        args.push("--".into());
        args.extend(argv);
    }
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_fork(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["fork".into()];
    let run = r.req_string("run")?;
    let step = r.req_u64("step")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--schedule", r.opt_u64("schedule")?);
    push_opt(&mut args, "--seed", r.opt_u64("seed")?);
    push_opt(&mut args, "--stall-max", r.opt_string("stall_max")?);
    push_flag(&mut args, "--quiet", r.bool_or("quiet", want_json)?);
    push_flag(&mut args, "--json", want_json);
    push_opt(
        &mut args,
        "--timeout",
        r.opt_u64_max("timeout", MAX_TIMEOUT_SECONDS)?,
    );
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    args.push(step.to_string());
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::JobStatus,
    })
}

fn build_prune(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["prune".into()];
    let run = r.req_string("run")?;
    let identical = r.bool_or("identical", true)?;
    let dry_run = r.bool_or("dry_run", false)?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--identical", identical);
    push_flag(&mut args, "--dry-run", dry_run);
    push_flag(&mut args, "--json", want_json);
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_remove(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["remove".into()];
    let runs = r.req_string_vec("runs")?;
    let dry_run = r.bool_or("dry_run", false)?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--dry-run", dry_run);
    push_flag(&mut args, "--json", want_json);
    args.push("--".into());
    args.extend(runs);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_gc(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["gc".into()];
    let dry_run = r.bool_or("dry_run", false)?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--dry-run", dry_run);
    push_flag(&mut args, "--json", want_json);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cat(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cat".into()];
    let run = r.req_string("run")?;
    let step = r.req_u64("step")?;
    let path = r.req_string("path")?;
    let pid = r.opt_u32("pid")?;
    let node = r.opt_string("node")?;
    let max_bytes = r.max_output_bytes()?;

    push_opt(&mut args, "--pid", pid);
    push_opt(&mut args, "--node", node);
    args.push("--".into());
    args.push(run);
    args.push(step.to_string());
    args.push(path);

    Ok(ToolAction::RunCli {
        spec: simple_spec(args, true, max_bytes),
        output_mode: OutputMode::CatBytes,
        exit_policy: ExitPolicy::InspectPath,
    })
}

fn build_cat_export(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["cat".into()];
    let run = r.req_string("run")?;
    let step = r.req_u64("step")?;
    let path = r.req_string("path")?;
    let output_path = resolve_host_path(workdir, &r.req_string("output_path")?)?;
    let pid = r.opt_u32("pid")?;
    let archive = r.opt_enum("archive", &["tar"])?;
    let node = r.opt_string("node")?;

    push_opt(&mut args, "--pid", pid);
    push_opt(&mut args, "--archive", archive);
    push_opt(&mut args, "--node", node);
    args.push("--".into());
    args.push(run);
    args.push(step.to_string());
    args.push(path);

    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: None,
            output_file: Some(OutputTarget::Path(output_path)),
            staged_path_arg: None,
            replays_progress: true,
            timeout: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
        output_mode: OutputMode::WrittenFile,
        exit_policy: ExitPolicy::InspectPath,
    })
}

fn build_files(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["files".into()];
    let run = r.req_string("run")?;
    let step = r.req_u64("step")?;
    let path = r.req_string("path")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--pid", r.opt_u32("pid")?);
    push_opt(&mut args, "--node", r.opt_string("node")?);
    push_flag(&mut args, "--json", want_json);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    args.push(step.to_string());
    args.push(path);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, true, max_bytes),
        output_mode: if want_json {
            OutputMode::JsonLines
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::InspectPath,
    })
}

fn build_shell(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["shell".into()];
    let run = r.req_string("run")?;
    let step = r.req_u64("step")?;
    let mut command = r.req_string("command")?;
    if !command.ends_with('\n') {
        command.push('\n');
    }
    push_opt(&mut args, "--pid", r.opt_u32("pid")?);
    for pkg in r.opt_string_vec("with")? {
        push_kv(&mut args, "--with", &pkg);
    }
    push_opt(&mut args, "--node", r.opt_string("node")?);
    let timeout = r.opt_timeout("timeout_seconds", DEFAULT_INTERACTIVE_TIMEOUT)?;
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    args.push(step.to_string());
    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: Some(command.into_bytes()),
            output_file: None,
            staged_path_arg: None,
            replays_progress: true,
            timeout: Some(timeout),
            max_output_bytes: max_bytes,
        },
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::JobStatus,
    })
}

fn build_gdb(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["gdb".into()];
    let run = r.req_string("run")?;
    reject_leading_hyphen("gdb", "run", &run)?;
    let step = r.req_u64("step")?;
    push_opt(&mut args, "--pid", r.opt_u32("pid")?);
    push_opt(&mut args, "--tid", r.opt_u32("tid")?);
    push_opt(&mut args, "--frame", r.opt_u32("frame")?);
    let commands = r.opt_string_vec("commands")?;
    let extra_gdb_args = r.opt_string_vec("gdb_args")?;
    let timeout = r.opt_timeout("timeout_seconds", DEFAULT_INTERACTIVE_TIMEOUT)?;
    let max_bytes = r.max_output_bytes()?;

    if commands.is_empty() && extra_gdb_args.is_empty() {
        bail!(
            "gdb requires at least one entry in 'commands' or 'gdb_args' so it runs non-interactively"
        );
    }

    args.push(run);
    args.push(step.to_string());
    args.push("--".into());
    if !commands.is_empty() {
        args.push("-batch".into());
        for c in commands {
            args.push("-ex".into());
            args.push(c);
        }
    }
    args.extend(extra_gdb_args);

    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: None,
            output_file: None,
            staged_path_arg: None,
            replays_progress: true,
            timeout: Some(timeout),
            max_output_bytes: max_bytes,
        },
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_gdb_listen_start(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut cli_args = vec!["gdb".into()];
    let run = r.req_string("run")?;
    reject_leading_hyphen("gdb_listen_start", "run", &run)?;
    let step = r.req_u64("step")?;
    let listen = r
        .opt_string("listen")?
        .unwrap_or_else(|| "127.0.0.1:0".to_string());
    push_opt(&mut cli_args, "--pid", r.opt_u32("pid")?);
    push_opt(&mut cli_args, "--tid", r.opt_u32("tid")?);
    push_opt(&mut cli_args, "--frame", r.opt_u32("frame")?);
    push_kv(&mut cli_args, "--listen", &listen);
    cli_args.push("--ready-json".into());
    let extra_gdb_args = r.opt_string_vec("gdb_args")?;
    let startup_timeout = r.opt_timeout("startup_timeout_seconds", DEFAULT_STARTUP_TIMEOUT)?;

    cli_args.push(run);
    cli_args.push(step.to_string());
    if !extra_gdb_args.is_empty() {
        cli_args.push("--".into());
        cli_args.extend(extra_gdb_args);
    }

    Ok(ToolAction::StartSession {
        kind: SessionKind::GdbListen,
        cli_args,
        startup_timeout,
    })
}

fn build_where(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["where".into()];
    let run = r.req_string("run")?;
    let step = r.req_u64("step")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--pid", r.opt_u32("pid")?);
    push_opt(&mut args, "--tid", r.opt_u32("tid")?);
    push_opt(&mut args, "--frames", r.opt_usize("frames")?);
    push_flag(&mut args, "--json", want_json);
    push_opt(&mut args, "--after-write", r.opt_string("after_write")?);
    push_opt(&mut args, "--after-access", r.opt_string("after_access")?);
    push_opt(&mut args, "--size", r.opt_u64("size")?);
    push_opt(&mut args, "--hit", r.opt_u32("hit")?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    args.push(step.to_string());
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, true, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_threads(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["threads".into()];
    let run = r.req_string("run")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--from", r.opt_u64("from")?);
    push_opt(&mut args, "--to", r.opt_u64("to")?);
    push_flag(&mut args, "--json", want_json);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, true, max_bytes),
        output_mode: if want_json {
            OutputMode::JsonLines
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_time(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["time".into()];
    let run = r.req_string("run")?;
    push_opt(&mut args, "--in", r.opt_string("in")?);
    push_flag(&mut args, "--chain", r.bool_or("chain", false)?);
    push_opt(&mut args, "--lines", r.opt_usize("lines")?);
    push_flag(&mut args, "--folded", r.bool_or("folded", false)?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_time_perfetto(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["time".into()];
    let run = r.req_string("run")?;
    let raw_perfetto = r.req_string("perfetto")?;
    if raw_perfetto == "-" {
        bail!("time_perfetto requires a real host file path for 'perfetto' (not '-')");
    }
    let perfetto = resolve_host_path(workdir, &raw_perfetto)?;
    // Stream raw Perfetto bytes on stdout into the parent's single staged file
    // so the child creates zero extra temporary files.
    push_kv(&mut args, "--perfetto", "-");
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: None,
            output_file: Some(OutputTarget::Path(perfetto)),
            staged_path_arg: None,
            replays_progress: false,
            timeout: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
        output_mode: OutputMode::WrittenFile,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_open(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["open".into(), "--detach".into()];
    let run = r.req_string("run")?;
    let step = r.opt_u64("step")?;
    push_opt(&mut args, "--compare", r.opt_string("compare")?);
    push_opt(&mut args, "--node", r.opt_string("node")?);
    args.push("--".into());
    args.push(run);
    if let Some(step) = step {
        args.push(step.to_string());
    }
    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: None,
            output_file: None,
            staged_path_arg: None,
            replays_progress: false,
            timeout: Some(Duration::from_secs(30)),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
        output_mode: OutputMode::Json,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_export(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["export".into()];
    let run = r.req_string("run")?;
    let target = match r.opt_string("output")? {
        Some(raw) => {
            if raw == "-" {
                bail!("export requires a real host file path for 'output' (not '-')");
            }
            OutputTarget::Path(resolve_host_path(workdir, &raw)?)
        }
        None => OutputTarget::DefaultRwdInDir(workdir.to_path_buf()),
    };
    // Stream raw .rwd bytes on stdout into the parent's single staged file so
    // cancellation never strands a child temporary archive on disk.
    push_kv(&mut args, "--output", "-");
    push_flag(&mut args, "--replayable", r.bool_or("replayable", false)?);
    let with_answers = r.bool_or("with_answers", false)?;
    push_flag(&mut args, "--with-answers", with_answers);
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: None,
            output_file: Some(target),
            staged_path_arg: None,
            replays_progress: with_answers,
            timeout: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
        output_mode: OutputMode::WrittenFile,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_import(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["import".into()];
    let file = r.req_string("file")?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--json", want_json);
    args.push("--".into());
    if file.starts_with("http://") || file.starts_with("https://") {
        args.push(file);
    } else {
        let resolved = resolve_host_path(workdir, &file)?;
        args.push(resolved.to_string_lossy().into_owned());
    }
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_ls(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["ls".into()];
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--limit", r.opt_usize("limit")?);
    push_opt(&mut args, "--name", r.opt_string("name")?);
    push_opt(
        &mut args,
        "--status",
        r.opt_enum(
            "status",
            &[
                "passed",
                "failed",
                "timed-out",
                "running",
                "interrupted",
                "unreadable",
            ],
        )?,
    );
    push_opt(&mut args, "--forks-of", r.opt_string("forks_of")?);
    push_opt(&mut args, "--since", r.opt_string("since")?);
    push_flag(&mut args, "--json", want_json);
    let max_bytes = r.max_output_bytes()?;
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::JsonLines
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_show(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["show".into()];
    let run = r.req_string("run")?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--json", want_json);
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_summary(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["summary".into()];
    let run = r.req_string("run")?;
    push_opt(&mut args, "--compare", r.opt_string("compare")?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_log(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["log".into()];
    let run = r.req_string("run")?;
    let step = r.opt_u64("step")?;
    push_flag(&mut args, "--steps", r.bool_or("steps", false)?);
    push_opt(&mut args, "--node", r.opt_string("node")?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    if let Some(step) = step {
        args.push(step.to_string());
    }
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_ps(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["ps".into()];
    let run = r.req_string("run")?;
    let step = r.opt_u64("step")?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--all", r.bool_or("all", false)?);
    push_flag(&mut args, "--json", want_json);
    push_opt(&mut args, "--node", r.opt_string("node")?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    if let Some(step) = step {
        args.push(step.to_string());
    }
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_events(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["events".into()];
    let run = r.req_string("run")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--from", r.opt_u64("from")?);
    push_opt(&mut args, "--to", r.opt_u64("to")?);
    push_flag(&mut args, "--json", want_json);
    push_opt(&mut args, "--node", r.opt_string("node")?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::JsonLines
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_replay(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["replay".into()];
    let run = r.req_string("run")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--from", r.opt_u64("from")?);
    push_flag(&mut args, "--json", want_json);
    push_opt(
        &mut args,
        "--machine",
        r.opt_enum("machine", &["every", "last", "none"])?,
    );
    push_flag(&mut args, "--bisect", r.bool_or("bisect", false)?);
    push_opt(&mut args, "--tries", r.opt_u32("tries")?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_bugreport(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["bugreport".into()];
    let run = r.req_string("run")?;
    if let Some(out) = r.opt_string("output")? {
        let resolved = resolve_host_path(workdir, &out)?;
        push_kv(&mut args, "--output", &resolved.to_string_lossy());
    }
    push_flag(&mut args, "--bisect", r.bool_or("bisect", false)?);
    push_flag(&mut args, "--replayable", r.bool_or("replayable", false)?);
    push_flag(&mut args, "--no-run", r.bool_or("no_run", false)?);
    push_flag(&mut args, "--open", r.bool_or("open", false)?);
    args.push("--".into());
    args.push(run);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_diff(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["diff".into()];
    let left = r.req_string("left")?;
    let right = r.req_string("right")?;
    let want_json = r.bool_or("json", true)?;
    let file = r.opt_string("file")?;
    let outputs = r.bool_or("outputs", false)?;
    let replays = file.is_some() || outputs;
    push_flag(&mut args, "--json", want_json);
    push_opt(&mut args, "--file", file);
    push_flag(&mut args, "--outputs", outputs);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(left);
    args.push(right);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, replays, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_blame_file(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["blame".into()];
    let left = r.req_string("left")?;
    let right = r.req_string("right")?;
    let path = r.req_string("path")?;
    push_opt(&mut args, "--offset", r.opt_usize("offset")?);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(left);
    args.push(right);
    args.push(path);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, true, max_bytes),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_blame_memory(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["blame".into()];
    let run = r.req_string("run")?;
    let at = r.req_u64("at")?;
    let expressions = r.opt_string_vec("expressions")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--at", Some(at));
    push_opt(&mut args, "--pid", r.opt_u32("pid")?);
    push_opt(&mut args, "--tid", r.opt_u32("tid")?);
    push_opt(&mut args, "--frame", r.opt_u32("frame")?);
    push_opt(&mut args, "--writes", r.opt_usize("writes")?);
    push_flag(&mut args, "--reads", r.bool_or("reads", false)?);
    push_opt(&mut args, "--since", r.opt_u64("since")?);
    push_opt(&mut args, "--max", r.opt_usize("max")?);
    let address = r.opt_string("address")?;
    push_opt(&mut args, "--address", address.clone());
    push_opt(&mut args, "--size", r.opt_u64("size")?);
    push_opt(
        &mut args,
        "--class",
        r.opt_enum(
            "class",
            &["pointer", "signed", "unsigned", "bool", "float", "bytes"],
        )?,
    );
    push_flag(&mut args, "--json", want_json);
    let max_bytes = r.max_output_bytes()?;

    if address.is_none() && expressions.is_empty() {
        bail!("blame_memory requires either 'expressions' or 'address' (with 'size')");
    }

    args.push("--".into());
    args.push(run);
    args.extend(expressions);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, true, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

// ---------------------------------------------------------------------------
// Cluster builders
// ---------------------------------------------------------------------------

fn build_cluster_run(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "run".into()];
    let spec = resolve_host_path(workdir, &r.req_string("spec")?)?;
    let want_json = r.bool_or("json", true)?;
    push_flag(
        &mut args,
        "--no-keyframes",
        r.bool_or("no_keyframes", false)?,
    );
    push_flag(&mut args, "--quiet", r.bool_or("quiet", want_json)?);
    push_flag(&mut args, "--json", want_json);
    push_cluster_common_args(r, &mut args)?;
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(spec.to_string_lossy().into_owned());
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_cluster_check(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "check".into()];
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--seed", r.opt_u64("seed")?);
    push_opt(&mut args, "--schedules", r.opt_u64("schedules")?);
    push_opt(&mut args, "--seeds", r.opt_u64("seeds")?);
    push_flag(&mut args, "--nemesis", r.bool_or("nemesis", false)?);
    push_flag(&mut args, "--buggify", r.bool_or("buggify", false)?);
    push_opt(&mut args, "--jobs", r.opt_usize("jobs")?);
    push_flag(&mut args, "--all", r.bool_or("all", false)?);
    push_flag(&mut args, "--no-narrow", r.bool_or("no_narrow", false)?);
    push_opt(
        &mut args,
        "--clock",
        r.opt_enum("clock", &["exits", "branches"])?,
    );
    push_flag(&mut args, "--json", want_json);
    let command = r.req_string_vec("command")?;
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.extend(command);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_cluster_explore(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "explore".into()];
    let spec = resolve_host_path(workdir, &r.req_string("spec")?)?;
    let want_json = r.bool_or("json", true)?;
    push_opt(
        &mut args,
        "--mode",
        r.opt_enum("mode", &["guided", "flat"])?,
    );
    push_opt(&mut args, "--branches", r.opt_usize("branches")?);
    push_opt(
        &mut args,
        "--time-budget",
        r.opt_u64_max("time_budget", MAX_TIMEOUT_SECONDS)?,
    );
    push_opt(&mut args, "--sample-ms", r.opt_u64("sample_ms")?);
    push_opt(
        &mut args,
        "--edge-buckets",
        r.opt_enum("edge_buckets", &["presence", "afl"])?,
    );
    let sancov = r.opt_enum("sancov", &["all", "services", "none"])?;
    let sancov_nodes = r.opt_string_vec("sancov_node")?;
    if sancov.is_some() && !sancov_nodes.is_empty() {
        bail!("cluster_explore accepts either 'sancov' or 'sancov_node', not both");
    }
    push_opt(&mut args, "--sancov", sancov);
    for node in sancov_nodes {
        push_kv(&mut args, "--sancov-node", &node);
    }
    push_opt(&mut args, "--warm-ms", r.opt_u64("warm_ms")?);
    push_flag(
        &mut args,
        "--no-warm-cache",
        r.bool_or("no_warm_cache", false)?,
    );
    for bin in r.opt_string_vec("sites_from")? {
        let resolved = resolve_host_path(workdir, &bin)?;
        push_kv(&mut args, "--sites-from", &resolved.to_string_lossy());
    }
    push_opt(&mut args, "--seed", r.opt_u64("seed")?);
    push_opt(&mut args, "--jobs", r.opt_usize("jobs")?);
    push_flag(&mut args, "--nemesis", r.bool_or("nemesis", false)?);
    push_flag(&mut args, "--buggify", r.bool_or("buggify", false)?);
    push_opt(&mut args, "--jitter-ms", r.opt_u64("jitter_ms")?);
    push_opt(&mut args, "--jitter-us", r.opt_u64("jitter_us")?);
    push_opt(
        &mut args,
        "--disk-read-latency-us",
        r.opt_u64("disk_read_latency_us")?,
    );
    push_opt(
        &mut args,
        "--disk-write-latency-us",
        r.opt_u64("disk_write_latency_us")?,
    );
    push_opt(
        &mut args,
        "--disk-flush-latency-us",
        r.opt_u64("disk_flush_latency_us")?,
    );
    push_opt(&mut args, "--disk-jitter-us", r.opt_u64("disk_jitter_us")?);
    push_opt(
        &mut args,
        "--disk-partial-flush-ppm",
        r.opt_u32("disk_partial_flush_ppm")?,
    );
    push_opt(
        &mut args,
        "--disk-torn-write-ppm",
        r.opt_u32("disk_torn_write_ppm")?,
    );
    push_opt(
        &mut args,
        "--disk-io-error-ppm",
        r.opt_u32("disk_io_error_ppm")?,
    );
    push_flag(&mut args, "--all", r.bool_or("all", false)?);
    push_flag(
        &mut args,
        "--record-failure",
        r.bool_or("record_failure", false)?,
    );
    push_flag(&mut args, "--minimize", r.bool_or("minimize", false)?);
    if let Some(out) = r.opt_string("minimize_out")? {
        let resolved = resolve_host_path(workdir, &out)?;
        push_kv(&mut args, "--minimize-out", &resolved.to_string_lossy());
    }
    push_opt(
        &mut args,
        "--timeout",
        r.opt_u64_max("timeout", MAX_TIMEOUT_SECONDS)?,
    );
    push_opt(&mut args, "--epoch", r.opt_u64("epoch")?);
    push_opt(
        &mut args,
        "--cpu",
        r.opt_enum("cpu", &["v3", "v3-compat", "host"])?,
    );
    push_opt(
        &mut args,
        "--clock",
        r.opt_enum("clock", &["exits", "branches"])?,
    );
    push_opt(&mut args, "--mem", r.opt_u64("mem")?);
    push_opt(&mut args, "--cores", r.opt_u32("cores")?);
    push_opt(&mut args, "--max-virtual-ms", r.opt_u64("max_virtual_ms")?);
    push_flag(&mut args, "--json", want_json);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(spec.to_string_lossy().into_owned());
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_cluster_replay(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "replay".into()];
    let cluster = r.req_string("cluster")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(
        &mut args,
        "--machine",
        r.opt_enum("machine", &["every", "last", "none"])?,
    );
    push_flag(&mut args, "--json", want_json);
    args.push("--".into());
    args.push(cluster);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_cluster_fork(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "fork".into()];
    let cluster = r.req_string("cluster")?;
    let at_ms = r.req_u64("at_ms")?;
    push_opt(&mut args, "--at-ms", Some(at_ms));
    push_opt(&mut args, "--schedule", r.opt_u64("schedule")?);
    push_opt(&mut args, "--seed", r.opt_u64("seed")?);
    push_flag(
        &mut args,
        "--no-keyframes",
        r.bool_or("no_keyframes", false)?,
    );
    push_flag(&mut args, "--quiet", r.bool_or("quiet", true)?);
    args.push("--".into());
    args.push(cluster);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOrDiffers,
    })
}

fn build_cluster_ls(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "ls".into()];
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--json", want_json);
    let max_bytes = r.max_output_bytes()?;
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::JsonLines
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cluster_show(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "show".into()];
    let cluster = r.req_string("cluster")?;
    let want_json = r.bool_or("json", true)?;
    push_flag(&mut args, "--json", want_json);
    args.push("--".into());
    args.push(cluster);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cluster_net(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "net".into()];
    let cluster = r.req_string("cluster")?;
    let want_json = r.bool_or("json", true)?;
    push_opt(&mut args, "--node", r.opt_string("node")?);
    push_flag(&mut args, "--faults", r.bool_or("faults", false)?);
    push_flag(&mut args, "--drops", r.bool_or("drops", false)?);
    push_opt(&mut args, "--from-ms", r.opt_u64("from_ms")?);
    push_opt(&mut args, "--to-ms", r.opt_u64("to_ms")?);
    push_flag(&mut args, "--json", want_json);
    let max_bytes = r.max_output_bytes()?;
    args.push("--".into());
    args.push(cluster);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, max_bytes),
        output_mode: if want_json {
            OutputMode::JsonLines
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cluster_pcap(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "pcap".into()];
    let cluster = r.req_string("cluster")?;
    let raw_out = r.req_string("output")?;
    if raw_out == "-" {
        bail!("cluster_pcap requires a real host file path for 'output' (not '-')");
    }
    let output = resolve_host_path(workdir, &raw_out)?;
    // Stream raw pcap bytes on stdout into our private stage-then-commit writer
    // so cancellation or replay failure never truncates an existing capture.
    push_kv(&mut args, "--output", "-");
    push_opt(&mut args, "--node", r.opt_string("node")?);
    push_opt(&mut args, "--from-ms", r.opt_u64("from_ms")?);
    push_opt(&mut args, "--to-ms", r.opt_u64("to_ms")?);
    args.push("--".into());
    args.push(cluster);
    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: None,
            output_file: Some(OutputTarget::Path(output)),
            staged_path_arg: None,
            replays_progress: false,
            timeout: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
        output_mode: OutputMode::WrittenFile,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cluster_video(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "video".into()];
    let cluster = r.req_string("cluster")?;
    let node = r.req_string("node")?;
    let output = resolve_host_path(workdir, &r.req_string("output")?)?;
    let from_ms = r.opt_u64("from_ms")?;
    let to_ms = r.opt_u64("to_ms")?;
    if let (Some(from), Some(to)) = (from_ms, to_ms)
        && from > to
    {
        bail!("from_ms ({from}) must be less than or equal to to_ms ({to})");
    }
    push_kv(&mut args, "--node", &node);
    push_opt(&mut args, "--fps", r.opt_u32("fps")?);
    push_opt(&mut args, "--from-ms", from_ms);
    push_opt(&mut args, "--to-ms", to_ms);
    push_flag(&mut args, "--timestamp", r.bool_or("timestamp", false)?);
    push_flag(&mut args, "--show-input", r.bool_or("show_input", false)?);
    args.push("--".into());
    args.push(cluster);
    Ok(ToolAction::RunCli {
        spec: RunSpec {
            args,
            stdin_data: None,
            output_file: None,
            staged_path_arg: Some(StagedPathArg {
                flag: "--output",
                target: output,
            }),
            replays_progress: false,
            timeout: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        },
        output_mode: OutputMode::WrittenFile,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cluster_frames(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "frames".into()];
    let cluster = r.req_string("cluster")?;
    let node = r.req_string("node")?;
    let want_json = r.bool_or("json", true)?;
    push_kv(&mut args, "--node", &node);
    push_opt(&mut args, "--fps", r.opt_u32("fps")?);
    push_opt(&mut args, "--max-width", r.opt_u32("max_width")?);
    push_flag(&mut args, "--no-input", r.bool_or("no_input", false)?);
    push_flag(&mut args, "--json", want_json);
    args.push("--".into());
    args.push(cluster);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: if want_json {
            OutputMode::Json
        } else {
            OutputMode::Text
        },
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cluster_remove(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut args = vec!["cluster".into(), "remove".into()];
    let clusters = r.req_string_vec("clusters")?;
    args.push("--".into());
    args.extend(clusters);
    Ok(ToolAction::RunCli {
        spec: simple_spec(args, false, DEFAULT_MAX_OUTPUT_BYTES),
        output_mode: OutputMode::Text,
        exit_policy: ExitPolicy::ZeroOnly,
    })
}

fn build_cluster_inspect_start(r: &mut ArgReader<'_>) -> Result<ToolAction> {
    let mut cli_args = vec!["cluster".into(), "inspect".into()];
    let cluster = r.req_string("cluster")?;
    push_opt(&mut cli_args, "--at-ms", r.opt_u64("at_ms")?);
    for fwd in r.req_string_vec("forwards")? {
        push_kv(&mut cli_args, "--forward", &fwd);
    }
    push_opt(&mut cli_args, "--bind", r.opt_string("bind")?);
    cli_args.push("--json".into());
    cli_args.push("--exit-on-stdin-eof".into());
    cli_args.push("--".into());
    cli_args.push(cluster);
    let startup_timeout = r.opt_timeout("startup_timeout_seconds", DEFAULT_STARTUP_TIMEOUT)?;
    Ok(ToolAction::StartSession {
        kind: SessionKind::ClusterInspect,
        cli_args,
        startup_timeout,
    })
}

fn build_cluster_serve_start(r: &mut ArgReader<'_>, workdir: &Path) -> Result<ToolAction> {
    let mut cli_args = vec!["cluster".into(), "serve".into()];
    let socket = r.opt_string("socket")?;
    let listen = r.opt_string("listen")?;
    if socket.is_some() && listen.is_some() {
        bail!("cluster_serve_start accepts either 'socket' or 'listen', not both");
    }
    if let Some(sock) = socket {
        let resolved = resolve_host_path(workdir, &sock)?;
        push_kv(&mut cli_args, "--socket", &resolved.to_string_lossy());
    }
    push_opt(&mut cli_args, "--listen", listen);
    push_opt(
        &mut cli_args,
        "--cpu",
        r.opt_enum("cpu", &["v3", "v3-compat", "host"])?,
    );
    push_opt(
        &mut cli_args,
        "--clock",
        r.opt_enum("clock", &["exits", "branches"])?,
    );
    cli_args.push("--exit-on-stdin-eof".into());
    let startup_timeout = r.opt_timeout("startup_timeout_seconds", DEFAULT_STARTUP_TIMEOUT)?;
    Ok(ToolAction::StartSession {
        kind: SessionKind::ClusterServe,
        cli_args,
        startup_timeout,
    })
}

// ---------------------------------------------------------------------------
// JSON Schema builders
// ---------------------------------------------------------------------------

fn empty_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false,
    })
}

fn obj_schema(props: Map<String, Value>, required: &[&str]) -> Value {
    let mut map = Map::new();
    map.insert("type".into(), json!("object"));
    map.insert("properties".into(), Value::Object(props));
    if !required.is_empty() {
        map.insert("required".into(), json!(required));
    }
    map.insert("additionalProperties".into(), json!(false));
    Value::Object(map)
}

fn prop_str(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

fn prop_enum(desc: &str, values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values, "description": desc })
}

fn prop_int(desc: &str) -> Value {
    json!({ "type": "integer", "minimum": 0, "description": desc })
}

fn prop_int_range(desc: &str, min: u64, max: u64) -> Value {
    json!({ "type": "integer", "minimum": min, "maximum": max, "description": desc })
}

fn prop_bool(desc: &str) -> Value {
    json!({ "type": "boolean", "description": desc })
}

fn prop_str_arr(desc: &str) -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "description": desc,
    })
}

fn add_machine_props(p: &mut Map<String, Value>) {
    p.insert("seed".into(), prop_int("RNG seed for the VM (default 0)."));
    p.insert(
        "schedule".into(),
        prop_int("Thread schedule seed (0 = unperturbed)."),
    );
    p.insert(
        "schedule_from".into(),
        prop_int("First step at which reschedules may occur."),
    );
    p.insert(
        "schedule_until".into(),
        prop_int("Step after which no reschedules are requested."),
    );
    p.insert(
        "stall_max".into(),
        prop_str("Longest perturbed stall duration (e.g. '50ms', up to '1s')."),
    );
    p.insert(
        "cpu".into(),
        prop_enum("Guest CPU model.", &["v3", "v3-compat", "host"]),
    );
    p.insert(
        "clock".into(),
        prop_enum("Virtual clock source.", &["auto", "exits", "branches"]),
    );
    p.insert("mem".into(), prop_int("VM RAM in MiB (default 1024)."));
    p.insert(
        "cores".into(),
        prop_int("Virtual CPU count reported to guest programs."),
    );
    p.insert(
        "epoch".into(),
        prop_int("Guest boot wall clock in Unix seconds (default start of today UTC)."),
    );
    p.insert("name".into(), prop_str("Human-readable name for the run."));
    p.insert(
        "quiet".into(),
        prop_bool("Suppress live guest output echo."),
    );
    p.insert(
        "no_keyframes".into(),
        prop_bool("Skip taking keyframes (faster, slower mid-run seeking)."),
    );
    p.insert(
        "timeout".into(),
        prop_int_range(
            "Host wall-clock timeout in seconds (0 to 86400).",
            0,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    p.insert(
        "kernel_args".into(),
        prop_str("Extra Linux kernel command-line arguments."),
    );
}

fn add_image_props(p: &mut Map<String, Value>) {
    p.insert(
        "root".into(),
        prop_str("Host path to root filesystem (directory, erofs image, or tarball)."),
    );
    p.insert(
        "env".into(),
        prop_str_arr("Environment variables for the command as KEY=VALUE."),
    );
    p.insert(
        "cwd".into(),
        prop_str("Working directory inside the VM (default '/')."),
    );
    p.insert(
        "tty".into(),
        prop_bool("Allocate a PTY for the guest command."),
    );
    p.insert(
        "argv".into(),
        prop_str_arr("Command and arguments to execute inside the VM."),
    );
}

fn add_cluster_common_props(p: &mut Map<String, Value>) {
    p.insert("seed".into(), prop_int("Cluster RNG seed (default 0)."));
    p.insert(
        "schedule".into(),
        prop_int("Schedule and fault perturbation seed (0 = unperturbed)."),
    );
    p.insert("epoch".into(), prop_int("Boot wall clock in Unix seconds."));
    p.insert(
        "cpu".into(),
        prop_enum(
            "Guest CPU model for every node.",
            &["v3", "v3-compat", "host"],
        ),
    );
    p.insert(
        "clock".into(),
        prop_enum("Virtual clock source.", &["exits", "branches"]),
    );
    p.insert("mem".into(), prop_int("Override per-node RAM in MiB."));
    p.insert(
        "cores".into(),
        prop_int("Override virtual core count per node."),
    );
    p.insert(
        "max_virtual_ms".into(),
        prop_int("Override maximum cluster virtual time in ms."),
    );
    p.insert(
        "nemesis".into(),
        prop_bool("Enable schedule-driven nemesis (partitions, heals, crashes, restarts)."),
    );
    p.insert(
        "buggify".into(),
        prop_bool("Enable guest BUGGIFY fault sites drawn from the seed."),
    );
    p.insert(
        "timeout".into(),
        prop_int_range(
            "Host wall-clock timeout in seconds (0 to 86400).",
            0,
            MAX_TIMEOUT_SECONDS,
        ),
    );
}

fn add_json_prop(p: &mut Map<String, Value>) {
    p.insert(
        "json".into(),
        prop_bool("Return structured JSON output (default true)."),
    );
}

fn add_max_output_prop(p: &mut Map<String, Value>) {
    p.insert(
        "max_output_bytes".into(),
        prop_int_range(
            "Maximum stdout bytes captured in memory (0 to 16777216, default 262144).",
            0,
            HARD_MAX_OUTPUT_BYTES as u64,
        ),
    );
}

fn schema_run() -> Value {
    let mut p = Map::new();
    add_image_props(&mut p);
    add_machine_props(&mut p);
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["root", "argv"])
}

fn schema_nix() -> Value {
    let mut p = Map::new();
    p.insert(
        "installable".into(),
        prop_str("A .drv path or Nix installable such as 'nixpkgs#hello'."),
    );
    p.insert(
        "compare_with".into(),
        prop_str_arr("Additional binary cache URLs to compare outputs against."),
    );
    p.insert(
        "no_compare".into(),
        prop_bool("Compare only with the local Nix store; query no binary caches."),
    );
    add_machine_props(&mut p);
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["installable"])
}

fn schema_build() -> Value {
    let mut p = Map::new();
    p.insert(
        "description".into(),
        prop_str("Host path to Nix external-builder JSON build description."),
    );
    p.insert(
        "external_builder".into(),
        prop_bool("Emit Nix external-builder ready marker before logs."),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["description"])
}

fn schema_check() -> Value {
    let mut p = Map::new();
    p.insert(
        "installable".into(),
        prop_str("Nix .drv or installable to check (omit when using root+argv or run)."),
    );
    p.insert(
        "run".into(),
        prop_str("Existing run id/prefix/name/@ to check by forking at schedule_from."),
    );
    add_image_props(&mut p);
    p.insert(
        "schedules".into(),
        prop_int("Number of perturbed schedules to try besides schedule 0 (default 64)."),
    );
    p.insert(
        "seeds".into(),
        prop_int("Number of RNG seeds to try starting from seed (default 1)."),
    );
    p.insert(
        "dirents".into(),
        prop_int("Number of directory-entry orders to try (default 0)."),
    );
    p.insert(
        "properties".into(),
        prop_str_arr("Properties to check (e.g. 'same-outcome', 'exit-zero', 'no-crash', 'no-orphans', 'sdk', 'script=PATH')."),
    );
    p.insert(
        "properties_file".into(),
        prop_str("Host path to a file containing one property per line."),
    );
    p.insert(
        "all".into(),
        prop_bool("Try every schedule instead of stopping at the first differing run."),
    );
    p.insert(
        "no_narrow".into(),
        prop_bool("Skip narrowing the first differing run to the deciding step."),
    );
    p.insert(
        "jobs".into(),
        prop_int("Number of VMs to run in parallel (default host CPU count)."),
    );
    p.insert(
        "where".into(),
        prop_bool("Also resolve source locations with gdb when a schedule differs."),
    );
    add_machine_props(&mut p);
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &[])
}

fn schema_fork() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Parent run id, prefix, name, or @N."),
    );
    p.insert("step".into(), prop_int("Step at which to branch the run."));
    p.insert(
        "schedule".into(),
        prop_int("Schedule seed for the fork (default 1, or 0 when seed is set)."),
    );
    p.insert(
        "seed".into(),
        prop_int("Optional new RNG seed from step onward."),
    );
    p.insert(
        "stall_max".into(),
        prop_str("Longest stall duration (e.g. '50ms')."),
    );
    p.insert("quiet".into(), prop_bool("Suppress live guest output."));
    p.insert(
        "timeout".into(),
        prop_int_range(
            "Host wall-clock timeout in seconds (0 to 86400).",
            0,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run", "step"])
}

fn schema_ls() -> Value {
    let mut p = Map::new();
    p.insert(
        "limit".into(),
        prop_int("List only the newest N matching runs."),
    );
    p.insert(
        "name".into(),
        prop_str("Filter to runs whose name contains this text."),
    );
    p.insert(
        "status".into(),
        prop_enum(
            "Filter by run status.",
            &[
                "passed",
                "failed",
                "timed-out",
                "running",
                "interrupted",
                "unreadable",
            ],
        ),
    );
    p.insert(
        "forks_of".into(),
        prop_str("Only list runs forked from this run (and their descendants)."),
    );
    p.insert(
        "since".into(),
        prop_str("Only runs made since WHEN (e.g. '30m', '2h', '7d', '2026-10-01')."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &[])
}

fn schema_show() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    add_json_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_summary() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "compare".into(),
        prop_str("Optional second run id/prefix/name/@ to compare against."),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_prune() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Root run id, prefix, name, or @N."));
    p.insert(
        "identical".into(),
        prop_bool("Remove forks whose trace matches an older run (default true)."),
    );
    p.insert(
        "dry_run".into(),
        prop_bool("Report removals without deleting."),
    );
    add_json_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_remove() -> Value {
    let mut p = Map::new();
    p.insert(
        "runs".into(),
        prop_str_arr("One or more run ids, prefixes, names, or @N to remove."),
    );
    p.insert(
        "dry_run".into(),
        prop_bool("Report removals without deleting."),
    );
    add_json_prop(&mut p);
    obj_schema(p, &["runs"])
}

fn schema_gc() -> Value {
    let mut p = Map::new();
    p.insert(
        "dry_run".into(),
        prop_bool("Report reclaimable storage without deleting."),
    );
    add_json_prop(&mut p);
    obj_schema(p, &[])
}

fn schema_export() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "output".into(),
        prop_str("Destination .rwd path (default '<id>.rwd' in workdir)."),
    );
    p.insert(
        "replayable".into(),
        prop_bool("Include keyframes, pages, input image, and kernel for replay."),
    );
    p.insert(
        "with_answers".into(),
        prop_bool("Replay and embed thread locations and written files at failures/bookmarks."),
    );
    obj_schema(p, &["run"])
}

fn schema_import() -> Value {
    let mut p = Map::new();
    p.insert(
        "file".into(),
        prop_str("Host path to a .rwd file or an http(s) URL."),
    );
    add_json_prop(&mut p);
    obj_schema(p, &["file"])
}

fn schema_log() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "step".into(),
        prop_int("Print output up to this step (default end)."),
    );
    p.insert(
        "steps".into(),
        prop_bool("Prefix each output line with its step and pid."),
    );
    p.insert(
        "node".into(),
        prop_str("Node name when inspecting a multi-node cluster run."),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_ps() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "step".into(),
        prop_int("Step to inspect (default end of run)."),
    );
    p.insert("all".into(), prop_bool("Include kernel threads."));
    p.insert(
        "node".into(),
        prop_str("Node name when inspecting a multi-node cluster run."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_events() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "from".into(),
        prop_int("First step to include (default 0)."),
    );
    p.insert("to".into(), prop_int("Last step to include (default end)."));
    p.insert(
        "node".into(),
        prop_str("Node name when inspecting a multi-node cluster run."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_replay() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "from".into(),
        prop_int("Start replay from the keyframe at or before this step."),
    );
    p.insert(
        "machine".into(),
        prop_enum(
            "Where to compare whole-machine state.",
            &["every", "last", "none"],
        ),
    );
    p.insert(
        "bisect".into(),
        prop_bool("When replay differs, bisect the exact step and instruction."),
    );
    p.insert(
        "tries".into(),
        prop_int("Attempts for --bisect on intermittent divergences."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_diff() -> Value {
    let mut p = Map::new();
    p.insert("left".into(), prop_str("Left run id, prefix, name, or @N."));
    p.insert(
        "right".into(),
        prop_str("Right run id, prefix, name, or @N."),
    );
    p.insert(
        "file".into(),
        prop_str("Compare one guest file path as left at job exit instead of trace events."),
    );
    p.insert(
        "outputs".into(),
        prop_bool("List all output/written files whose bytes differ at job exit."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["left", "right"])
}

fn schema_blame_file() -> Value {
    let mut p = Map::new();
    p.insert("left".into(), prop_str("Left run id, prefix, name, or @N."));
    p.insert(
        "right".into(),
        prop_str("Right run id, prefix, name, or @N."),
    );
    p.insert(
        "path".into(),
        prop_str("Absolute guest file path inside the VM to explain."),
    );
    p.insert(
        "offset".into(),
        prop_int("Specific byte offset to explain (default first differing byte)."),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["left", "right", "path"])
}

fn schema_blame_memory() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "at".into(),
        prop_int("Step at which to evaluate and blame memory."),
    );
    p.insert(
        "expressions".into(),
        prop_str_arr(
            "Source-language expressions to blame (e.g. ['p->queue']). Omit when using address.",
        ),
    );
    p.insert("pid".into(), prop_int("Process id to inspect."));
    p.insert("tid".into(), prop_int("Thread id to inspect."));
    p.insert(
        "frame".into(),
        prop_int("Frame index (as numbered by 'where')."),
    );
    p.insert(
        "writes".into(),
        prop_int("List each value's last N writes (default 1)."),
    );
    p.insert(
        "reads".into(),
        prop_bool("List both reads and writes since --since (oldest first)."),
    );
    p.insert("since".into(), prop_int("Earliest step to search back to."));
    p.insert(
        "max".into(),
        prop_int("Maximum accesses returned with reads=true."),
    );
    p.insert(
        "address".into(),
        prop_str("Hex memory address to watch instead of expressions (requires size)."),
    );
    p.insert(
        "size".into(),
        prop_int("Number of bytes to watch at address."),
    );
    p.insert(
        "class".into(),
        prop_enum(
            "How bytes at address are formatted.",
            &["pointer", "signed", "unsigned", "bool", "float", "bytes"],
        ),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run", "at"])
}

fn schema_cat() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "step".into(),
        prop_int("Step at which to read the guest file."),
    );
    p.insert(
        "path".into(),
        prop_str("Guest path (absolute or relative to the process cwd)."),
    );
    p.insert(
        "pid".into(),
        prop_int("Resolve path in this guest pid's view."),
    );
    p.insert(
        "node".into(),
        prop_str("Node name when inspecting a multi-node cluster run."),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["run", "step", "path"])
}

fn schema_cat_export() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "step".into(),
        prop_int("Step at which to export the guest path."),
    );
    p.insert(
        "path".into(),
        prop_str("Guest path (absolute or relative to the process cwd)."),
    );
    p.insert(
        "output_path".into(),
        prop_str(
            "Host file path to write the raw file or tar archive to (resolved against workdir).",
        ),
    );
    p.insert(
        "pid".into(),
        prop_int("Resolve path in this guest pid's view."),
    );
    p.insert(
        "archive".into(),
        prop_enum(
            "Export path tree as an archive instead of a single file.",
            &["tar"],
        ),
    );
    p.insert(
        "node".into(),
        prop_str("Node name when inspecting a multi-node cluster run."),
    );
    obj_schema(p, &["run", "step", "path", "output_path"])
}

fn schema_files() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "step".into(),
        prop_int("Step at which to list the directory."),
    );
    p.insert("path".into(), prop_str("Guest directory path."));
    p.insert(
        "pid".into(),
        prop_int("Resolve path in this guest pid's view."),
    );
    p.insert(
        "node".into(),
        prop_str("Node name when inspecting a multi-node cluster run."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run", "step", "path"])
}

fn schema_where() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert("step".into(), prop_int("Step to locate."));
    p.insert("pid".into(), prop_int("Process id to inspect."));
    p.insert("tid".into(), prop_int("Thread id to inspect."));
    p.insert(
        "frames".into(),
        prop_int("Number of caller frames to show."),
    );
    p.insert(
        "after_write".into(),
        prop_str("Hex address; inspect right after the hit-th write in this step (requires size)."),
    );
    p.insert(
        "after_access".into(),
        prop_str(
            "Hex address; inspect right after the hit-th read/write in this step (requires size).",
        ),
    );
    p.insert(
        "size".into(),
        prop_int("Byte size for after_write / after_access."),
    );
    p.insert(
        "hit".into(),
        prop_int("1-based hit index within the step (default 1)."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run", "step"])
}

fn schema_threads() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert("from".into(), prop_int("First step (default job start)."));
    p.insert("to".into(), prop_int("Last step (default run end)."));
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_time() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "in".into(),
        prop_str("Focus inside one process by pid, program name, or argv word."),
    );
    p.insert(
        "chain".into(),
        prop_bool("Print the critical-path chain in order."),
    );
    p.insert(
        "lines".into(),
        prop_int("Number of rows to display in the summary table."),
    );
    p.insert(
        "folded".into(),
        prop_bool("Print folded stacks (microseconds) for flamegraph tools."),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["run"])
}

fn schema_time_perfetto() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "perfetto".into(),
        prop_str("Host path to write the Perfetto trace file (resolved against workdir)."),
    );
    obj_schema(p, &["run", "perfetto"])
}

fn schema_shell() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "step".into(),
        prop_int("Step at which to open the throwaway fork."),
    );
    p.insert(
        "command".into(),
        prop_str("Shell command(s) piped into the VM shell (exits automatically on EOF)."),
    );
    p.insert(
        "pid".into(),
        prop_int("Process whose root and cwd to enter."),
    );
    p.insert(
        "with".into(),
        prop_str_arr("Extra Nix installables (e.g. 'nixpkgs#strace') mounted into the VM."),
    );
    p.insert(
        "node".into(),
        prop_str("Node name when inspecting a multi-node cluster run."),
    );
    p.insert(
        "timeout_seconds".into(),
        prop_int_range(
            "Host timeout in seconds (1 to 86400, default 60).",
            1,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["run", "step", "command"])
}

fn schema_gdb() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "step".into(),
        prop_int("Step at which to debug the throwaway fork."),
    );
    p.insert("pid".into(), prop_int("Process id to debug."));
    p.insert("tid".into(), prop_int("Thread id to start in."));
    p.insert("frame".into(), prop_int("Frame index to start in."));
    p.insert(
        "commands".into(),
        prop_str_arr("GDB commands to run in -batch mode (each passed as -ex CMD)."),
    );
    p.insert(
        "gdb_args".into(),
        prop_str_arr("Raw extra arguments passed directly to gdb after '--'."),
    );
    p.insert(
        "timeout_seconds".into(),
        prop_int_range(
            "Host timeout in seconds (1 to 86400, default 60).",
            1,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    add_max_output_prop(&mut p);
    obj_schema(p, &["run", "step"])
}

fn schema_gdb_listen_start() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert(
        "step".into(),
        prop_int("Step at which to serve the throwaway fork."),
    );
    p.insert("pid".into(), prop_int("Process id to debug."));
    p.insert("tid".into(), prop_int("Thread id to start in."));
    p.insert("frame".into(), prop_int("Frame index to start in."));
    p.insert(
        "listen".into(),
        prop_str("TCP bind address for GDB remote server (default '127.0.0.1:0')."),
    );
    p.insert(
        "gdb_args".into(),
        prop_str_arr("Extra arguments included in the suggested gdb connect command."),
    );
    p.insert(
        "startup_timeout_seconds".into(),
        prop_int_range(
            "Seconds to wait for the GDB listener to bind (1 to 86400, default 60).",
            1,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    obj_schema(p, &["run", "step"])
}

fn schema_bugreport() -> Value {
    let mut p = Map::new();
    p.insert("run".into(), prop_str("Run id, prefix, name, or @N."));
    p.insert("output".into(), prop_str("Destination directory path."));
    p.insert(
        "bisect".into(),
        prop_bool("Include `rewind replay --bisect` output."),
    );
    p.insert(
        "replayable".into(),
        prop_bool("Also write a full replayable .rwd export."),
    );
    p.insert(
        "no_run".into(),
        prop_bool("Omit the trace .rwd file from the bugreport directory."),
    );
    p.insert(
        "open".into(),
        prop_bool("Open the prefilled GitHub issue URL in a browser (default false)."),
    );
    obj_schema(p, &["run"])
}

fn schema_open() -> Value {
    let mut p = Map::new();
    p.insert(
        "run".into(),
        prop_str("Run or cluster id, prefix, name, or @N."),
    );
    p.insert(
        "step".into(),
        prop_int("Optional initial step in the desktop app."),
    );
    p.insert(
        "compare".into(),
        prop_str("Optional second run to show side-by-side."),
    );
    p.insert(
        "node".into(),
        prop_str("Node name when opening a cluster run."),
    );
    obj_schema(p, &["run"])
}

fn schema_cluster_run() -> Value {
    let mut p = Map::new();
    p.insert(
        "spec".into(),
        prop_str("Host path to JSON cluster spec file."),
    );
    p.insert(
        "no_keyframes".into(),
        prop_bool("Skip taking cluster keyframes."),
    );
    p.insert(
        "quiet".into(),
        prop_bool("Suppress live node stdout/stderr echo."),
    );
    add_cluster_common_props(&mut p);
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["spec"])
}

fn schema_cluster_check() -> Value {
    let mut p = Map::new();
    p.insert(
        "command".into(),
        prop_str_arr(
            "Command and arguments executed for each trial (e.g. ['python3', 'test.py']).",
        ),
    );
    p.insert("seed".into(), prop_int("Starting RNG seed (default 0)."));
    p.insert(
        "schedules".into(),
        prop_int("Number of perturbed schedules besides schedule 0 (default 16)."),
    );
    p.insert(
        "seeds".into(),
        prop_int("Number of RNG seeds to try (default 1)."),
    );
    p.insert(
        "nemesis".into(),
        prop_bool("Enable schedule-driven nemesis on perturbed runs."),
    );
    p.insert(
        "buggify".into(),
        prop_bool("Enable BUGGIFY on perturbed runs."),
    );
    p.insert("jobs".into(), prop_int("Parallel worker count."));
    p.insert(
        "all".into(),
        prop_bool("Run every schedule instead of stopping at the first failure."),
    );
    p.insert(
        "no_narrow".into(),
        prop_bool("Skip bisecting the deciding fault window."),
    );
    p.insert(
        "clock".into(),
        prop_enum(
            "Virtual clock forwarded via REWIND_CLOCK.",
            &["exits", "branches"],
        ),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["command"])
}

fn schema_cluster_explore() -> Value {
    let mut p = Map::new();
    p.insert(
        "spec".into(),
        prop_str("Host path to JSON cluster spec file."),
    );
    p.insert(
        "mode".into(),
        prop_enum("Exploration strategy.", &["guided", "flat"]),
    );
    p.insert(
        "branches".into(),
        prop_int("Maximum number of branches to run (default 32)."),
    );
    p.insert(
        "time_budget".into(),
        prop_int_range(
            "Wall-clock budget in seconds (0 to 86400).",
            0,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    p.insert(
        "sample_ms".into(),
        prop_int("Coverage sampling interval in virtual ms."),
    );
    p.insert(
        "edge_buckets".into(),
        prop_enum(
            "Sanitizer-coverage edge hit-count bucketing ('presence' = 1-bit edge discovery; 'afl' = 8-bit AFL buckets).",
            &["presence", "afl"],
        ),
    );
    p.insert(
        "sancov".into(),
        prop_enum(
            "Which node roles contribute sanitizer-coverage edges (mutually exclusive with sancov_node).",
            &["all", "services", "none"],
        ),
    );
    p.insert(
        "sancov_node".into(),
        prop_str_arr(
            "Restrict sanitizer-coverage edge scoring to the named node(s) (mutually exclusive with sancov).",
        ),
    );
    p.insert(
        "warm_ms".into(),
        prop_int("Virtual-time warm root checkpoint in ms."),
    );
    p.insert(
        "no_warm_cache".into(),
        prop_bool(
            "Disable reading and writing the persistent warm-root snapshot cache under $REWIND_HOME/cache/warm-roots.",
        ),
    );
    p.insert(
        "sites_from".into(),
        prop_str_arr("Host paths to guest ELF binaries containing rewind_sites probe tables (resolved against workdir)."),
    );
    p.insert("seed".into(), prop_int("Base RNG seed."));
    p.insert("jobs".into(), prop_int("Parallel warm worker count."));
    p.insert(
        "nemesis".into(),
        prop_bool("Enable nemesis across branches."),
    );
    p.insert(
        "buggify".into(),
        prop_bool("Enable BUGGIFY across branches."),
    );
    p.insert(
        "jitter_ms".into(),
        prop_int("Override branch network jitter in ms."),
    );
    p.insert(
        "jitter_us".into(),
        prop_int("Override branch network jitter in us."),
    );
    p.insert(
        "disk_read_latency_us".into(),
        prop_int("Disk read latency in us."),
    );
    p.insert(
        "disk_write_latency_us".into(),
        prop_int("Disk write latency in us."),
    );
    p.insert(
        "disk_flush_latency_us".into(),
        prop_int("Disk flush latency in us."),
    );
    p.insert("disk_jitter_us".into(), prop_int("Disk I/O jitter in us."));
    p.insert(
        "disk_partial_flush_ppm".into(),
        prop_int("Partial flush survival rate (ppm)."),
    );
    p.insert(
        "disk_torn_write_ppm".into(),
        prop_int("Torn write rate on crash (ppm)."),
    );
    p.insert(
        "disk_io_error_ppm".into(),
        prop_int("Disk EIO injection rate (ppm)."),
    );
    p.insert(
        "all".into(),
        prop_bool("Evaluate all branches instead of stopping on first failure."),
    );
    p.insert(
        "record_failure".into(),
        prop_bool("Re-record the first failing branch with full keyframes."),
    );
    p.insert(
        "minimize".into(),
        prop_bool("Delta-debug the first failing lineage and compute divergence diff."),
    );
    p.insert(
        "minimize_out".into(),
        prop_str("Host path to write minimized reproducer JSON (implies minimize)."),
    );
    p.insert(
        "timeout".into(),
        prop_int_range(
            "Per-branch wall-clock timeout in seconds (0 to 86400).",
            0,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    p.insert("epoch".into(), prop_int("Boot wall clock in Unix seconds."));
    p.insert(
        "cpu".into(),
        prop_enum("Guest CPU model.", &["v3", "v3-compat", "host"]),
    );
    p.insert(
        "clock".into(),
        prop_enum("Virtual clock source.", &["exits", "branches"]),
    );
    p.insert("mem".into(), prop_int("Override per-node RAM in MiB."));
    p.insert(
        "cores".into(),
        prop_int("Override virtual core count per node."),
    );
    p.insert(
        "max_virtual_ms".into(),
        prop_int("Override maximum cluster virtual time in ms."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["spec"])
}

fn schema_cluster_replay() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Cluster run id, prefix, name, or @N."),
    );
    p.insert(
        "machine".into(),
        prop_enum(
            "Where to compare machine and switch state.",
            &["every", "last", "none"],
        ),
    );
    add_json_prop(&mut p);
    obj_schema(p, &["cluster"])
}

fn schema_cluster_fork() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Parent cluster run id, prefix, name, or @N."),
    );
    p.insert(
        "at_ms".into(),
        prop_int("Virtual timestamp (ms) at which to fork."),
    );
    p.insert(
        "schedule".into(),
        prop_int("New schedule seed from at_ms onward (default 1)."),
    );
    p.insert("seed".into(), prop_int("Optional new cluster RNG seed."));
    p.insert("no_keyframes".into(), prop_bool("Skip taking keyframes."));
    p.insert(
        "quiet".into(),
        prop_bool("Suppress live node output (default true)."),
    );
    obj_schema(p, &["cluster", "at_ms"])
}

fn schema_cluster_ls() -> Value {
    let mut p = Map::new();
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &[])
}

fn schema_cluster_show() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Cluster run id, prefix, name, or @N."),
    );
    add_json_prop(&mut p);
    obj_schema(p, &["cluster"])
}

fn schema_cluster_net() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Cluster run id, prefix, name, or @N."),
    );
    p.insert(
        "node".into(),
        prop_str("Filter events involving this node name."),
    );
    p.insert("faults".into(), prop_bool("Show only fault events."));
    p.insert("drops".into(), prop_bool("Show only dropped packets."));
    p.insert(
        "from_ms".into(),
        prop_int("Start of virtual-time window in ms."),
    );
    p.insert(
        "to_ms".into(),
        prop_int("End of virtual-time window in ms."),
    );
    add_json_prop(&mut p);
    add_max_output_prop(&mut p);
    obj_schema(p, &["cluster"])
}

fn schema_cluster_pcap() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Cluster run id, prefix, name, or @N."),
    );
    p.insert(
        "output".into(),
        prop_str("Host path for the output .pcap file (published atomically via staged write)."),
    );
    p.insert(
        "node".into(),
        prop_str("Filter packets involving this node."),
    );
    p.insert(
        "from_ms".into(),
        prop_int("Start of virtual-time window in ms."),
    );
    p.insert(
        "to_ms".into(),
        prop_int("End of virtual-time window in ms."),
    );
    obj_schema(p, &["cluster", "output"])
}

fn schema_cluster_video() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Cluster run id, prefix, name, or @N."),
    );
    p.insert(
        "node".into(),
        prop_str("Node whose /dev/fb0 framebuffer to capture."),
    );
    p.insert(
        "output".into(),
        prop_str("Host path for output (.mp4, .webm, .gif, .png, .bmp, or .raw)."),
    );
    p.insert(
        "fps".into(),
        prop_int("Virtual frames per second (default 30)."),
    );
    p.insert(
        "from_ms".into(),
        prop_int("Start of virtual-time window in ms."),
    );
    p.insert(
        "to_ms".into(),
        prop_int("End of virtual-time window in ms."),
    );
    p.insert(
        "timestamp".into(),
        prop_bool("Burn virtual timestamp into top-right corner."),
    );
    p.insert(
        "show_input".into(),
        prop_bool("Render recorded cursor, click ripples, and keypress overlay."),
    );
    obj_schema(p, &["cluster", "node", "output"])
}

fn schema_cluster_frames() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Cluster run id, prefix, name, or @N."),
    );
    p.insert(
        "node".into(),
        prop_str("Node whose /dev/fb0 framebuffer to sample."),
    );
    p.insert(
        "fps".into(),
        prop_int("Virtual frames per second (default 10)."),
    );
    p.insert(
        "max_width".into(),
        prop_int("Maximum strip width in pixels (default 480)."),
    );
    p.insert(
        "no_input".into(),
        prop_bool("Omit cursor and keypress HUD overlay."),
    );
    add_json_prop(&mut p);
    obj_schema(p, &["cluster", "node"])
}

fn schema_cluster_remove() -> Value {
    let mut p = Map::new();
    p.insert(
        "clusters".into(),
        prop_str_arr("Cluster run ids, prefixes, names, or @N to remove."),
    );
    obj_schema(p, &["clusters"])
}

fn schema_cluster_inspect_start() -> Value {
    let mut p = Map::new();
    p.insert(
        "cluster".into(),
        prop_str("Cluster run id, prefix, name, or @N."),
    );
    p.insert(
        "at_ms".into(),
        prop_int("Virtual timestamp (ms) at which to open the read-only fork (default 0)."),
    );
    p.insert(
        "forwards".into(),
        prop_str_arr(
            "Port forward specs: 'node:guest_port[=host_port]' or 'host_port:node:guest_port'.",
        ),
    );
    p.insert(
        "bind".into(),
        prop_str("Host IP address to bind listeners on (default '127.0.0.1')."),
    );
    p.insert(
        "startup_timeout_seconds".into(),
        prop_int_range(
            "Seconds to wait for endpoints to bind (1 to 86400, default 60).",
            1,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    obj_schema(p, &["cluster", "forwards"])
}

fn schema_cluster_serve_start() -> Value {
    let mut p = Map::new();
    p.insert(
        "socket".into(),
        prop_str("Host Unix domain socket path (mutually exclusive with listen; defaults to ephemeral socket)."),
    );
    p.insert(
        "listen".into(),
        prop_str("TCP bind address such as '127.0.0.1:0' (mutually exclusive with socket)."),
    );
    p.insert(
        "cpu".into(),
        prop_enum("Guest CPU model.", &["v3", "v3-compat", "host"]),
    );
    p.insert(
        "clock".into(),
        prop_enum("Virtual clock source.", &["exits", "branches"]),
    );
    p.insert(
        "startup_timeout_seconds".into(),
        prop_int_range(
            "Seconds to wait for the server ready line (1 to 86400, default 60).",
            1,
            MAX_TIMEOUT_SECONDS,
        ),
    );
    obj_schema(p, &[])
}

fn schema_stop_session(label: &str) -> Value {
    let mut p = Map::new();
    p.insert(
        "session_id".into(),
        prop_str(&format!("The session_id returned by {label}_start.")),
    );
    obj_schema(p, &["session_id"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_multibyte_utf8_stays_text_while_binary_becomes_base64() {
        let cut_utf8 = b"caf\xc3";
        assert_eq!(utf8_or_truncated(cut_utf8, true), Some("caf"));
        assert_eq!(utf8_or_truncated(cut_utf8, false), None);

        let binary = b"\x00\xff\xfehello";
        assert_eq!(utf8_or_truncated(binary, true), None);
    }

    #[test]
    fn gdb_failed_batch_is_reported_as_error() {
        let out = RunOutput {
            exit_code: Some(1),
            signal: None,
            stdout: Vec::new(),
            stdout_total_bytes: 0,
            stdout_truncated: false,
            stderr: "Undefined command: \"bogus\".".into(),
            failure: None,
            written_file: None,
            timed_out: false,
            cancelled: false,
        };
        let res = format_cli_result(&out, OutputMode::Text, ExitPolicy::ZeroOnly);
        assert_eq!(res["isError"], true);
        assert!(
            res["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Undefined command")
        );
    }

    #[test]
    fn timeout_and_max_output_bytes_bounds_are_validated() {
        let huge_timeout = json!({
            "run": "@",
            "step": 0,
            "command": "true",
            "timeout_seconds": u64::MAX
        });
        assert!(
            build_action(
                "shell",
                huge_timeout.as_object().unwrap(),
                Path::new("/tmp")
            )
            .is_err()
        );

        let zero_timeout = json!({
            "run": "@",
            "step": 0,
            "command": "true",
            "timeout_seconds": 0
        });
        assert!(
            build_action(
                "shell",
                zero_timeout.as_object().unwrap(),
                Path::new("/tmp")
            )
            .is_err()
        );

        let huge_output = json!({ "max_output_bytes": HARD_MAX_OUTPUT_BYTES + 1 });
        assert!(build_action("ls", huge_output.as_object().unwrap(), Path::new("/tmp")).is_err());

        let zero_output = json!({ "max_output_bytes": 0 });
        let ToolAction::RunCli { spec, .. } =
            build_action("ls", zero_output.as_object().unwrap(), Path::new("/tmp")).unwrap()
        else {
            panic!("expected RunCli");
        };
        assert_eq!(spec.max_output_bytes, 0);

        // Machine, fork, and cluster timeout / time_budget flags also enforce MAX_TIMEOUT_SECONDS.
        for (tool, args) in [
            (
                "run",
                json!({ "root": "r", "argv": ["true"], "timeout": u64::MAX }),
            ),
            (
                "fork",
                json!({ "run": "@", "step": 0, "timeout": u64::MAX }),
            ),
            (
                "cluster_run",
                json!({ "spec": "c.json", "timeout": u64::MAX }),
            ),
            (
                "cluster_explore",
                json!({ "spec": "c.json", "timeout": u64::MAX }),
            ),
            (
                "cluster_explore",
                json!({ "spec": "c.json", "time_budget": u64::MAX }),
            ),
        ] {
            assert!(
                build_action(tool, args.as_object().unwrap(), Path::new("/tmp")).is_err(),
                "{tool} must reject oversized timeout/time_budget"
            );
        }
    }

    #[test]
    fn explicit_null_optional_arguments_are_rejected() {
        for (tool, args) in [
            ("gc", json!({ "dry_run": null })),
            ("remove", json!({ "runs": ["abc"], "dry_run": null })),
            ("ls", json!({ "limit": null })),
            ("show", json!({ "run": "abc", "json": null })),
        ] {
            assert!(
                build_action(tool, args.as_object().unwrap(), Path::new("/tmp")).is_err(),
                "{tool} must reject explicit null value"
            );
        }
    }

    #[test]
    fn job_status_nonzero_exit_with_zero_max_output_bytes_is_not_error() {
        let out = RunOutput {
            exit_code: Some(1),
            signal: None,
            stdout: Vec::new(),
            stdout_total_bytes: 128,
            stdout_truncated: true,
            stderr: String::new(),
            failure: None,
            written_file: None,
            timed_out: false,
            cancelled: false,
        };
        let res = format_cli_result(&out, OutputMode::Json, ExitPolicy::JobStatus);
        assert_eq!(res["isError"], false, "{res}");
        assert_eq!(res["structuredContent"]["exit_code"], 1);
        assert_eq!(res["structuredContent"]["truncated"], true);
        assert_eq!(res["structuredContent"]["total_bytes"], 128);
    }

    #[test]
    fn export_uses_parent_staged_streaming_for_explicit_and_default_outputs() {
        let workdir = Path::new("/tmp/mcp-export-test");
        let ToolAction::RunCli { spec: explicit, .. } = build_action(
            "export",
            json!({ "run": "abc", "output": "out.rwd" })
                .as_object()
                .unwrap(),
            workdir,
        )
        .unwrap() else {
            panic!("expected RunCli");
        };
        assert!(explicit.args.contains(&"--output=-".to_string()));
        assert!(matches!(
            explicit.output_file,
            Some(OutputTarget::Path(ref p)) if p == &workdir.join("out.rwd")
        ));

        let ToolAction::RunCli {
            spec: default_out, ..
        } = build_action(
            "export",
            json!({ "run": "abc" }).as_object().unwrap(),
            workdir,
        )
        .unwrap()
        else {
            panic!("expected RunCli");
        };
        assert!(default_out.args.contains(&"--output=-".to_string()));
        assert!(matches!(
            default_out.output_file,
            Some(OutputTarget::DefaultRwdInDir(ref d)) if d == workdir
        ));

        assert!(
            build_action(
                "export",
                json!({ "run": "abc", "output": "-" }).as_object().unwrap(),
                workdir,
            )
            .is_err()
        );
    }

    #[test]
    fn cluster_explore_maps_coverage_and_warm_cache_flags() {
        let workdir = Path::new("/tmp/mcp-explore-test");
        let ToolAction::RunCli { spec, .. } = build_action(
            "cluster_explore",
            json!({
                "spec": "cluster.json",
                "edge_buckets": "afl",
                "sancov": "services",
                "no_warm_cache": true
            })
            .as_object()
            .unwrap(),
            workdir,
        )
        .unwrap() else {
            panic!("expected RunCli");
        };
        assert!(spec.args.contains(&"--edge-buckets=afl".to_string()));
        assert!(spec.args.contains(&"--sancov=services".to_string()));
        assert!(spec.args.contains(&"--no-warm-cache".to_string()));

        let ToolAction::RunCli { spec: by_node, .. } = build_action(
            "cluster_explore",
            json!({
                "spec": "cluster.json",
                "sancov_node": ["node-a", "node-b"]
            })
            .as_object()
            .unwrap(),
            workdir,
        )
        .unwrap() else {
            panic!("expected RunCli");
        };
        assert!(by_node.args.contains(&"--sancov-node=node-a".to_string()));
        assert!(by_node.args.contains(&"--sancov-node=node-b".to_string()));

        // `sancov` and `sancov_node` are mutually exclusive.
        assert!(
            build_action(
                "cluster_explore",
                json!({
                    "spec": "cluster.json",
                    "sancov": "services",
                    "sancov_node": ["node-a"]
                })
                .as_object()
                .unwrap(),
                workdir,
            )
            .is_err()
        );

        // Invalid enum values are rejected.
        assert!(
            build_action(
                "cluster_explore",
                json!({ "spec": "cluster.json", "edge_buckets": "bogus" })
                    .as_object()
                    .unwrap(),
                workdir,
            )
            .is_err()
        );
        assert!(
            build_action(
                "cluster_explore",
                json!({ "spec": "cluster.json", "sancov": "bogus" })
                    .as_object()
                    .unwrap(),
                workdir,
            )
            .is_err()
        );
    }
}
