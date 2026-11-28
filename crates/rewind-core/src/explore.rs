//! Multi-process warm cluster exploration pool.
//!
//! Each worker runs in its own OS process (`rewind cluster _explore-worker`),
//! eliminating cross-worker Linux `mmap_lock` and KVM MMU notifier contention.
//! Each worker boots the cluster once up to `root_until_ns`, takes an in-RAM
//! [`Cluster::checkpoint`], and then services a stream of [`BranchConfig`] jobs
//! via fast in-place [`Cluster::rewind_with_branch`] + zero-I/O in-memory
//! judging.

use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rewind_trace::verdict::Verdict;
use rewind_vmm::DirtyLog;
use rewind_vmm::cluster::{
    BranchConfig, Cluster, ClusterConfig, ClusterNodeConfig, ClusterObserver, ClusterStop,
    NodeRole, StopWhen,
};
use rewind_vmm::net::NetSwitchConfig;
use serde::{Deserialize, Serialize};

use crate::cluster::{
    InMemoryJudgeObserver, append_cluster_stop_failure, format_reason,
    judge_cluster_node_with_assertions,
};

const FRAME_MAGIC: [u8; 4] = *b"RWE1";
const WORKER_ACTIVE_ENV: &str = "REWIND_EXPLORE_WORKER_ACTIVE";

/// Result of running one warm-rewound branch inside an exploration worker.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BranchOutcome {
    pub seed: u64,
    pub schedule: u64,
    pub passed: bool,
    pub stop: ClusterStop,
    pub cluster_ns: u64,
    pub cluster_step: u64,
    pub wall_ms: u64,
    pub rewind_us: u64,
    pub pages_rewritten: usize,
    pub failure_reasons: Vec<String>,
}

#[derive(Serialize, Deserialize)]
enum ExploreReq {
    Init {
        nodes: Vec<ClusterNodeConfig>,
        network_json: String,
        stop_when: StopWhen,
        max_virtual_ns: Option<u64>,
        stop_at_step: Option<u64>,
        slice_ns: u64,
        root_until_ns: u64,
    },
    RunBranch {
        branch_json: String,
        wall_timeout_ms: Option<u64>,
    },
    Shutdown,
}

#[derive(Serialize, Deserialize)]
enum ExploreResp {
    Ready {
        root_ns: u64,
        root_step: u64,
        boot_ms: u64,
    },
    Branch(std::result::Result<BranchOutcome, String>),
    Error(String),
}

fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let bytes = bincode::serialize(msg).context("serializing explore worker IPC message")?;
    let len = u32::try_from(bytes.len()).context("explore worker IPC message exceeds 4 GiB")?;
    w.write_all(&FRAME_MAGIC)?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}

fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<Option<T>> {
    let mut hdr = [0u8; 8];
    match r.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("reading explore worker IPC header"),
    }
    if hdr[..4] != FRAME_MAGIC {
        bail!(
            "invalid explore worker IPC magic {:?} (worker binary did not run `cluster _explore-worker`)",
            &hdr[..4]
        );
    }
    let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .context("reading explore worker IPC payload")?;
    let msg = bincode::deserialize(&buf).context("deserializing explore worker IPC message")?;
    Ok(Some(msg))
}

struct NoopObserver;
impl ClusterObserver for NoopObserver {}

/// Entrypoint for `rewind cluster _explore-worker`: boots one warm sequential
/// cluster, takes an in-RAM root checkpoint at `root_until_ns`, and serves
/// branch evaluation requests over stdin/stdout until `Shutdown` or EOF.
pub fn run_explore_worker_stdio() -> Result<()> {
    let mut stdin = BufReader::new(std::io::stdin().lock());
    let mut stdout = BufWriter::new(std::io::stdout().lock());

    let Some(ExploreReq::Init {
        nodes,
        network_json,
        stop_when,
        max_virtual_ns,
        stop_at_step,
        slice_ns,
        root_until_ns,
    }) = read_frame::<_, ExploreReq>(&mut stdin)?
    else {
        return Ok(());
    };

    let network: NetSwitchConfig =
        serde_json::from_str(&network_json).context("decoding explore worker network config")?;
    let base_config = ClusterConfig {
        nodes,
        network,
        stop_when,
        max_virtual_ns,
        stop_at_step,
        slice_ns,
        // Always run sequential inside each dedicated worker process so workers
        // never oversubscribe cores.
        parallel: false,
    };
    let node_meta: Vec<(String, NodeRole)> = base_config
        .nodes
        .iter()
        .map(|n| (n.name.clone(), n.role))
        .collect();

    let boot_started = Instant::now();
    let mut cluster = match Cluster::boot(base_config, DirtyLog::On) {
        Ok(c) => c,
        Err(e) => {
            let _ = write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")));
            return Ok(());
        }
    };
    if root_until_ns > 0 {
        let mut noop = NoopObserver;
        if let Err(e) = cluster.run(&mut noop, Some(root_until_ns), None) {
            let _ = write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")));
            return Ok(());
        }
    }
    let root_cp = match cluster.checkpoint() {
        Ok(cp) => cp,
        Err(e) => {
            let _ = write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")));
            return Ok(());
        }
    };
    let boot_ms = boot_started.elapsed().as_millis() as u64;
    write_frame(
        &mut stdout,
        &ExploreResp::Ready {
            root_ns: cluster.cluster_ns(),
            root_step: cluster.cluster_step(),
            boot_ms,
        },
    )?;

    while let Some(req) = read_frame::<_, ExploreReq>(&mut stdin)? {
        match req {
            ExploreReq::RunBranch {
                branch_json,
                wall_timeout_ms,
            } => {
                let res = (|| -> Result<BranchOutcome> {
                    let branch: BranchConfig = serde_json::from_str(&branch_json)
                        .context("decoding explore branch config")?;
                    let t_rewind = Instant::now();
                    let rstats = cluster.rewind_with_branch(root_cp, &branch)?;
                    let rewind_us = t_rewind.elapsed().as_micros() as u64;

                    let started = Instant::now();
                    let deadline = wall_timeout_ms.map(|ms| started + Duration::from_millis(ms));
                    let mut observer = InMemoryJudgeObserver::new(node_meta.len());
                    let outcome = cluster.run(&mut observer, None, deadline)?;
                    let wall_ms = started.elapsed().as_millis() as u64;

                    let mut failure_reasons = Vec::new();
                    for (idx, (name, role)) in node_meta.iter().enumerate() {
                        let no = &outcome.nodes[idx];
                        let assertions = std::mem::take(&mut observer.failed_assertions[idx]);
                        let node_verdict = judge_cluster_node_with_assertions(
                            *role,
                            stop_when,
                            outcome.stop,
                            observer.statuses[idx],
                            no.crashed,
                            assertions,
                        );
                        if let Verdict::Failed { reasons } = &node_verdict {
                            for r in reasons {
                                failure_reasons.push(format!("node {name}: {}", format_reason(r)));
                            }
                        }
                    }
                    append_cluster_stop_failure(outcome.stop, stop_when, &mut failure_reasons);

                    Ok(BranchOutcome {
                        seed: branch.seed,
                        schedule: branch.schedule,
                        passed: failure_reasons.is_empty(),
                        stop: outcome.stop,
                        cluster_ns: outcome.cluster_ns,
                        cluster_step: outcome.cluster_step,
                        wall_ms,
                        rewind_us,
                        pages_rewritten: rstats.pages_rewritten,
                        failure_reasons,
                    })
                })()
                .map_err(|e| format!("{e:#}"));
                write_frame(&mut stdout, &ExploreResp::Branch(res))?;
            }
            ExploreReq::Shutdown => break,
            ExploreReq::Init { .. } => {
                write_frame(
                    &mut stdout,
                    &ExploreResp::Error("explore worker already initialized".into()),
                )?;
            }
        }
    }
    Ok(())
}

struct WorkerHandle {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    boot_ms: u64,
}

impl WorkerHandle {
    fn spawn_and_init(
        exe: &PathBuf,
        base_config: &ClusterConfig,
        root_until_ns: u64,
        pin_cpu: Option<usize>,
    ) -> Result<Self> {
        if std::env::var_os(WORKER_ACTIVE_ENV).is_some() {
            bail!(
                "refusing to recursively spawn explore worker process: binary ignored \
                 `cluster _explore-worker` (dispatch `rewind_core::explore::run_explore_worker_stdio()` \
                 or set `REWIND_EXPLORE_WORKER_BIN`)"
            );
        }
        if let Some(cpu) = pin_cpu {
            rewind_vmm::affinity::pin_current_thread(cpu);
        }
        let mut child = Command::new(exe)
            .args(["cluster", "_explore-worker"])
            .env(WORKER_ACTIVE_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("spawning explore worker {}", exe.display()))?;
        let mut stdin = BufWriter::new(
            child
                .stdin
                .take()
                .context("capturing explore worker stdin")?,
        );
        let mut stdout = BufReader::new(
            child
                .stdout
                .take()
                .context("capturing explore worker stdout")?,
        );
        let network_json =
            serde_json::to_string(&base_config.network).context("encoding explore network config")?;
        write_frame(
            &mut stdin,
            &ExploreReq::Init {
                nodes: base_config.nodes.clone(),
                network_json,
                stop_when: base_config.stop_when,
                max_virtual_ns: base_config.max_virtual_ns,
                stop_at_step: base_config.stop_at_step,
                slice_ns: base_config.slice_ns,
                root_until_ns,
            },
        )?;
        match read_frame::<_, ExploreResp>(&mut stdout)? {
            Some(ExploreResp::Ready { boot_ms, .. }) => Ok(Self {
                child,
                stdin,
                stdout,
                boot_ms,
            }),
            Some(ExploreResp::Error(e)) => bail!("explore worker init failed: {e}"),
            Some(_) => bail!("unexpected response from explore worker during init"),
            None => bail!("explore worker exited unexpectedly during init"),
        }
    }

    fn run_branch(
        &mut self,
        branch: BranchConfig,
        wall_timeout_ms: Option<u64>,
    ) -> Result<BranchOutcome> {
        let branch_json =
            serde_json::to_string(&branch).context("encoding explore branch config")?;
        write_frame(
            &mut self.stdin,
            &ExploreReq::RunBranch {
                branch_json,
                wall_timeout_ms,
            },
        )?;
        match read_frame::<_, ExploreResp>(&mut self.stdout)? {
            Some(ExploreResp::Branch(Ok(out))) => Ok(out),
            Some(ExploreResp::Branch(Err(e))) => bail!("explore branch failed: {e}"),
            Some(ExploreResp::Error(e)) => bail!("explore worker error: {e}"),
            Some(_) => bail!("unexpected response from explore worker"),
            None => bail!("explore worker exited unexpectedly"),
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = write_frame(&mut self.stdin, &ExploreReq::Shutdown);
        let _ = self.child.wait();
    }
}

/// Pool of warm, isolated OS worker processes that each boot a cluster root
/// once and execute branches via fast in-RAM checkpoint rewind.
pub struct ExplorePool {
    workers: Vec<WorkerHandle>,
}

impl std::fmt::Debug for ExplorePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExplorePool")
            .field("workers", &self.workers.len())
            .finish()
    }
}

impl ExplorePool {
    /// Spawns `worker_count` isolated worker processes (pinned to distinct
    /// allowed host CPUs on Linux) and boots each to `root_until_ns` in
    /// parallel.
    pub fn spawn(
        base_config: &ClusterConfig,
        root_until_ns: u64,
        worker_count: usize,
    ) -> Result<Self> {
        let count = worker_count.max(1);
        let exe = match std::env::var_os("REWIND_EXPLORE_WORKER_BIN") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => std::env::current_exe().context("locating current rewind executable")?,
        };
        let pin_cpus = if count > 1 && rewind_vmm::affinity::pin_enabled() {
            rewind_vmm::affinity::allowed_cpus()
        } else {
            Vec::new()
        };

        let results: Vec<Result<WorkerHandle>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..count)
                .map(|wid| {
                    let exe_ref = &exe;
                    let cpus_ref = &pin_cpus;
                    s.spawn(move || {
                        let pin = (!cpus_ref.is_empty()).then(|| cpus_ref[wid % cpus_ref.len()]);
                        WorkerHandle::spawn_and_init(exe_ref, base_config, root_until_ns, pin)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("explore pool init thread panicked"))
                .collect()
        });
        let workers: Result<Vec<WorkerHandle>> = results.into_iter().collect();
        Ok(Self { workers: workers? })
    }

    /// Number of live warm worker processes in this pool.
    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Average cold-boot-to-root-checkpoint time across workers (ms).
    pub fn avg_boot_ms(&self) -> f64 {
        if self.workers.is_empty() {
            return 0.0;
        }
        self.workers.iter().map(|w| w.boot_ms).sum::<u64>() as f64 / self.workers.len() as f64
    }

    /// Runs `branches` across all warm worker processes via a lock-free work
    /// queue (zero batch barriers). If `stop_on_passed` is `Some(target)`,
    /// stops dispatching new branches as soon as a branch returns
    /// `passed == target`.
    pub fn run_branches(
        &mut self,
        branches: &[BranchConfig],
        wall_timeout: Option<Duration>,
        stop_on_passed: Option<bool>,
        mut on_outcome: impl FnMut(&BranchOutcome),
    ) -> Result<Vec<BranchOutcome>> {
        if branches.is_empty() {
            return Ok(Vec::new());
        }
        let next_idx = AtomicUsize::new(0);
        let stop_flag = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Result<BranchOutcome>>();
        let timeout_ms = wall_timeout.map(|d| d.as_millis() as u64);

        let mut outcomes = Vec::with_capacity(branches.len());
        let mut first_err: Option<anyhow::Error> = None;

        std::thread::scope(|s| {
            let next_ref = &next_idx;
            let stop_ref = &stop_flag;
            for worker in &mut self.workers {
                let tx = tx.clone();
                s.spawn(move || {
                    loop {
                        if stop_ref.load(Ordering::Acquire) {
                            break;
                        }
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= branches.len() {
                            break;
                        }
                        let res = worker.run_branch(branches[idx].clone(), timeout_ms);
                        match &res {
                            Ok(o) if stop_on_passed == Some(o.passed) => {
                                stop_ref.store(true, Ordering::Release);
                            }
                            Err(_) => {
                                stop_ref.store(true, Ordering::Release);
                            }
                            _ => {}
                        }
                        if tx.send(res).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);

            for msg in rx {
                match msg {
                    Ok(o) => {
                        on_outcome(&o);
                        outcomes.push(o);
                    }
                    Err(e) => {
                        first_err.get_or_insert(anyhow!(e));
                        stop_flag.store(true, Ordering::Release);
                    }
                }
            }
        });

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(outcomes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_frame_rejects_non_protocol_stdout() {
        let mut garbage: &[u8] = b"not an explore frame\n";
        let err = read_frame::<_, ExploreResp>(&mut garbage)
            .err()
            .expect("must reject non-protocol stdout");
        assert!(
            err.to_string().contains("invalid explore worker IPC magic"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn write_and_read_frame_roundtrip() {
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &ExploreResp::Ready {
                root_ns: 50_000_000,
                root_step: 42,
                boot_ms: 120,
            },
        )
        .unwrap();
        let mut slice = buf.as_slice();
        match read_frame::<_, ExploreResp>(&mut slice).unwrap() {
            Some(ExploreResp::Ready {
                root_ns: 50_000_000,
                root_step: 42,
                boot_ms: 120,
            }) => {}
            _ => panic!("unexpected explore frame"),
        }
    }
}
