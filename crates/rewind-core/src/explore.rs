//! Coverage-guided warm cluster exploration over a pool of worker processes.
//!
//! Each worker runs in its own OS process (`rewind cluster _explore-worker`),
//! away from the others' Linux `mmap_lock` and KVM MMU notifier traffic. It
//! boots the cluster once up to `root_until_ns`, takes one in-RAM
//! [`Cluster::checkpoint`] there, and then runs lineages: rewind to the root,
//! and for each [`LineageStep`] run to its virtual time and branch there in
//! place ([`Cluster::branch_in_place`]). A lineage is the whole of a run's
//! reproduction, and running one takes no checkpoint beyond the root's.
//!
//! As a lineage runs, the worker reads the nodes' coverage regions straight
//! from guest memory at every sample, so the host learns which (node, point,
//! bucket) features the run set and when each first appeared, at no cost to
//! the guest. The pool keeps a virgin map of the features all its workers'
//! runs have set, and a corpus of the runs that set new ones:
//!
//! - **Flat**: every run is a branch of the root with a new seed and
//!   schedule, a seed sweep.
//! - **Guided**: after a first wave like flat's, every run forks a corpus
//!   entry at a virtual time along it, chosen near where the entry found its
//!   new features or anywhere after its own fork, with a new seed and
//!   schedule and sometimes BUGGIFY, nemesis or one BUGGIFY site flipped.
//!   Entries holding features few runs reach, and entries picked less, are
//!   picked more. A child joins the corpus only if it reaches something new.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rewind_trace::cluster::ClusterSpecFile;
use rewind_trace::verdict::Verdict;
use rewind_vmm::cluster::{
    BranchConfig, Cluster, ClusterCheckpointId, ClusterConfig, ClusterNodeConfig, ClusterOutcome,
    ClusterStop, NodeRole, StopWhen,
};
use rewind_vmm::coverage::{KIND_BUGGIFY, KIND_MAX, KIND_PROBE, RegionStats, STATE_ACTIVE};
use rewind_vmm::disk::DiskFaultConfig;
use rewind_vmm::net::{ClogMode, FaultKind, LinkOverride, NemesisConfig, NetSwitchConfig};
use rewind_vmm::{ClockSource, CpuModel, DirtyLog};
use serde::{Deserialize, Serialize};

use crate::cluster::{
    ClusterRun, ClusterRunOptions, InMemoryJudgeObserver, PreparedClusterTemplate,
    append_cluster_stop_failure, format_reason, judge_cluster_node_with_assertions,
};
use crate::coverage::{Feature, Point, Virgin, cluster_features};
use crate::home::{Guest, Home};
use crate::run::Keyframes;

const FRAME_MAGIC: [u8; 4] = *b"RWE2";
const WORKER_ACTIVE_ENV: &str = "REWIND_EXPLORE_WORKER_ACTIVE";

/// An immediate cluster fault applied at a [`LineageStep`]'s branch moment.
/// Externally tagged so it round-trips cleanly through both bincode (worker
/// IPC) and JSON (`ExploreReport`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchFault {
    Partition { groups: Vec<Vec<usize>> },
    Heal,
    Pause { node: usize },
    Resume { node: usize },
    ClogNode { node: usize, until_ns: u64 },
    UnclogAll,
    Crash { node: usize },
}

impl BranchFault {
    pub fn to_fault_kind(&self) -> FaultKind {
        match self {
            BranchFault::Partition { groups } => FaultKind::Partition {
                groups: groups.clone(),
            },
            BranchFault::Heal => FaultKind::Heal,
            BranchFault::Pause { node } => FaultKind::Pause { node: *node },
            BranchFault::Resume { node } => FaultKind::Resume { node: *node },
            BranchFault::ClogNode { node, until_ns } => FaultKind::ClogNode {
                node: *node,
                until_ns: *until_ns,
                mode: ClogMode::All,
            },
            BranchFault::UnclogAll => FaultKind::UnclogAll,
            BranchFault::Crash { node } => FaultKind::Crash { node: *node },
        }
    }
}

/// One step of a run's lineage: from cluster virtual time `from_ns` on, the
/// cluster runs under this seed and schedule, with BUGGIFY and the nemesis
/// on or off, these BUGGIFY sites forced, and these immediate faults applied.
/// The first step is at the root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageStep {
    pub from_ns: u64,
    pub seed: u64,
    pub schedule: u64,
    #[serde(default)]
    pub buggify: bool,
    #[serde(default)]
    pub nemesis: bool,
    /// BUGGIFY sites, by name hash, forced on or off. (Every field is
    /// always written: the worker IPC is bincode, which a skipped field
    /// would misalign.)
    #[serde(default)]
    pub force_buggify: Vec<(u64, bool)>,
    /// Structured fault actions applied immediately at `from_ns`.
    #[serde(default)]
    pub faults: Vec<BranchFault>,
}

/// How one run ended.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BranchOutcome {
    /// The last step's seed and schedule.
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
    /// Steps after the first: 0 for a branch of the root.
    pub depth: usize,
    /// The run's whole reproduction, from the root checkpoint.
    pub lineage: Vec<LineageStep>,
    /// (node, point, bucket) features the run set.
    #[serde(default)]
    pub features: usize,
    /// Of those, the ones no earlier run had set.
    #[serde(default)]
    pub new_features: usize,
    /// The corpus entry the run became, if it reached something new.
    #[serde(default)]
    pub corpus_entry: Option<usize>,
    /// Milliseconds into the exploration the run ended.
    #[serde(default)]
    pub at_ms: u64,
    /// Why the run could not be run to its end, if Rewind itself failed
    /// (the guest neither passed nor failed); its lineage reproduces it.
    #[serde(default)]
    pub error: Option<String>,
}

impl BranchOutcome {
    /// A run Rewind failed to make, `error` saying why.
    fn errored(lineage: Vec<LineageStep>, error: String) -> BranchOutcome {
        let last = lineage.last();
        BranchOutcome {
            seed: last.map_or(0, |s| s.seed),
            schedule: last.map_or(0, |s| s.schedule),
            passed: false,
            stop: ClusterStop::Stalled,
            cluster_ns: 0,
            cluster_step: 0,
            wall_ms: 0,
            rewind_us: 0,
            pages_rewritten: 0,
            failure_reasons: vec![format!("rewind: {error}")],
            depth: lineage.len().saturating_sub(1),
            lineage,
            features: 0,
            new_features: 0,
            corpus_entry: None,
            at_ms: 0,
            error: Some(error),
        }
    }

    /// Whether the guest failed the run, as opposed to passing it or Rewind
    /// failing to make it.
    pub fn failed(&self) -> bool {
        !self.passed && self.error.is_none()
    }
}

/// A BUGGIFY site a run drew, as its last step left it, and when it was
/// first seen drawn.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DrawnSite {
    hash: u64,
    active: bool,
    first_ns: u64,
}

/// What a worker reports of one run besides how it ended.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RunCoverage {
    /// Each feature the run set, with the virtual time it was first seen.
    features: Vec<(Feature, u64)>,
    /// Continuous progress probes recorded: `(node, hash, peak_value, at_ns)`.
    max_values: Vec<(u16, u64, u64, u64)>,
    /// Site names by hash.
    names: Vec<(u64, String)>,
    buggify_sites: Vec<DrawnSite>,
    /// The region stats, summed over nodes.
    stats: RegionStats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RunResult {
    outcome: BranchOutcome,
    coverage: RunCoverage,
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
    /// Rewinds to the root and runs `steps`, each a branch (JSON) applied at
    /// its virtual time, reading coverage every `sample_ns`.
    Run {
        steps: Vec<(u64, String)>,
        sample_ns: Option<u64>,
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
    Run(Box<std::result::Result<RunResult, String>>),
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
impl rewind_vmm::cluster::ClusterObserver for NoopObserver {}

/// The features a run has set so far, each with when it was first seen.
#[derive(Clone, Default)]
struct Sampler {
    first_seen: HashMap<Feature, u64>,
    /// BUGGIFY sites by hash, with when each was first seen drawn.
    sites_seen: HashMap<u64, u64>,
}

impl Sampler {
    fn sample(&mut self, cluster: &Cluster) -> Result<()> {
        let now = cluster.cluster_ns();
        let coverage = cluster.coverage()?;
        for f in cluster_features(&coverage) {
            self.first_seen.entry(f).or_insert(now);
        }
        for site in coverage.iter().flatten().flat_map(|c| c.sites.values()) {
            if site.kind & KIND_BUGGIFY != 0 {
                self.sites_seen.entry(site.hash).or_insert(now);
            }
        }
        Ok(())
    }

    /// The run's features, its final buckets, each with the first time
    /// its bucket was reached: for a probe, when the event log says its
    /// count entered the bucket; for an edge, the first sample that saw it.
    fn finish(self, cluster: &Cluster) -> Result<RunCoverage> {
        let now = cluster.cluster_ns();
        let coverage = cluster.coverage()?;
        let crossings: Vec<BTreeMap<(u64, u8), u64>> = coverage
            .iter()
            .map(|c| c.as_ref().map(|c| c.first_crossings()).unwrap_or_default())
            .collect();
        let mut features: Vec<(Feature, u64)> = cluster_features(&coverage)
            .into_iter()
            .map(|f| {
                let sampled = self.first_seen.get(&f).copied().unwrap_or(now);
                let logged = match f.point {
                    Point::Probe(hash) => crossings
                        .get(f.node as usize)
                        .and_then(|c| c.get(&(hash, f.bucket)).copied()),
                    Point::Edge { .. } => None,
                };
                (f, logged.map_or(sampled, |t| t.min(sampled)))
            })
            .collect();
        features.sort_unstable();
        let mut names = BTreeMap::new();
        let mut drawn = BTreeMap::new();
        let mut max_values = Vec::new();
        let mut stats = RegionStats::default();
        for (node, cov) in coverage.iter().enumerate() {
            let Some(cov) = cov else {
                continue;
            };
            for site in cov.sites.values() {
                if site.kind & (KIND_PROBE | KIND_MAX) != 0
                    && let Some(name) = &site.name
                {
                    names.entry(site.hash).or_insert_with(|| name.clone());
                }
                if site.kind & KIND_MAX != 0 && site.state != 0 {
                    max_values.push((node as u16, site.hash, site.hits, site.calls.min(now)));
                }
                if site.kind & KIND_BUGGIFY != 0 {
                    *drawn.entry(site.hash).or_insert(false) |= site.state == STATE_ACTIVE;
                }
            }
            stats.add(&cov.stats);
        }
        Ok(RunCoverage {
            features,
            max_values,
            names: names.into_iter().collect(),
            buggify_sites: drawn
                .into_iter()
                .map(|(hash, active)| DrawnSite {
                    hash,
                    active,
                    first_ns: self.sites_seen.get(&hash).copied().unwrap_or(now),
                })
                .collect(),
            stats,
        })
    }
}

/// Runs `cluster` until `until_ns` (or its end), pausing at every multiple
/// of `sample_ns` to sample its coverage. Pausing changes nothing about the
/// run: a cluster run in pieces is the same run.
fn run_sampled(
    cluster: &mut Cluster,
    observer: &mut InMemoryJudgeObserver,
    sampler: &mut Sampler,
    sample_ns: Option<u64>,
    until_ns: Option<u64>,
    deadline: Option<Instant>,
) -> Result<ClusterOutcome> {
    loop {
        let next_sample = sample_ns.map(|s| (cluster.cluster_ns() / s + 1).saturating_mul(s));
        let target = match (next_sample, until_ns) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let out = cluster.run(observer, target, deadline)?;
        if out.stop != ClusterStop::Paused {
            return Ok(out);
        }
        if sample_ns.is_some() {
            sampler.sample(cluster)?;
        }
        if until_ns.is_some_and(|u| cluster.cluster_ns() >= u) {
            return Ok(out);
        }
    }
}

/// A worker's cluster, warm at its root checkpoint.
struct WarmCluster {
    cluster: Cluster,
    root: ClusterCheckpointId,
    root_ns: u64,
    node_meta: Vec<(String, NodeRole)>,
    stop_when: StopWhen,
    /// Checkpoints at the moments runs forked their parents, the most
    /// recently used last: a run forking a parent where an earlier run on
    /// this worker forked it starts from there instead of replaying the
    /// parent from the root.
    forks: Vec<Fork>,
    /// Whether any guest registered sancov edge counters. Probes log their
    /// own exact crossing times in the coverage region, so when no guest uses
    /// sancov we skip periodic mid-run sampling pauses altogether.
    has_sancov: Option<bool>,
}

/// How many fork moments a worker keeps checkpoints of. Each holds the
/// pages the cluster wrote between the root and the moment.
const KEPT_FORKS: usize = 32;

/// A run's state at the moment its last step forks it: the cluster's, and
/// what the run had seen by then, so a run started from it is the run a
/// replay from the root would be.
struct Fork {
    /// The steps before the fork and its moment, hashed.
    key: u64,
    checkpoint: ClusterCheckpointId,
    observer: InMemoryJudgeObserver,
    sampler: Sampler,
}

/// The key of the state a run reaches when it has run `steps` but the last,
/// and on to the last's moment: two runs with one key are in one state
/// there, the cluster being deterministic.
fn fork_key(steps: &[(u64, String)]) -> Option<u64> {
    let (last, before) = steps.split_last()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&(before, last.0), &mut h);
    Some(std::hash::Hasher::finish(&h))
}

impl WarmCluster {
    fn run(
        &mut self,
        raw_steps: &[(u64, String)],
        sample_ns: Option<u64>,
        wall_timeout_ms: Option<u64>,
    ) -> Result<RunResult> {
        let steps: Vec<(u64, BranchConfig)> = raw_steps
            .iter()
            .map(|(at, json)| Ok((*at, serde_json::from_str(json)?)))
            .collect::<Result<_>>()
            .context("decoding explore branch config")?;
        let key = fork_key(raw_steps).filter(|_| steps.len() > 1);
        let kept = key.and_then(|k| self.forks.iter().position(|f| f.key == k));

        let started = Instant::now();
        let deadline = wall_timeout_ms.map(|ms| started + Duration::from_millis(ms));
        let t_rewind = Instant::now();
        let (stats, mut observer, mut sampler, todo) = match kept {
            Some(i) => {
                // Start where an earlier run forked the same parent, and
                // keep the fork the most recently used.
                let fork = self.forks.remove(i);
                let stats = self.cluster.rewind(fork.checkpoint)?;
                let (observer, sampler) = (fork.observer.clone(), fork.sampler.clone());
                self.forks.push(fork);
                (stats, observer, sampler, &steps[steps.len() - 1..])
            }
            None => (
                self.cluster.rewind(self.root)?,
                InMemoryJudgeObserver::new(self.node_meta.len()),
                Sampler::default(),
                &steps[..],
            ),
        };
        let effective_sample_ns = if self.has_sancov == Some(false) {
            None
        } else {
            sample_ns
        };
        let rewind_us = t_rewind.elapsed().as_micros() as u64;
        let mut outcome = None;
        for (i, (at_ns, branch)) in todo.iter().enumerate() {
            if *at_ns > self.cluster.cluster_ns() {
                let out = run_sampled(
                    &mut self.cluster,
                    &mut observer,
                    &mut sampler,
                    effective_sample_ns,
                    Some(*at_ns),
                    deadline,
                )?;
                if out.stop != ClusterStop::Paused {
                    outcome = Some(out);
                    break;
                }
            }
            if kept.is_none()
                && i + 1 == todo.len()
                && let Some(key) = key
            {
                self.keep_fork(key, &observer, &sampler)?;
            }
            self.cluster.branch_in_place(branch)?;
        }
        let outcome = match outcome {
            Some(o) => o,
            None => run_sampled(
                &mut self.cluster,
                &mut observer,
                &mut sampler,
                effective_sample_ns,
                None,
                deadline,
            )?,
        };
        let wall_ms = started.elapsed().as_millis() as u64;

        let mut failure_reasons = Vec::new();
        for (idx, (name, role)) in self.node_meta.iter().enumerate() {
            let assertions = std::mem::take(&mut observer.failed_assertions[idx]);
            let verdict = judge_cluster_node_with_assertions(
                *role,
                self.stop_when,
                outcome.stop,
                observer.statuses[idx],
                outcome.nodes[idx].crashed,
                assertions,
            );
            if let Verdict::Failed { reasons } = &verdict {
                for r in reasons {
                    failure_reasons.push(format!("node {name}: {}", format_reason(r)));
                }
            }
        }
        append_cluster_stop_failure(outcome.stop, self.stop_when, &mut failure_reasons);
        let coverage = sampler.finish(&self.cluster)?;
        if self.has_sancov.is_none()
            && (coverage.stats.sancov_modules > 0
                || !coverage.features.is_empty()
                || !coverage.max_values.is_empty())
        {
            self.has_sancov = Some(coverage.stats.sancov_modules > 0);
        }
        let (seed, schedule) = steps.last().map_or((0, 0), |(_, b)| (b.seed, b.schedule));
        Ok(RunResult {
            outcome: BranchOutcome {
                seed,
                schedule,
                passed: failure_reasons.is_empty(),
                stop: outcome.stop,
                cluster_ns: outcome.cluster_ns,
                cluster_step: outcome.cluster_step,
                wall_ms,
                rewind_us,
                pages_rewritten: stats.pages_rewritten,
                failure_reasons,
                depth: steps.len().saturating_sub(1),
                lineage: Vec::new(),
                features: coverage.features.len(),
                new_features: 0,
                corpus_entry: None,
                at_ms: 0,
                error: None,
            },
            coverage,
        })
    }
}

impl WarmCluster {
    /// Checkpoints the cluster where it is, the moment a run's last step
    /// forks its parent, under `key`, and lets the least recently used
    /// checkpoint go past [`KEPT_FORKS`].
    fn keep_fork(
        &mut self,
        key: u64,
        observer: &InMemoryJudgeObserver,
        sampler: &Sampler,
    ) -> Result<()> {
        let checkpoint = self.cluster.checkpoint()?;
        self.forks.push(Fork {
            key,
            checkpoint,
            observer: observer.clone(),
            sampler: sampler.clone(),
        });
        if self.forks.len() > KEPT_FORKS {
            let old = self.forks.remove(0);
            self.cluster.release_checkpoint(old.checkpoint)?;
        }
        Ok(())
    }
}

/// Entrypoint for `rewind cluster _explore-worker`: boots one warm sequential
/// cluster, takes an in-RAM root checkpoint at `root_until_ns`, and serves
/// lineage runs over stdin/stdout until `Shutdown` or EOF.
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

    let warm = (|| -> Result<(WarmCluster, u64)> {
        let network: NetSwitchConfig = serde_json::from_str(&network_json)
            .context("decoding explore worker network config")?;
        let config = ClusterConfig {
            nodes,
            network,
            stop_when,
            max_virtual_ns,
            stop_at_step,
            slice_ns,
            // Always sequential inside a worker process, so workers never
            // oversubscribe cores.
            parallel: false,
        };
        let node_meta = config
            .nodes
            .iter()
            .map(|n| (n.name.clone(), n.role))
            .collect();
        let boot_started = Instant::now();
        let mut cluster = Cluster::boot(config, DirtyLog::On)?;
        if root_until_ns > 0 {
            let out = cluster.run(&mut NoopObserver, Some(root_until_ns), None)?;
            if out.stop != ClusterStop::Paused {
                bail!(
                    "the cluster ended ({:?}) at {:.1} ms of virtual time, before the warm root \
                     at {} ms: branches would start after the run; give a smaller --warm-ms",
                    out.stop,
                    out.cluster_ns as f64 / 1e6,
                    root_until_ns / 1_000_000
                );
            }
        }
        let root = cluster.checkpoint()?;
        let root_ns = cluster.cluster_ns();
        Ok((
            WarmCluster {
                cluster,
                root,
                root_ns,
                node_meta,
                stop_when,
                forks: Vec::new(),
                has_sancov: None,
            },
            boot_started.elapsed().as_millis() as u64,
        ))
    })();
    let (mut warm, boot_ms) = match warm {
        Ok(w) => w,
        Err(e) => {
            write_frame(&mut stdout, &ExploreResp::Error(format!("{e:#}")))?;
            return Ok(());
        }
    };
    write_frame(
        &mut stdout,
        &ExploreResp::Ready {
            root_ns: warm.root_ns,
            root_step: warm.cluster.cluster_step(),
            boot_ms,
        },
    )?;

    while let Some(req) = read_frame::<_, ExploreReq>(&mut stdin)? {
        match req {
            ExploreReq::Run {
                steps,
                sample_ns,
                wall_timeout_ms,
            } => {
                let res = warm
                    .run(&steps, sample_ns, wall_timeout_ms)
                    .map_err(|e| format!("{e:#}"));
                write_frame(&mut stdout, &ExploreResp::Run(Box::new(res)))?;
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
    root_ns: u64,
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
        let network_json = serde_json::to_string(&base_config.network)
            .context("encoding explore network config")?;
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
            Some(ExploreResp::Ready {
                boot_ms, root_ns, ..
            }) => Ok(Self {
                child,
                stdin,
                stdout,
                boot_ms,
                root_ns,
            }),
            Some(ExploreResp::Error(e)) => bail!("explore worker init failed: {e}"),
            Some(_) => bail!("unexpected response from explore worker during init"),
            None => bail!("explore worker exited unexpectedly during init"),
        }
    }

    /// Runs a lineage: the outer error is the worker's (it is gone, or
    /// spoke nonsense), the inner one the run's (Rewind failed to make it,
    /// and the worker goes on to the next).
    fn run(
        &mut self,
        steps: &[(u64, BranchConfig)],
        sample_ns: Option<u64>,
        wall_timeout_ms: Option<u64>,
    ) -> Result<std::result::Result<RunResult, String>> {
        let steps = steps
            .iter()
            .map(|(at, b)| Ok((*at, serde_json::to_string(b)?)))
            .collect::<Result<Vec<_>>>()
            .context("encoding explore branch config")?;
        write_frame(
            &mut self.stdin,
            &ExploreReq::Run {
                steps,
                sample_ns,
                wall_timeout_ms,
            },
        )?;
        match read_frame::<_, ExploreResp>(&mut self.stdout)? {
            Some(ExploreResp::Run(res)) => Ok(*res),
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

/// How a search picks its next run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExploreMode {
    /// Every run a branch of the root with a fresh seed and schedule.
    Flat,
    /// Every run after the first wave a fork of a corpus entry.
    Guided,
}

impl ExploreMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ExploreMode::Flat => "flat",
            ExploreMode::Guided => "guided",
        }
    }
}

impl std::str::FromStr for ExploreMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "flat" => Ok(ExploreMode::Flat),
            "guided" => Ok(ExploreMode::Guided),
            other => bail!("unknown explore mode {other:?} (expected `guided` or `flat`)"),
        }
    }
}

/// Settings of one search.
#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub mode: ExploreMode,
    /// The most runs to make.
    pub max_branches: usize,
    /// Stop dispatching runs after this much wall time.
    pub time_budget: Option<Duration>,
    pub base_seed: u64,
    /// The branch every step's settings start from; its `buggify_enabled`
    /// and `nemesis` say whether a step may turn either on.
    pub template: BranchConfig,
    /// How often, in cluster virtual time, a run's coverage is sampled to
    /// learn when it found what it found (guided mode).
    pub sample_ns: Option<u64>,
    pub stop_on_failure: bool,
    /// Per-run wall-clock limit.
    pub wall_timeout: Option<Duration>,
}

/// One point of a search's coverage over time.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrowthPoint {
    pub at_ms: u64,
    pub branches: usize,
    pub features: usize,
    pub points: usize,
    pub corpus: usize,
}

/// A corpus entry as the report shows it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CorpusEntry {
    pub id: usize,
    pub parent: Option<usize>,
    pub lineage: Vec<LineageStep>,
    /// The run it was, by its place among the search's runs.
    pub branch: usize,
    pub found_ms: u64,
    pub new_features: usize,
    /// Probes it was the first run to reach, by name (or `#hash`, for a
    /// probe whose name no run's region held).
    pub new_probes: Vec<String>,
    /// Edges it was the first run to take, as (node, module key, index in
    /// the module's counter section, which is its index in the pc-table).
    pub new_edges: Vec<(u16, u64, u32)>,
    pub picks: u32,
}

/// What a search found.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchResult {
    pub outcomes: Vec<BranchOutcome>,
    pub corpus: Vec<CorpusEntry>,
    pub growth: Vec<GrowthPoint>,
    pub features: usize,
    pub points: usize,
    /// Every probe name a run reported.
    pub probes: Vec<String>,
    /// Peak value reached for each continuous progress probe (`probe_max`).
    #[serde(default)]
    pub max_probes: BTreeMap<String, u64>,
    /// The guests' sanitizer stats, from the run with the most modules.
    pub sancov: RegionStats,
}

struct Entry {
    report: CorpusEntry,
    /// The virtual time its run ended at.
    end_ns: u64,
    /// Earliest virtual time this entry reached each point (across any node),
    /// so children can tell inherited points from organically discovered ones.
    points: HashMap<Point, u64>,
    /// BUGGIFY site hashes that were active in this entry, so half of its
    /// children can preserve the fault conditions that reached it while the
    /// other half redraw cleanly.
    active_buggify: Vec<u64>,
    /// The host time its run took, about what a child of it costs: a child
    /// replays the entry's run to its fork and runs on from there.
    wall_ms: u64,
}

/// Which frontier signal a fork job targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Feature(Feature),
    Max { hash: u64, value: u64 },
}

/// One Pareto-optimal `(value, at_ns)` stepping stone for a `probe_max` site.
struct MaxPoint {
    value: u64,
    entry: usize,
    at_ns: u64,
    node: u16,
    picks: u32,
}

/// Pareto skyline of `(value, at_ns)` for one continuous progress probe
/// (`probe_max`), sorted by strictly increasing `value` and strictly
/// increasing `at_ns`. Earlier points have lower values but more remaining
/// virtual runway, so if the global peak hits a late-run dead end the search
/// falls back to earlier stepping stones automatically.
struct MaxFrontier {
    skyline: Vec<MaxPoint>,
    /// Number of runs that strictly raised `best_value()`.
    improvements: u64,
    /// Number of fresh root runs that strictly raised `best_value()`: a
    /// trivial always-increasing counter improves on most roots, whereas a
    /// genuine progress gradient improves on forks.
    root_improvements: u64,
    /// Number of runs that reached `best_value()`.
    runs_at_best: u64,
}

const MAX_SKYLINE_LEN: usize = 24;

impl MaxFrontier {
    fn best_value(&self) -> u64 {
        self.skyline.last().map_or(0, |p| p.value)
    }

    fn best_picks(&self) -> u32 {
        self.skyline.last().map_or(0, |p| p.picks)
    }

    /// Returns whether `(value, at_ns)` improves the Pareto skyline without
    /// mutating it: `(admits, strict_new_peak)`.
    fn classifies(&self, value: u64, at_ns: u64) -> (bool, bool) {
        let best = self.best_value();
        if value > best {
            return (true, true);
        }
        // Dominated if any existing point has `p.value >= value` and reached
        // it at least as early (within 5% tolerance to ignore jitter).
        let dominated = self
            .skyline
            .iter()
            .any(|p| p.value >= value && p.at_ns <= at_ns.saturating_add(at_ns / 20));
        if dominated {
            return (false, false);
        }
        // Only admit non-peak skyline points when the peak itself is still
        // rare, so noisy or saturated metrics don't bloat the corpus.
        (self.runs_at_best <= 16, false)
    }

    /// Whether jumping from `old_best` to `new_val` is a major milestone
    /// (every step below 16, or at least +25% above 16) that warrants
    /// preempting active bursts and resetting the plateau counter.
    fn is_milestone(old_best: u64, new_val: u64) -> bool {
        new_val > old_best && (old_best < 16 || new_val >= old_best.saturating_add(old_best / 4))
    }

    /// Inserts `(value, entry, at_ns, node)` into the skyline and prunes any
    /// points it dominates (`p.value <= value && p.at_ns >= at_ns`).
    fn insert(&mut self, value: u64, entry: usize, at_ns: u64, node: u16, is_root: bool) {
        let old_best = self.best_value();
        let strict = value > old_best;
        let milestone = Self::is_milestone(old_best, value);
        // Micro-increments past 16 inherit half the previous peak's picks so
        // +1 ticks (40 -> 41 -> 42) cannot loop the Max pool forever.
        let init_picks = if strict && !milestone {
            self.best_picks() / 2
        } else {
            0
        };
        self.skyline
            .retain(|p| !(p.value <= value && p.at_ns >= at_ns));
        self.skyline.push(MaxPoint {
            value,
            entry,
            at_ns,
            node,
            picks: init_picks,
        });
        self.skyline.sort_unstable_by_key(|p| (p.value, p.at_ns));
        if self.skyline.len() > MAX_SKYLINE_LEN {
            // Drop the interior point with the smallest relative value gap to
            // its upper neighbor, always preserving the peak (`last()`).
            if let Some(drop_idx) = (0..self.skyline.len() - 1).min_by_key(|&i| {
                self.skyline[i + 1]
                    .value
                    .saturating_sub(self.skyline[i].value)
            }) {
                self.skyline.remove(drop_idx);
            }
        }
        if strict {
            self.improvements += 1;
            if is_root {
                self.root_improvements += 1;
            }
            self.runs_at_best = 1;
        }
    }

    fn is_trivial_counter(&self, root_runs: u64) -> bool {
        self.root_improvements >= 6 && self.root_improvements * 2 > root_runs
    }

    fn note_pick(&mut self, value: u64) {
        if let Some(p) = self.skyline.iter_mut().find(|p| p.value == value) {
            p.picks += 1;
        } else if let Some(p) = self.skyline.last_mut() {
            p.picks += 1;
        }
    }
}

/// Mutation operators applied when forking a corpus entry at a frontier point.
/// Only operators permitted by the cluster's `NemesisConfig` and BUGGIFY
/// template are active; MOpt-style adaptive weights shift picks toward the
/// operators discovering new coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MutOp {
    Reseed,
    Isolate,
    Heal,
    Pause,
    Clog,
    Crash,
    FlipBuggify,
}

/// A run to make: its lineage and the entry it forks.
struct Job {
    lineage: Vec<LineageStep>,
    parent: Option<usize>,
    /// The frontier target picked to fork at, which the run's news is credited to.
    target: Option<Target>,
    /// The mutation operator that produced this fork.
    op: Option<MutOp>,
}

/// Default fork burst length at one `(parent, at_ns)` fork moment before
/// picking a new frontier point; adaptive energy scales around this for fresh
/// or deep entries. Runs 2..N hit that worker's in-RAM checkpoint at `at_ns`
/// instead of replaying from the root, unless a brand-new point appears and
/// preempts the burst.
const FORK_BURST: usize = 6;

/// Worker-local state for an in-progress fork burst at one `(parent, at_ns)`.
struct Burst {
    parent: usize,
    at_ns: u64,
    focus_node: u16,
    target: Target,
    remaining: usize,
    epoch: u64,
}

/// The state every worker thread shares: the virgin map, the corpus, and
/// what to run next.
struct Search<'a> {
    cfg: &'a SearchConfig,
    root_ns: u64,
    node_count: usize,
    rng: u64,
    salt: u64,
    started: Instant,
    dispatched: usize,
    completed_runs: u64,
    root_runs: u64,
    /// Runs of the first wave, which branch the root.
    first_wave: usize,
    virgin: Virgin,
    corpus: Vec<Entry>,
    /// For each feature, the corpus entry whose run reached it earliest,
    /// and when: where a child forks to try again from it.
    earliest: BTreeMap<Feature, (usize, u64)>,
    /// For each continuous progress probe (`probe_max`), the corpus entry
    /// holding the highest value observed so far.
    max_frontier: BTreeMap<u64, MaxFrontier>,
    /// Organic discovery counts per point (excluding runs whose parent
    /// already reached that point before the fork) and inherited run counts,
    /// giving an empirical discovery probability `organic / eligible` that
    /// focuses the search on genuinely rare frontier states without
    /// penalising a rare milestone for being forked repeatedly.
    organic_point_runs: HashMap<Point, u64>,
    inherited_point_runs: HashMap<Point, u64>,
    feature_runs: HashMap<Feature, u64>,
    /// Incremented whenever any run reaches a point no run had seen before,
    /// so workers preempt older bursts and jump to the new frontier.
    novel_point_epoch: u64,
    /// Runs completed since the last cluster-wide brand-new point was found:
    /// low while climbing a productive frontier (stay focused on forks),
    /// higher during a plateau (mix in more fresh roots to reach new basins).
    runs_since_new_point: u64,
    /// How often each feature was picked to fork at, and how many children
    /// forked from it reached a probe or edge no run had reached before.
    feature_picks: HashMap<Feature, u32>,
    feature_wins: HashMap<Feature, f64>,
    max_wins: HashMap<u64, f64>,
    /// MOpt-style adaptive mutation operator stats (attempts and wins with
    /// periodic sliding-window decay).
    op_attempts: HashMap<MutOp, f64>,
    op_wins: HashMap<MutOp, f64>,
    /// Per-worker LRU of `(parent, at_ns)` checkpoints hot in each worker's
    /// RAM (`KEPT_FORKS` capacity), used to discount replay cost on cache hits.
    worker_cache: Vec<Vec<(usize, u64)>>,
    /// Every BUGGIFY site hash seen on any node across the search.
    known_buggify: BTreeSet<u64>,
    names: BTreeMap<u64, String>,
    outcomes: Vec<BranchOutcome>,
    growth: Vec<GrowthPoint>,
    sancov: RegionStats,
    failed: bool,
}

impl<'a> Search<'a> {
    fn new(
        cfg: &'a SearchConfig,
        root_ns: u64,
        first_wave: usize,
        node_count: usize,
    ) -> Search<'a> {
        Search {
            cfg,
            root_ns,
            node_count,
            rng: cfg.base_seed ^ 0x5257_4755_4944_4544,
            salt: 0,
            started: Instant::now(),
            dispatched: 0,
            completed_runs: 0,
            root_runs: 0,
            first_wave,
            virgin: Virgin::default(),
            corpus: Vec::new(),
            earliest: BTreeMap::new(),
            max_frontier: BTreeMap::new(),
            organic_point_runs: HashMap::new(),
            inherited_point_runs: HashMap::new(),
            feature_runs: HashMap::new(),
            novel_point_epoch: 0,
            runs_since_new_point: 0,
            feature_picks: HashMap::new(),
            feature_wins: HashMap::new(),
            max_wins: HashMap::new(),
            op_attempts: HashMap::new(),
            op_wins: HashMap::new(),
            worker_cache: (0..first_wave.max(1)).map(|_| Vec::new()).collect(),
            known_buggify: BTreeSet::new(),
            names: BTreeMap::new(),
            outcomes: Vec::new(),
            growth: Vec::new(),
            sancov: RegionStats::default(),
            failed: false,
        }
    }

    fn worker_has_cached(&self, wid: usize, parent: usize, at_ns: u64) -> bool {
        self.worker_cache
            .get(wid)
            .is_some_and(|c| c.contains(&(parent, at_ns)))
    }

    fn note_worker_cache(&mut self, wid: usize, parent: usize, at_ns: u64) {
        if self.worker_cache.len() <= wid {
            self.worker_cache.resize_with(wid + 1, Vec::new);
        }
        let cache = &mut self.worker_cache[wid];
        if let Some(pos) = cache.iter().position(|&k| k == (parent, at_ns)) {
            cache.remove(pos);
        }
        cache.push((parent, at_ns));
        if cache.len() > KEPT_FORKS {
            cache.remove(0);
        }
    }

    /// Adaptive fork burst size for `(target, parent)`: fresh or deeper
    /// frontier entries earn more in-RAM forks before switching, while heavily
    /// explored entries shrink so stale frontiers clear quickly.
    fn burst_energy(&self, target: Target, parent: usize, base_burst: usize) -> usize {
        if base_burst <= 1 {
            return base_burst;
        }
        let depth = self.corpus[parent].report.lineage.len().saturating_sub(1);
        let picks = match target {
            Target::Feature(f) => self.feature_picks.get(&f).copied().unwrap_or(0),
            Target::Max { hash, value } => self
                .max_frontier
                .get(&hash)
                .and_then(|mf| mf.skyline.iter().find(|p| p.value == value))
                .map_or(0, |p| p.picks),
        };
        let mut energy = base_burst;
        if picks <= 2 {
            energy += 2;
        } else if picks > 12 {
            energy = energy.saturating_sub(2).max(3);
        }
        if depth >= 2 {
            energy += 2;
        }
        energy.clamp(3, 10)
    }

    fn next_u64(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `lo..=hi`.
    fn uniform(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + self.next_u64() % (hi - lo + 1)
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.next_u64().is_multiple_of(one_in)
    }

    /// A step at `from_ns` with the next seed and schedule, as the flat
    /// sweep numbers them.
    fn fresh_step(&mut self, from_ns: u64) -> LineageStep {
        self.salt += 1;
        LineageStep {
            from_ns,
            seed: self.cfg.base_seed.wrapping_add(self.salt),
            schedule: self.salt,
            buggify: self.cfg.template.buggify_enabled,
            nemesis: self.cfg.template.nemesis.is_some(),
            force_buggify: Vec::new(),
            faults: Vec::new(),
        }
    }

    fn out_of_budget(&self) -> bool {
        self.dispatched >= self.cfg.max_branches
            || (self.failed && self.cfg.stop_on_failure)
            || self
                .cfg
                .time_budget
                .is_some_and(|b| self.started.elapsed() >= b)
    }

    #[cfg(test)]
    fn next_job(&mut self) -> Option<Job> {
        let mut none = None;
        self.next_job_in_burst(0, &mut none, 1)
    }

    /// Returns the next run for worker `wid`, continuing its active fork burst
    /// (so runs 2..N reuse its cached checkpoint at `at_ns`) unless the burst
    /// finished or a brand-new point preempted it.
    fn next_job_in_burst(
        &mut self,
        wid: usize,
        burst: &mut Option<Burst>,
        burst_len: usize,
    ) -> Option<Job> {
        if self.out_of_budget() {
            return None;
        }
        if let Some(b) = burst.as_mut() {
            if b.remaining > 0 && b.epoch == self.novel_point_epoch {
                b.remaining -= 1;
                self.dispatched += 1;
                match b.target {
                    Target::Feature(f) => {
                        *self.feature_picks.entry(f).or_insert(0) += 1;
                    }
                    Target::Max { hash, value } => {
                        if let Some(mf) = self.max_frontier.get_mut(&hash) {
                            mf.note_pick(value);
                        }
                    }
                }
                let (parent, at_ns, focus_node, target) =
                    (b.parent, b.at_ns, b.focus_node, b.target);
                self.corpus[parent].report.picks += 1;
                self.note_worker_cache(wid, parent, at_ns);
                let mut job = self.fork_from(parent, at_ns, focus_node);
                job.target = Some(target);
                return Some(job);
            }
            *burst = None;
        }
        self.dispatched += 1;
        // Adaptive exploration-exploitation: while climbing a productive
        // frontier, spend ~98% of runs forking it; during a coverage plateau,
        // mix in fresh root runs (~25% of runs) to reach new rare basins, then
        // immediately snap back to pure climbing when a new point appears.
        let want_fresh_root = if self.corpus.len() > 1 && burst_len > 1 {
            if self.runs_since_new_point >= 24 {
                !self.chance(3)
            } else if self.runs_since_new_point >= 12 {
                self.chance(2)
            } else {
                self.chance(8)
            }
        } else {
            false
        };
        let fresh_root = self.cfg.mode == ExploreMode::Flat
            || self.dispatched <= self.first_wave
            || self.corpus.is_empty()
            || (self.earliest.is_empty() && self.max_frontier.is_empty())
            || want_fresh_root;
        if fresh_root {
            let step = self.fresh_step(self.root_ns);
            return Some(Job {
                lineage: vec![step],
                parent: None,
                target: None,
                op: None,
            });
        }
        let (target, parent, at, focus_node) = self.pick_target(wid);
        let energy = self.burst_energy(target, parent, burst_len);
        if energy > 1 {
            *burst = Some(Burst {
                parent,
                at_ns: at,
                focus_node,
                target,
                remaining: energy - 1,
                epoch: self.novel_point_epoch,
            });
        }
        self.note_worker_cache(wid, parent, at);
        let mut job = self.fork_from(parent, at, focus_node);
        job.target = Some(target);
        Some(job)
    }

    /// Picks a frontier target to fork at for worker `wid`: either a
    /// continuous max-probe frontier (`Target::Max`) or a discrete probe/edge
    /// feature (`Target::Feature`), returning `(target, entry, at_ns,
    /// focus_node)`.
    ///
    /// Entries whose checkpoint at `(entry, t)` is already hot in worker
    /// `wid`'s RAM cache have their cost discounted to the tail fraction
    /// `(end_ns - t) / (end_ns - root_ns)`, naturally raising checkpoint cache
    /// reuse across bursts.
    fn pick_target(&mut self, wid: usize) -> (Target, usize, u64, u16) {
        let root_ns = self.root_ns;
        let full_ms = |e: &Entry| -> f64 {
            let w = e.wall_ms.max(1) as f64;
            if e.report.parent.is_none() {
                return w;
            }
            let from = e.report.lineage.last().map_or(0, |s| s.from_ns);
            let span = e.end_ns.saturating_sub(root_ns).max(1) as f64;
            let rem = e.end_ns.saturating_sub(from).max(1) as f64;
            // Scale a checkpoint-cached tail's wall time up to a full run's
            // equivalent so late-forked entries don't get a 10x bias for
            // having almost no runway left.
            w * (span / rem).min(10.0)
        };
        let mean_ms =
            self.corpus.iter().map(full_ms).sum::<f64>() / self.corpus.len().max(1) as f64;
        let completed = self.completed_runs.max(1);
        let root_runs = self.root_runs.max(1);
        let has_features = !self.earliest.is_empty();
        let has_max = !self.max_frontier.is_empty();
        let has_fresh_max = self.max_frontier.values().any(|mf| {
            !mf.is_trivial_counter(root_runs)
                && mf.best_picks() < 8
                && mf.runs_at_best * 4 <= completed.max(4)
        });
        let has_rare_feature = self.earliest.keys().any(|f| {
            let organic = self.organic_point_runs.get(&f.point).copied().unwrap_or(1);
            organic * 4 <= completed.max(4)
        });
        let pick_max = match (has_features, has_max) {
            (false, true) => true,
            (true, true) => match (has_fresh_max, has_rare_feature) {
                (true, false) => !self.chance(4),
                (true, true) => self.chance(8),
                (false, true) => self.chance(16),
                (false, false) => self.chance(4),
            },
            _ => false,
        };
        if pick_max {
            // Stage 1: pick which max-probe to climb (one weight per probe so
            // a probe with a larger skyline never outvotes one with fewer
            // entries, and productive probes outpace random noise).
            let probe_weights: Vec<(u64, f64)> = self
                .max_frontier
                .iter()
                .map(|(&hash, mf)| {
                    let noise_factor = if mf.is_trivial_counter(root_runs) {
                        0.05
                    } else {
                        1.0
                    };
                    let rarity = (completed as f64 + 1.0) / (mf.runs_at_best as f64 + 0.5);
                    let wins = self.max_wins.get(&hash).copied().unwrap_or(0.0);
                    let min_picks = mf
                        .skyline
                        .iter()
                        .map(|p| p.picks)
                        .min()
                        .unwrap_or(0) as f64;
                    let decay = (1.0 + min_picks) * (1.0 + min_picks);
                    (
                        hash,
                        rarity * noise_factor * (1.0 + wins) * (1.0 + wins) / decay,
                    )
                })
                .collect();
            let total: f64 = probe_weights.iter().map(|(_, w)| w).sum();
            let mut at = (self.next_u64() as f64 / u64::MAX as f64) * total;
            let mut chosen_hash = probe_weights[probe_weights.len() - 1].0;
            for (h, w) in &probe_weights {
                if at < *w {
                    chosen_hash = *h;
                    break;
                }
                at -= w;
            }
            // Stage 2: pick a Pareto skyline point for `chosen_hash`, favoring
            // high values with ample runway and low picks.
            let mf = &self.max_frontier[&chosen_hash];
            let best = mf.best_value().max(1) as f64;
            let pt_weights: Vec<(usize, f64)> = mf
                .skyline
                .iter()
                .enumerate()
                .map(|(idx, pt)| {
                    let progress = ((pt.value as f64 + 1.0) / (best + 1.0)).powi(2);
                    let entry = &self.corpus[pt.entry];
                    let base = full_ms(entry);
                    let expected = if self.worker_has_cached(wid, pt.entry, pt.at_ns) {
                        let span = entry.end_ns.saturating_sub(root_ns).max(1) as f64;
                        let tail = entry.end_ns.saturating_sub(pt.at_ns).max(1) as f64;
                        base * (tail / span).clamp(0.15, 1.0)
                    } else {
                        base
                    };
                    let cost = (expected / mean_ms).clamp(0.1, 10.0);
                    let span = entry.end_ns.saturating_sub(root_ns).max(1) as f64;
                    let runway =
                        (entry.end_ns.saturating_sub(pt.at_ns) as f64 / span).clamp(0.05, 1.0);
                    let picks = f64::from(pt.picks);
                    let decay = (1.0 + picks) * (1.0 + picks);
                    (idx, progress * runway / decay / cost)
                })
                .collect();
            let pt_total: f64 = pt_weights.iter().map(|(_, w)| w).sum();
            let mut pt_at = (self.next_u64() as f64 / u64::MAX as f64) * pt_total;
            let mut chosen_idx = pt_weights[pt_weights.len() - 1].0;
            for (idx, w) in &pt_weights {
                if pt_at < *w {
                    chosen_idx = *idx;
                    break;
                }
                pt_at -= w;
            }
            let (entry, t, value, focus_node) = {
                let mf = self.max_frontier.get_mut(&chosen_hash).expect("chosen max");
                let pt = &mut mf.skyline[chosen_idx];
                pt.picks += 1;
                (pt.entry, pt.at_ns, pt.value, pt.node)
            };
            self.corpus[entry].report.picks += 1;
            let end = self.corpus[entry].end_ns.max(t);
            let at = if self.chance(4) {
                self.uniform(t, t + (end - t) / 2)
            } else {
                t
            };
            return (
                Target::Max {
                    hash: chosen_hash,
                    value,
                },
                entry,
                at,
                focus_node,
            );
        }
        let mut lowest: HashMap<(u16, Point), u8> = HashMap::new();
        let mut has_probes = false;
        let mut has_edges = false;
        for f in self.earliest.keys() {
            let b = lowest.entry((f.node, f.point)).or_insert(f.bucket);
            *b = (*b).min(f.bucket);
            match f.point {
                Point::Probe(_) => has_probes = true,
                Point::Edge { .. } => has_edges = true,
            }
        }
        let want_edge = match (has_probes, has_edges) {
            (true, true) => self.chance(4),
            (false, true) => true,
            _ => false,
        };
        let mut point_picks: HashMap<Point, u32> = HashMap::new();
        for (f, &p) in &self.feature_picks {
            *point_picks.entry(f.point).or_insert(0) += p;
        }
        let weights: Vec<(Feature, f64)> = self
            .earliest
            .keys()
            .filter(|f| matches!(f.point, Point::Edge { .. }) == want_edge)
            .map(|f| {
                let is_first = lowest[&(f.node, f.point)] == f.bucket;
                let (first, rarity) = if is_first {
                    let inherited = self
                        .inherited_point_runs
                        .get(&f.point)
                        .copied()
                        .unwrap_or(0);
                    let organic = self.organic_point_runs.get(&f.point).copied().unwrap_or(1);
                    let eligible = completed.saturating_sub(inherited).max(organic);
                    let p_hat = (organic as f64 + 0.5) / (eligible as f64 + 1.0);
                    (1.0, 1.0 / p_hat)
                } else {
                    let hits = self.feature_runs.get(f).copied().unwrap_or(1).max(1) as f64;
                    let p_hat = (hits + 0.5) / (completed as f64 + 1.0);
                    (0.01, (1.0 / p_hat).sqrt())
                };
                // Collapse picks across symmetric nodes and buckets of the
                // same point so a dead-end probe across 3 replicas doesn't
                // receive 3x+ the bursts before decaying.
                let picks = f64::from(point_picks.get(&f.point).copied().unwrap_or(0));
                let wins = self.feature_wins.get(f).copied().unwrap_or(0.0);
                let (entry_idx, t) = self.earliest[f];
                let entry = &self.corpus[entry_idx];
                let base = full_ms(entry);
                let expected = if self.worker_has_cached(wid, entry_idx, t) {
                    let span = entry.end_ns.saturating_sub(root_ns).max(1) as f64;
                    let tail = entry.end_ns.saturating_sub(t).max(1) as f64;
                    base * (tail / span).clamp(0.15, 1.0)
                } else {
                    base
                };
                let cost = (expected / mean_ms).clamp(0.1, 10.0);
                let span = entry.end_ns.saturating_sub(self.root_ns).max(1) as f64;
                let runway = (entry.end_ns.saturating_sub(t) as f64 / span).clamp(0.05, 1.0);
                let decay = (1.0 + picks) * (1.0 + picks);
                (*f, first * rarity * runway * (1.0 + wins) / decay / cost)
            })
            .collect();
        let total: f64 = weights.iter().map(|(_, w)| w).sum();
        let mut at = (self.next_u64() as f64 / u64::MAX as f64) * total;
        let mut chosen = weights[weights.len() - 1].0;
        for (f, w) in &weights {
            if at < *w {
                chosen = *f;
                break;
            }
            at -= w;
        }
        *self.feature_picks.entry(chosen).or_insert(0) += 1;
        let (entry, t) = self.earliest[&chosen];
        self.corpus[entry].report.picks += 1;
        let end = self.corpus[entry].end_ns.max(t);
        let at = if self.chance(4) {
            self.uniform(t, t + (end - t) / 2)
        } else {
            t
        };
        (Target::Feature(chosen), entry, at, chosen.node)
    }

    /// Eligible mutation operators permitted by this search's fault model.
    fn enabled_ops(&self, nemesis_on: bool, buggify_on: bool) -> Vec<MutOp> {
        let mut ops = vec![MutOp::Reseed];
        if nemesis_on
            && let Some(nem) = &self.cfg.template.nemesis
            && !nem.eligible_nodes.is_empty()
        {
            if nem.partition_prob_ppm > 0 && nem.eligible_nodes.len() >= 2 {
                ops.push(MutOp::Isolate);
            }
            if nem.heal_prob_ppm > 0 || nem.pause_prob_ppm > 0 || nem.clog_prob_ppm > 0 {
                ops.push(MutOp::Heal);
            }
            if nem.pause_prob_ppm > 0 {
                ops.push(MutOp::Pause);
            }
            if nem.clog_prob_ppm > 0 {
                ops.push(MutOp::Clog);
            }
            if nem.crash_prob_ppm > 0 && nem.max_crashed > 0 {
                ops.push(MutOp::Crash);
            }
        }
        if buggify_on && !self.known_buggify.is_empty() {
            ops.push(MutOp::FlipBuggify);
        }
        ops
    }

    /// MOpt-style adaptive operator choice: samples among enabled operators by
    /// their smoothed recent win rate, keeping a floor on `Reseed` and every
    /// enabled fault operator so no phase transition is ever starved.
    fn pick_mut_op(&mut self, nemesis_on: bool, buggify_on: bool) -> MutOp {
        let ops = self.enabled_ops(nemesis_on, buggify_on);
        if ops.len() == 1 {
            return ops[0];
        }
        let weights: Vec<(MutOp, f64)> = ops
            .into_iter()
            .map(|op| {
                let attempts = self.op_attempts.get(&op).copied().unwrap_or(0.0);
                let wins = self.op_wins.get(&op).copied().unwrap_or(0.0);
                let rate = (wins + 1.0) / (attempts + 4.0);
                let floor = if op == MutOp::Reseed { 0.30 } else { 0.05 };
                (op, rate.max(floor))
            })
            .collect();
        let total: f64 = weights.iter().map(|(_, w)| w).sum();
        let mut at = (self.next_u64() as f64 / u64::MAX as f64) * total;
        let mut chosen = weights[weights.len() - 1].0;
        for (op, w) in &weights {
            if at < *w {
                chosen = *op;
                break;
            }
            at -= w;
        }
        chosen
    }

    /// Picks a target eligible node for a fault mutation, half the time
    /// targeting `focus_node` (if eligible) and half the time targeting a
    /// different eligible peer (so e.g. isolating the current leader lets the
    /// focus follower win election).
    fn pick_fault_victim(&mut self, eligible: &[usize], focus_node: u16) -> usize {
        let focus = focus_node as usize;
        let focus_eligible = eligible.contains(&focus);
        if focus_eligible && (eligible.len() == 1 || self.chance(2)) {
            return focus;
        }
        if focus_eligible && eligible.len() > 1 {
            let idx = (self.next_u64() % (eligible.len() - 1) as u64) as usize;
            return eligible
                .iter()
                .copied()
                .filter(|&n| n != focus)
                .nth(idx)
                .unwrap_or(eligible[0]);
        }
        eligible[(self.next_u64() % eligible.len() as u64) as usize]
    }

    /// A child of entry `parent` forked at virtual time `at`, with a fresh
    /// seed and schedule (resetting drawn BUGGIFY sites) plus an MOpt-selected
    /// mutation operator: pure reseed, BUGGIFY site toggle, or a structured
    /// cluster fault permitted by the spec's `NemesisConfig`.
    fn fork_from(&mut self, parent: usize, at: u64, focus_node: u16) -> Job {
        let mut lineage = self.corpus[parent].report.lineage.clone();
        let last = lineage
            .last()
            .cloned()
            .expect("a corpus entry has a lineage");
        if at <= last.from_ns {
            // A sibling: the parent's last step again, reseeded.
            lineage.pop();
        }
        let step_at = at.max(last.from_ns);
        let mut step = self.fresh_step(step_at);
        step.buggify = self.cfg.template.buggify_enabled;
        step.nemesis = last.nemesis;
        if self.cfg.template.buggify_enabled && self.chance(10) {
            step.buggify = false;
        }
        if self.cfg.template.nemesis.is_some() && !step.nemesis && self.chance(4) {
            step.nemesis = true;
        }
        let op = self.pick_mut_op(step.nemesis, step.buggify);
        if step.buggify {
            let active = self.corpus[parent].active_buggify.clone();
            if op == MutOp::FlipBuggify {
                // Force one known site explicitly on or off (preferring to
                // flip an active site off or an inactive known site on).
                if !active.is_empty() && self.chance(2) {
                    let h = active[(self.next_u64() % active.len() as u64) as usize];
                    step.force_buggify.push((h, false));
                } else if !self.known_buggify.is_empty() {
                    let idx = (self.next_u64() % self.known_buggify.len() as u64) as usize;
                    if let Some(&h) = self.known_buggify.iter().nth(idx) {
                        step.force_buggify.push((h, true));
                    }
                }
            } else if !active.is_empty() && self.chance(2) {
                // Keep at most two active sites from the parent so a fault
                // chain can continue without ratcheting every site permanently
                // on across deeper lineages.
                let keep = active.len().min(2);
                let start = (self.next_u64() % active.len() as u64) as usize;
                for i in 0..keep {
                    step.force_buggify
                        .push((active[(start + i) % active.len()], true));
                }
            } else if !self.known_buggify.is_empty() && self.chance(4) {
                let idx = (self.next_u64() % self.known_buggify.len() as u64) as usize;
                if let Some(&hash) = self.known_buggify.iter().nth(idx) {
                    step.force_buggify.push((hash, true));
                }
            }
        }
        if step.nemesis
            && let Some(nem) = self.cfg.template.nemesis.clone()
        {
            let eligible = &nem.eligible_nodes;
            let total_nodes = self
                .node_count
                .max(eligible.iter().copied().max().map_or(0, |m| m + 1));
            match op {
                MutOp::Isolate if eligible.len() >= 2 => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    let non_eligible: Vec<usize> = (0..total_nodes)
                        .filter(|n| !eligible.contains(n))
                        .collect();
                    // Half the time isolate `victim` from everyone; half the
                    // time keep non-eligible nodes (e.g. clients) on `victim`'s
                    // side of the partition so clients can hit a stale leader.
                    let (g1, g2) = if !non_eligible.is_empty() && self.chance(2) {
                        let mut with_clients = vec![victim];
                        with_clients.extend(non_eligible);
                        let peers: Vec<usize> =
                            eligible.iter().copied().filter(|&n| n != victim).collect();
                        (with_clients, peers)
                    } else {
                        let others: Vec<usize> =
                            (0..total_nodes).filter(|&n| n != victim).collect();
                        (vec![victim], others)
                    };
                    step.faults
                        .push(BranchFault::Partition { groups: vec![g1, g2] });
                }
                MutOp::Heal => {
                    step.faults.push(BranchFault::Heal);
                    if nem.clog_prob_ppm > 0 {
                        step.faults.push(BranchFault::UnclogAll);
                    }
                    if nem.pause_prob_ppm > 0 {
                        for &n in eligible {
                            step.faults.push(BranchFault::Resume { node: n });
                        }
                    }
                }
                MutOp::Pause if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    // Resume any other paused eligible node first so we stay
                    // within `max_crashed`.
                    for &n in eligible {
                        if n != victim {
                            step.faults.push(BranchFault::Resume { node: n });
                        }
                    }
                    step.faults.push(BranchFault::Pause { node: victim });
                }
                MutOp::Clog if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    let ticks = 1 + (self.next_u64() % 4);
                    let until_ns = step_at.saturating_add(nem.tick_ns.max(1).saturating_mul(ticks));
                    step.faults.push(BranchFault::ClogNode {
                        node: victim,
                        until_ns,
                    });
                }
                MutOp::Crash if !eligible.is_empty() => {
                    let victim = self.pick_fault_victim(eligible, focus_node);
                    step.faults.push(BranchFault::Crash { node: victim });
                }
                _ => {}
            }
        }
        lineage.push(step);
        Job {
            lineage,
            parent: Some(parent),
            target: None,
            op: Some(op),
        }
    }

    /// The branch a step runs under.
    fn branch(&self, step: &LineageStep) -> BranchConfig {
        let mut b = self.cfg.template.clone();
        b.seed = step.seed;
        b.schedule = step.schedule;
        b.buggify_enabled = step.buggify;
        if !step.nemesis {
            b.nemesis = None;
        }
        b.force_buggify = step.force_buggify.clone();
        b.faults = step.faults.iter().map(BranchFault::to_fault_kind).collect();
        b
    }

    fn steps(&self, lineage: &[LineageStep]) -> Vec<(u64, BranchConfig)> {
        lineage
            .iter()
            .map(|s| (s.from_ns, self.branch(s)))
            .collect()
    }

    /// Takes a finished run in: its features into the virgin map, and the
    /// run into the corpus if it set any new one or reached a rare feature
    /// meaningfully earlier.
    fn take(&mut self, job: Job, result: RunResult) -> BranchOutcome {
        let RunResult {
            mut outcome,
            coverage,
        } = result;
        let at_ms = self.started.elapsed().as_millis() as u64;
        let branch = self.outcomes.len();
        let is_root = job.parent.is_none();
        self.completed_runs += 1;
        if is_root {
            self.root_runs += 1;
        }
        let fork_at = job.lineage.last().map_or(0, |s| s.from_ns);
        if let Some(p) = job.parent {
            for (&pt, &pt_ns) in &self.corpus[p].points {
                if pt_ns <= fork_at {
                    *self.inherited_point_runs.entry(pt).or_insert(0) += 1;
                }
            }
        }
        let mut organic_points = BTreeSet::new();
        let mut run_points: HashMap<Point, u64> = HashMap::new();
        for &(f, t) in &coverage.features {
            *self.feature_runs.entry(f).or_insert(0) += 1;
            let entry_t = run_points.entry(f.point).or_insert(t);
            *entry_t = (*entry_t).min(t);
            let inherited = job.parent.is_some_and(|p| {
                self.corpus[p]
                    .points
                    .get(&f.point)
                    .is_some_and(|&pt| pt <= fork_at)
            });
            if !inherited {
                organic_points.insert(f.point);
            }
        }
        let mut brand_new_point = false;
        for pt in organic_points {
            let count = self.organic_point_runs.entry(pt).or_insert(0);
            if *count == 0 {
                brand_new_point = true;
            }
            *count += 1;
        }
        // Collapse continuous max-probes across nodes to each probe's peak
        // value and earliest timestamp in this run.
        let mut run_max: BTreeMap<u64, (u64, u64, u16)> = BTreeMap::new();
        for &(node, hash, value, at_ns) in &coverage.max_values {
            run_max
                .entry(hash)
                .and_modify(|cur| {
                    if value > cur.0 || (value == cur.0 && at_ns < cur.1) {
                        *cur = (value, at_ns, node);
                    }
                })
                .or_insert((value, at_ns, node));
        }
        // (hash, value, at_ns, node, strict_improvement, preempt)
        let mut max_updates: Vec<(u64, u64, u64, u16, bool, bool)> = Vec::new();
        let mut new_max_record = false;
        for (hash, (val, at_ns, node)) in run_max {
            match self.max_frontier.get_mut(&hash) {
                None => {
                    max_updates.push((hash, val, at_ns, node, true, true));
                    new_max_record = true;
                }
                Some(mf) => {
                    let old_best = mf.best_value();
                    if val == old_best {
                        mf.runs_at_best += 1;
                    }
                    let (admits, strict) = mf.classifies(val, at_ns);
                    if admits {
                        let trivial = mf.is_trivial_counter(self.root_runs.max(1));
                        let milestone = MaxFrontier::is_milestone(old_best, val);
                        max_updates.push((hash, val, at_ns, node, strict, milestone && !trivial));
                        if strict {
                            new_max_record = true;
                        }
                    }
                }
            }
        }
        if max_updates.iter().any(|u| u.5) {
            brand_new_point = true;
        }
        for site in &coverage.buggify_sites {
            self.known_buggify.insert(site.hash);
        }
        let features: Vec<Feature> = coverage.features.iter().map(|(f, _)| *f).collect();
        for (hash, name) in coverage.names {
            self.names.entry(hash).or_insert(name);
        }
        if coverage.stats.sancov_modules >= self.sancov.sancov_modules {
            self.sancov = coverage.stats;
        }
        let novelty = self.virgin.add(&features);
        if brand_new_point {
            self.novel_point_epoch += 1;
            self.runs_since_new_point = 0;
        } else {
            self.runs_since_new_point += 1;
        }
        outcome.lineage = job.lineage.clone();
        outcome.new_features = novelty.features.len();
        outcome.at_ms = at_ms;
        // Features unseen before, or reached meaningfully earlier (at least
        // 5% sooner) than any previous run.
        let earlier: Vec<(Feature, u64)> = coverage
            .features
            .iter()
            .filter(|&&(f, t)| match self.earliest.get(&f) {
                None => true,
                Some(&(_, best)) => t < best.saturating_sub(best / 20),
            })
            .copied()
            .collect();
        match job.target {
            Some(Target::Feature(f)) => {
                if !novelty.points.is_empty() || new_max_record {
                    *self.feature_wins.entry(f).or_insert(0.0) += 1.0;
                }
            }
            Some(Target::Max { hash, .. }) => {
                let raised_self = max_updates.iter().any(|u| u.0 == hash && u.4);
                if !novelty.points.is_empty() || raised_self {
                    *self.max_wins.entry(hash).or_insert(0.0) += 1.0;
                }
            }
            None => {}
        }
        if let Some(op) = job.op {
            *self.op_attempts.entry(op).or_insert(0.0) += 1.0;
            if !novelty.points.is_empty() || new_max_record {
                *self.op_wins.entry(op).or_insert(0.0) += 1.0;
            }
            if self.completed_runs.is_multiple_of(64) {
                for v in self.op_attempts.values_mut() {
                    *v *= 0.85;
                }
                for v in self.op_wins.values_mut() {
                    *v *= 0.85;
                }
            }
        }
        // Only admit an `only_earlier` run (zero new features) when it
        // meaningfully speeds up reaching a rare point, avoiding corpus bloat
        // from timing jitter on busy probes.
        let rare_earlier = earlier.iter().any(|&(f, _)| {
            self.earliest.contains_key(&f)
                && self.organic_point_runs.get(&f.point).copied().unwrap_or(1) <= 8
        });
        if !novelty.is_empty() || rare_earlier || !max_updates.is_empty() {
            let mut new_probes = BTreeSet::new();
            let mut new_edges = Vec::new();
            for &(node, point) in &novelty.points {
                match point {
                    Point::Probe(hash) => {
                        new_probes.insert(
                            self.names
                                .get(&hash)
                                .cloned()
                                .unwrap_or_else(|| format!("#{hash:016x}")),
                        );
                    }
                    Point::Edge { module, index } => new_edges.push((node, module, index)),
                }
            }
            let id = self.corpus.len();
            outcome.corpus_entry = Some(id);
            for &(f, t) in &earlier {
                self.earliest.insert(f, (id, t));
            }
            for &(hash, val, at_ns, node, _, _) in &max_updates {
                match self.max_frontier.get_mut(&hash) {
                    Some(mf) => mf.insert(val, id, at_ns, node, is_root),
                    None => {
                        self.max_frontier.insert(
                            hash,
                            MaxFrontier {
                                skyline: vec![MaxPoint {
                                    value: val,
                                    entry: id,
                                    at_ns,
                                    node,
                                    picks: 0,
                                }],
                                improvements: 1,
                                root_improvements: u64::from(is_root),
                                runs_at_best: 1,
                            },
                        );
                    }
                }
            }
            let active_buggify: Vec<u64> = coverage
                .buggify_sites
                .iter()
                .filter(|s| s.active)
                .map(|s| s.hash)
                .collect();
            self.corpus.push(Entry {
                report: CorpusEntry {
                    id,
                    parent: job.parent,
                    lineage: job.lineage.clone(),
                    branch,
                    found_ms: at_ms,
                    new_features: novelty.features.len(),
                    new_probes: new_probes.into_iter().collect(),
                    new_edges,
                    picks: 0,
                },
                end_ns: outcome.cluster_ns,
                points: run_points,
                active_buggify,
                wall_ms: outcome.wall_ms,
            });
            self.growth.push(GrowthPoint {
                at_ms,
                branches: branch + 1,
                features: self.virgin.features(),
                points: self.virgin.points(),
                corpus: self.corpus.len(),
            });
        }
        if outcome.failed() {
            self.failed = true;
        }
        self.outcomes.push(outcome.clone());
        outcome
    }

    /// Takes in a run Rewind failed to make: reported with its lineage, it
    /// stops nothing, since the guest neither passed nor failed it.
    fn take_error(&mut self, job: Job, error: String) -> BranchOutcome {
        let mut outcome = BranchOutcome::errored(job.lineage, error);
        outcome.at_ms = self.started.elapsed().as_millis() as u64;
        self.outcomes.push(outcome.clone());
        outcome
    }

    fn finish(self) -> SearchResult {
        let max_probes = self
            .max_frontier
            .iter()
            .map(|(hash, mf)| {
                let name = self
                    .names
                    .get(hash)
                    .cloned()
                    .unwrap_or_else(|| format!("#{hash:016x}"));
                (name, mf.best_value())
            })
            .collect();
        SearchResult {
            outcomes: self.outcomes,
            corpus: self.corpus.into_iter().map(|e| e.report).collect(),
            growth: self.growth,
            features: self.virgin.features(),
            points: self.virgin.points(),
            probes: self
                .names
                .into_values()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            max_probes,
            sancov: self.sancov,
        }
    }
}

/// Pool of warm, isolated OS worker processes that each boot a cluster root
/// once and run lineages from it.
pub struct ExplorePool {
    workers: Vec<WorkerHandle>,
    node_count: usize,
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
        Ok(Self {
            workers: workers?,
            node_count: base_config.nodes.len(),
        })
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

    /// The root checkpoint's cluster virtual time.
    pub fn root_ns(&self) -> u64 {
        self.workers.first().map_or(0, |w| w.root_ns)
    }

    /// Runs `branches`, each a branch of the root, across every worker, and
    /// stops dispatching once one ends with `passed == stop_on_passed`.
    pub fn run_branches(
        &mut self,
        branches: &[BranchConfig],
        wall_timeout: Option<Duration>,
        stop_on_passed: Option<bool>,
        mut on_outcome: impl FnMut(&BranchOutcome),
    ) -> Result<Vec<BranchOutcome>> {
        let root_ns = self.root_ns();
        let next_idx = AtomicUsize::new(0);
        let stop_flag = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Result<BranchOutcome>>();
        let timeout_ms = wall_timeout.map(|d| d.as_millis() as u64);
        let mut outcomes = Vec::with_capacity(branches.len());
        let mut first_err: Option<anyhow::Error> = None;
        std::thread::scope(|s| {
            for worker in &mut self.workers {
                let tx = tx.clone();
                let (next_ref, stop_ref) = (&next_idx, &stop_flag);
                s.spawn(move || {
                    while !stop_ref.load(Ordering::Acquire) {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(b) = branches.get(idx) else {
                            break;
                        };
                        let lineage = vec![LineageStep {
                            from_ns: root_ns,
                            seed: b.seed,
                            schedule: b.schedule,
                            buggify: b.buggify_enabled,
                            nemesis: b.nemesis.is_some(),
                            force_buggify: b.force_buggify.clone(),
                            faults: Vec::new(),
                        }];
                        let res = worker
                            .run(&[(root_ns, b.clone())], None, timeout_ms)
                            .map(|r| match r {
                                Ok(r) => r.outcome,
                                Err(e) => BranchOutcome::errored(lineage, e),
                            });
                        match &res {
                            Ok(o) if stop_on_passed == Some(o.passed) => {
                                stop_ref.store(true, Ordering::Release)
                            }
                            Err(_) => stop_ref.store(true, Ordering::Release),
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
                        first_err.get_or_insert(e);
                        stop_flag.store(true, Ordering::Release);
                    }
                }
            }
        });
        match first_err {
            Some(e) => Err(e),
            None => Ok(outcomes),
        }
    }

    /// Runs a flat or coverage-guided search (see the module's docs) over
    /// every worker, sharing one virgin map and corpus.
    pub fn search(
        &mut self,
        cfg: &SearchConfig,
        mut on_outcome: impl FnMut(&BranchOutcome),
    ) -> Result<SearchResult> {
        let first_wave = self.workers.len();
        let search = Mutex::new(Search::new(
            cfg,
            self.root_ns(),
            first_wave,
            self.node_count,
        ));
        let timeout_ms = cfg.wall_timeout.map(|d| d.as_millis() as u64);
        let sample_ns = match cfg.mode {
            ExploreMode::Guided => cfg.sample_ns,
            ExploreMode::Flat => None,
        };
        let (tx, rx) = mpsc::channel::<Result<BranchOutcome>>();
        let mut first_err: Option<anyhow::Error> = None;
        std::thread::scope(|s| {
            for (wid, worker) in self.workers.iter_mut().enumerate() {
                let tx = tx.clone();
                let search = &search;
                s.spawn(move || {
                    let mut burst: Option<Burst> = None;
                    loop {
                        let (job, steps) = {
                            let mut st = search.lock().expect("explore search lock");
                            let Some(job) = st.next_job_in_burst(wid, &mut burst, FORK_BURST)
                            else {
                                break;
                            };
                            let steps = st.steps(&job.lineage);
                            (job, steps)
                        };
                        let res = worker.run(&steps, sample_ns, timeout_ms).map(|r| {
                            let mut st = search.lock().expect("explore search lock");
                            match r {
                                Ok(r) => st.take(job, r),
                                Err(e) => st.take_error(job, e),
                            }
                        });
                        let failed = res.is_err();
                        if tx.send(res).is_err() || failed {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            for msg in rx {
                match msg {
                    Ok(o) => on_outcome(&o),
                    Err(e) => {
                        let mut st = search.lock().expect("explore search lock");
                        st.failed = true;
                        st.dispatched = usize::MAX;
                        first_err.get_or_insert(e);
                    }
                }
            }
        });
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(search
            .into_inner()
            .map_err(|_| anyhow!("explore search lock poisoned"))?
            .finish())
    }
}

/// High-level options for [`explore_cluster_spec`] (shared by CLI
/// `rewind cluster explore` and gRPC `ClusterService.Explore`).
#[derive(Clone, Debug)]
pub struct ExploreSpecOptions {
    pub mode: ExploreMode,
    pub warm_ms: u64,
    pub branches: usize,
    /// Stop starting runs after this much wall time.
    pub time_budget: Option<Duration>,
    /// Coverage sample interval in cluster virtual time (guided mode).
    pub sample_ms: u64,
    pub seed: u64,
    pub jobs: usize,
    pub epoch: Option<u64>,
    pub cpu: CpuModel,
    pub clock: ClockSource,
    pub mem_mib_override: Option<u64>,
    pub cores_override: Option<u32>,
    pub max_virtual_ms_override: Option<u64>,
    pub nemesis_enabled: bool,
    pub buggify_enabled: bool,
    pub jitter_ns: Option<u64>,
    pub link_overrides: Vec<LinkOverride>,
    pub disk_faults: Option<DiskFaultConfig>,
    pub run_all: bool,
    pub record_failure: bool,
    pub wall_timeout: Option<Duration>,
    /// Guest binaries (host paths) whose `rewind_sites` sections list every
    /// probe they have, so the report can name the ones no run reached.
    pub sites_from: Vec<PathBuf>,
}

/// Structured result returned by [`explore_cluster_spec`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExploreReport {
    pub name: String,
    pub mode: String,
    pub workers: usize,
    pub warm_ms: u64,
    pub boot_ms: f64,
    pub elapsed_ms: u64,
    pub branches_per_sec: f64,
    pub total_branches: usize,
    pub passed: usize,
    pub failed: usize,
    /// (node, point, bucket) features reached, and (node, point) pairs: a
    /// point is a probe or an edge.
    pub features: usize,
    pub points: usize,
    pub corpus_size: usize,
    /// Every probe name a run reported reaching.
    pub probes: Vec<String>,
    /// Peak value reached for each continuous progress probe (`probe_max`).
    #[serde(default)]
    pub max_probes: BTreeMap<String, u64>,
    /// The probes the `sites_from` binaries have that no run reached.
    pub unreached_probes: Vec<String>,
    pub sancov: RegionStats,
    pub avg_rewind_ms: f64,
    pub first_failure: Option<BranchOutcome>,
    /// Milliseconds into the search the first failure ended.
    pub first_failure_ms: Option<u64>,
    /// Runs Rewind failed to make, and the first of them, with its lineage.
    pub errors: usize,
    pub first_error: Option<BranchOutcome>,
    pub recorded_run_id: Option<String>,
    pub growth: Vec<GrowthPoint>,
    pub corpus: Vec<CorpusEntry>,
    pub outcomes: Vec<BranchOutcome>,
}

/// Warm multi-process exploration of a [`ClusterSpecFile`], flat or
/// coverage-guided.
pub fn explore_cluster_spec(
    home: &Home,
    guest: &Guest,
    spec: &ClusterSpecFile,
    spec_dir: &Path,
    spec_source: &str,
    opts: &ExploreSpecOptions,
    on_outcome: impl FnMut(&BranchOutcome),
) -> Result<ExploreReport> {
    let run_opts = ClusterRunOptions {
        seed: opts.seed,
        schedule: 0,
        epoch: opts.epoch,
        cpu: opts.cpu,
        clock: opts.clock,
        mem_mib_override: opts.mem_mib_override,
        cores_override: opts.cores_override,
        max_virtual_ms_override: opts.max_virtual_ms_override,
        nemesis_enabled: false,
        buggify_enabled: false,
        keyframes: Keyframes::Skip,
        echo: false,
        wall_timeout: opts.wall_timeout,
        ..ClusterRunOptions::default()
    };
    let template =
        PreparedClusterTemplate::prepare(home, guest, spec, spec_dir, spec_source, &run_opts)?;
    let root_until_ns = opts.warm_ms.saturating_mul(1_000_000);
    let base_cfg = template.materialize_config(opts.seed, 0, 0..u64::MAX, false, false, false);
    let branch_nemesis: Option<NemesisConfig> = if opts.nemesis_enabled {
        let mut nem_cfg = template.materialize_config(
            opts.seed,
            1,
            0..u64::MAX,
            true,
            opts.buggify_enabled,
            false,
        );
        nem_cfg.network.nemesis.take().or_else(|| {
            let eligible_nodes: Vec<usize> = base_cfg
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.role != NodeRole::Driver)
                .map(|(i, _)| i)
                .collect();
            Some(NemesisConfig {
                tick_ns: 100_000_000,
                partition_prob_ppm: 150_000,
                heal_prob_ppm: 250_000,
                crash_prob_ppm: 100_000,
                restart_prob_ppm: 300_000,
                max_crashed: 1,
                eligible_nodes,
                clog_prob_ppm: 0,
                pause_prob_ppm: 0,
            })
        })
    } else {
        None
    };

    let branch_template = BranchConfig {
        seed: opts.seed,
        schedule: 1,
        fault_window: root_until_ns..u64::MAX,
        jitter_ns: opts.jitter_ns,
        nemesis: branch_nemesis,
        buggify_enabled: opts.buggify_enabled,
        link_overrides: opts.link_overrides.clone(),
        disk_faults: opts.disk_faults,
        force_buggify: Vec::new(),
        faults: Vec::new(),
    };

    let mut known_probes = BTreeSet::new();
    for bin in &opts.sites_from {
        let elf = std::fs::read(bin).with_context(|| format!("reading {}", bin.display()))?;
        let sites = crate::coverage::sites_in_elf(&elf)
            .with_context(|| format!("reading the sites of {}", bin.display()))?;
        known_probes.extend(
            sites
                .into_iter()
                .filter(|(kind, _)| *kind & (KIND_PROBE | KIND_MAX) != 0)
                .map(|(_, name)| name),
        );
    }

    let workers = opts.jobs.max(1).min(opts.branches.max(1));
    let mut pool = ExplorePool::spawn(&base_cfg, root_until_ns, workers)?;
    let boot_ms = pool.avg_boot_ms();

    let cfg = SearchConfig {
        mode: opts.mode,
        max_branches: opts.branches.max(1),
        time_budget: opts.time_budget,
        base_seed: opts.seed,
        template: branch_template,
        sample_ns: (opts.sample_ms > 0).then(|| opts.sample_ms.saturating_mul(1_000_000)),
        stop_on_failure: !opts.run_all,
        wall_timeout: opts.wall_timeout,
    };
    let started = Instant::now();
    let found = pool.search(&cfg, on_outcome)?;
    let elapsed = started.elapsed();
    drop(pool);

    let total_branches = found.outcomes.len();
    let passed = found.outcomes.iter().filter(|o| o.passed).count();
    let errors = found.outcomes.iter().filter(|o| o.error.is_some()).count();
    let avg_rewind_ms = if total_branches > 0 {
        found.outcomes.iter().map(|o| o.rewind_us).sum::<u64>() as f64
            / total_branches as f64
            / 1000.0
    } else {
        0.0
    };
    let branches_per_sec = if elapsed.as_secs_f64() > 0.0 {
        total_branches as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    let first_failure = found.outcomes.iter().find(|o| o.failed()).cloned();
    let first_error = found.outcomes.iter().find(|o| o.error.is_some()).cloned();

    // A recording boots under one seed and schedule with faults from the
    // root on: a run like a branch of the root, not the branch itself, which
    // only its lineage reproduces (under explore's workers). A deeper
    // lineage has no one seed and schedule to give it, so it is only
    // reported.
    let recorded_run_id = match &first_failure {
        Some(fail) if opts.record_failure && fail.lineage.len() == 1 => {
            let mut rec_opts = run_opts.clone();
            rec_opts.seed = fail.seed;
            rec_opts.schedule = fail.schedule;
            rec_opts.nemesis_enabled = opts.nemesis_enabled;
            rec_opts.buggify_enabled = opts.buggify_enabled;
            rec_opts.fault_window_from_ns = root_until_ns;
            rec_opts.keyframes = Keyframes::Take;
            let prep = crate::cluster::prepare_cluster(
                home,
                guest,
                spec,
                spec_dir,
                spec_source,
                &rec_opts,
            )?;
            let run = ClusterRun::record(home, &prep, Keyframes::Take, false, opts.wall_timeout)?;
            Some(run.manifest.id.as_str().to_string())
        }
        _ => None,
    };

    Ok(ExploreReport {
        name: spec.name.clone(),
        mode: opts.mode.as_str().to_string(),
        workers,
        warm_ms: opts.warm_ms,
        boot_ms,
        elapsed_ms: elapsed.as_millis() as u64,
        branches_per_sec,
        total_branches,
        passed,
        failed: total_branches - passed - errors,
        features: found.features,
        points: found.points,
        corpus_size: found.corpus.len(),
        unreached_probes: known_probes
            .into_iter()
            .filter(|p| !found.probes.contains(p))
            .collect(),
        probes: found.probes,
        max_probes: found.max_probes,
        sancov: found.sancov,
        avg_rewind_ms,
        first_failure_ms: first_failure.as_ref().map(|f| f.at_ms),
        first_failure,
        errors,
        first_error,
        recorded_run_id,
        growth: found.growth,
        corpus: found.corpus,
        outcomes: found.outcomes,
    })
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
            "{err}"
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
        .expect("writing a frame");
        let mut slice = buf.as_slice();
        assert!(matches!(
            read_frame::<_, ExploreResp>(&mut slice).expect("reading a frame"),
            Some(ExploreResp::Ready {
                root_ns: 50_000_000,
                root_step: 42,
                boot_ms: 120,
            })
        ));
    }

    /// The worker's results cross the pipe as bincode, which has no field
    /// names: every field must be written, empty or not, for the frame to
    /// read back.
    #[test]
    fn run_results_round_trip_through_the_worker_pipe() {
        let mut errored = BranchOutcome::errored(
            vec![LineageStep {
                from_ns: 5,
                seed: 1,
                schedule: 2,
                buggify: true,
                nemesis: false,
                force_buggify: Vec::new(),
                faults: Vec::new(),
            }],
            "cluster scheduler made no progress".into(),
        );
        errored.at_ms = 7;
        let mut forced = result(&[(feature(3), 9)], 10);
        forced.coverage.max_values.push((0, 77, 42, 8));
        forced.outcome.lineage = vec![LineageStep {
            from_ns: 1,
            seed: 2,
            schedule: 3,
            buggify: true,
            nemesis: true,
            force_buggify: vec![(42, true)],
            faults: vec![
                BranchFault::Partition {
                    groups: vec![vec![0], vec![1, 2]],
                },
                BranchFault::Heal,
                BranchFault::Pause { node: 1 },
            ],
        }];
        for run in [
            RunResult {
                outcome: errored,
                coverage: RunCoverage::default(),
            },
            forced,
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &ExploreResp::Run(Box::new(Ok(run.clone()))))
                .expect("writing a frame");
            let Some(ExploreResp::Run(back)) =
                read_frame::<_, ExploreResp>(&mut buf.as_slice()).expect("reading a frame")
            else {
                panic!("not a run frame");
            };
            let back = (*back).expect("a run");
            assert_eq!(back.outcome.lineage, run.outcome.lineage);
            assert_eq!(back.outcome.error, run.outcome.error);
            assert_eq!(back.coverage.features, run.coverage.features);
            assert_eq!(back.coverage.max_values, run.coverage.max_values);
        }
    }

    fn config(mode: ExploreMode) -> SearchConfig {
        SearchConfig {
            mode,
            max_branches: 100,
            time_budget: None,
            base_seed: 9,
            template: BranchConfig {
                buggify_enabled: true,
                ..BranchConfig::default()
            },
            sample_ns: Some(1_000_000),
            stop_on_failure: true,
            wall_timeout: None,
        }
    }

    fn result(features: &[(Feature, u64)], end_ns: u64) -> RunResult {
        RunResult {
            outcome: BranchOutcome {
                seed: 0,
                schedule: 0,
                passed: true,
                stop: ClusterStop::Completed,
                cluster_ns: end_ns,
                cluster_step: 0,
                wall_ms: 0,
                rewind_us: 0,
                pages_rewritten: 0,
                failure_reasons: Vec::new(),
                depth: 0,
                lineage: Vec::new(),
                features: features.len(),
                new_features: 0,
                corpus_entry: None,
                at_ms: 0,
                error: None,
            },
            coverage: RunCoverage {
                features: features.to_vec(),
                ..RunCoverage::default()
            },
        }
    }

    fn feature(probe: u16) -> Feature {
        Feature {
            node: 0,
            point: Point::Probe(u64::from(probe)),
            bucket: 1,
        }
    }

    /// The first wave branches the root as a flat sweep does; a run joins
    /// the corpus only with a feature no run set, and the next runs fork it
    /// at times along it, after its own fork.
    #[test]
    fn guided_search_keeps_novel_runs_and_forks_them() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 50, 1, 1);
        let first = s.next_job().expect("a first job");
        assert_eq!(first.parent, None);
        assert_eq!(
            first.lineage,
            [LineageStep {
                from_ns: 50,
                seed: 10,
                schedule: 1,
                buggify: true,
                nemesis: false,
                force_buggify: Vec::new(),
                faults: Vec::new(),
            }]
        );
        let out = s.take(first, result(&[(feature(1), 60), (feature(2), 900)], 1_000));
        assert_eq!((out.new_features, out.corpus_entry), (2, Some(0)));

        for _ in 0..20 {
            let job = s.next_job().expect("a job");
            assert_eq!(job.parent, Some(0));
            let last = job.lineage.last().expect("a step");
            // At or after where the parent first found something new.
            assert!((60..=1_000).contains(&last.from_ns), "{last:?}");
            assert_ne!(last.seed, 10);
            let again = s.take(job, result(&[(feature(1), 60)], 1_000));
            assert_eq!(again.corpus_entry, None);
        }
        assert_eq!(s.corpus.len(), 1);
        assert_eq!(s.corpus[0].report.picks, 20);
        assert_eq!(s.earliest[&feature(1)], (0, 60));
        assert_eq!(s.earliest[&feature(2)], (0, 900));
    }

    /// Of two features of the same kind, the one whose entry's run took a
    /// tenth the time is picked about ten times as often.
    #[test]
    fn cheap_entries_are_picked_more() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 0, 1);
        for (probe, wall_ms) in [(1u16, 100u64), (2, 1_000)] {
            let job = s.next_job().expect("a job");
            let mut r = result(&[(feature(probe), 5)], 10);
            r.outcome.wall_ms = wall_ms;
            s.take(job, r);
        }
        let mut picks = [0u32; 2];
        for _ in 0..11_000 {
            picks[s.pick_target(0).1] += 1;
            s.feature_picks.clear();
        }
        assert!(picks[0] > picks[1] * 8, "{picks:?}");
    }

    /// Structured fault mutations stay strictly inside `NemesisConfig`'s
    /// enabled fault types and eligible nodes, and MOpt adaptive weights shift
    /// picks toward the operator discovering new coverage.
    #[test]
    fn fault_mutations_respect_nemesis_and_adapt_weights() {
        let mut cfg = config(ExploreMode::Guided);
        cfg.max_branches = 1_000;
        cfg.template.buggify_enabled = false;
        cfg.template.nemesis = Some(NemesisConfig {
            tick_ns: 50_000_000,
            partition_prob_ppm: 30_000,
            heal_prob_ppm: 450_000,
            crash_prob_ppm: 0,
            restart_prob_ppm: 0,
            max_crashed: 1,
            eligible_nodes: vec![0, 1, 2],
            clog_prob_ppm: 0,
            pause_prob_ppm: 20_000,
        });
        let mut s = Search::new(&cfg, 50, 1, 4);
        let first = s.next_job().expect("root");
        s.take(first, result(&[(feature(1), 100)], 1_000));

        let mut saw_partition = false;
        let mut saw_heal = false;
        let mut saw_pause = false;
        for _ in 0..200 {
            let job = s.next_job().expect("fork");
            let step = job.lineage.last().expect("step");
            for f in &step.faults {
                match f {
                    BranchFault::Partition { groups } => {
                        saw_partition = true;
                        assert_eq!(groups.len(), 2);
                        assert_eq!(groups[0].len() + groups[1].len(), 4);
                    }
                    BranchFault::Heal => saw_heal = true,
                    BranchFault::Pause { node } | BranchFault::Resume { node } => {
                        if matches!(f, BranchFault::Pause { .. }) {
                            saw_pause = true;
                        }
                        assert!([0, 1, 2].contains(node), "protected node {node}");
                    }
                    BranchFault::Crash { .. } => panic!("crash_prob_ppm is 0"),
                    BranchFault::ClogNode { .. } | BranchFault::UnclogAll => {
                        panic!("clog_prob_ppm is 0")
                    }
                }
            }
            // Credit `MutOp::Isolate` with wins to verify MOpt adaptation.
            let r = if job.op == Some(MutOp::Isolate) {
                let id = (s.completed_runs as u16).saturating_add(10);
                result(&[(feature(id), 200)], 1_000)
            } else {
                result(&[(feature(1), 100)], 1_000)
            };
            s.take(job, r);
        }
        assert!(saw_partition && saw_heal && saw_pause);
        // After Isolate consistently wins, MOpt picks Isolate more often than
        // Heal or Pause.
        let mut counts: HashMap<MutOp, usize> = HashMap::new();
        for _ in 0..600 {
            let op = s.pick_mut_op(true, false);
            *counts.entry(op).or_insert(0) += 1;
        }
        assert!(
            counts.get(&MutOp::Isolate).copied().unwrap_or(0)
                > counts.get(&MutOp::Heal).copied().unwrap_or(0) * 2,
            "{counts:?}"
        );
    }

    /// A worker whose RAM cache already holds `(entry, t)` gets a cost
    /// discount for that entry and picks it more often than an identical cold
    /// entry.
    #[test]
    fn worker_affinity_prefers_cached_checkpoints() {
        let cfg = config(ExploreMode::Guided);
        let mut s = Search::new(&cfg, 0, 2, 1);
        for probe in [1u16, 2] {
            let job = s.next_job().expect("root");
            let mut r = result(&[(feature(probe), 800)], 1_000);
            r.outcome.wall_ms = 500;
            s.take(job, r);
        }
        s.note_worker_cache(0, 0, 800);
        let mut w0 = [0u32; 2];
        let mut w1 = [0u32; 2];
        for _ in 0..4_000 {
            w0[s.pick_target(0).1] += 1;
            s.feature_picks.clear();
            w1[s.pick_target(1).1] += 1;
            s.feature_picks.clear();
        }
        assert!(w0[0] > w0[1] * 3, "cached worker 0: {w0:?}");
        assert!(
            (w1[0] as i64 - w1[1] as i64).abs() < 600,
            "cold worker 1 should be balanced: {w1:?}"
        );
    }

    /// A flat sweep numbers seeds and schedules as before, from the root.
    #[test]
    fn flat_search_branches_only_the_root() {
        let cfg = config(ExploreMode::Flat);
        let mut s = Search::new(&cfg, 50, 1, 1);
        for i in 1..=5u64 {
            let job = s.next_job().expect("a job");
            assert_eq!(job.parent, None);
            assert_eq!(
                (
                    job.lineage.len(),
                    job.lineage[0].seed,
                    job.lineage[0].schedule
                ),
                (1, 9 + i, i)
            );
            s.take(job, result(&[(feature(i as u16), 60)], 1_000));
        }
        assert_eq!(s.corpus.len(), 5);
    }

    /// A run Rewind failed to make is reported with its lineage and stops
    /// nothing; the guest's own failure stops the search.
    #[test]
    fn an_errored_run_is_reported_and_the_search_goes_on() {
        let cfg = config(ExploreMode::Flat);
        let mut s = Search::new(&cfg, 0, 1, 1);
        let job = s.next_job().expect("a job");
        let lineage = job.lineage.clone();
        let out = s.take_error(job, "cluster scheduler made no progress".into());
        assert_eq!(out.lineage, lineage);
        assert!(!out.failed());
        assert!(s.next_job().is_some());
    }

    /// The search stops at its run budget and at its first failure.
    #[test]
    fn search_stops_at_budget_and_failure() {
        let mut cfg = config(ExploreMode::Flat);
        cfg.max_branches = 3;
        let mut s = Search::new(&cfg, 0, 1, 1);
        let jobs: Vec<Job> = std::iter::from_fn(|| s.next_job()).collect();
        assert_eq!(jobs.len(), 3);

        let cfg = config(ExploreMode::Flat);
        let mut s = Search::new(&cfg, 0, 1, 1);
        let job = s.next_job().expect("a job");
        let mut failing = result(&[], 10);
        failing.outcome.passed = false;
        s.take(job, failing);
        assert!(s.next_job().is_none());
    }

    /// The probe maze (examples/cluster/probe_maze) as the search sees it,
    /// without VMs, so a search's design can be measured in milliseconds.
    ///
    /// Each round the client asks both replicas; they draw their delays when
    /// the request reaches them, 1 ms after it was sent, from the kernel RNG
    /// the lineage step covering that moment seeded; the reply comes 1 ms
    /// after the delay, the client probes "round", and "streak-k" when
    /// replica 2 has now won k rounds running, sleeps 5 ms and goes on. A
    /// run fails at a streak of `depth`. Coverage is sampled every
    /// `sample_ns`, as `run_sampled` does, and a run costs its virtual time
    /// from the root, as replaying its lineage from the root checkpoint does.
    mod sim {
        use super::*;
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        const MS: u64 = 1_000_000;
        const ROOT_NS: u64 = 5 * MS;
        const ROUNDS: u64 = 40;
        /// How long the cluster runs a node before the next slice.
        const SLICE_NS: u64 = MS / 2;

        fn mix(mut z: u64) -> u64 {
            z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        /// The draw the step covering `t` makes for round `round`.
        fn draw(lineage: &[LineageStep], t: u64, round: u64) -> u64 {
            let step = lineage
                .iter()
                .rev()
                .find(|s| s.from_ns <= t)
                .unwrap_or(&lineage[0]);
            mix(mix(step.seed ^ step.schedule.rotate_left(32)) ^ round)
        }

        struct Maze {
            depth: u64,
            /// Probes that have nothing to do with the streak, as a real
            /// program has: noise probe i is hit in a round with chance
            /// 1 / (2 + i), so its count, and the bucket it lands in,
            /// varies from run to run.
            noise: u64,
            /// When true, report streak progress via a single continuous
            /// `probe_max("streak", streak)` instead of separate discrete
            /// `streak-k` probes, alongside a constant max-probe and a noisy
            /// random max-probe to verify neither distracts the climb.
            use_max_probe: bool,
        }

        impl Maze {
            fn features(counts: &BTreeMap<u64, u64>) -> Vec<Feature> {
                counts
                    .iter()
                    .map(|(&k, &c)| Feature {
                        node: 0,
                        point: Point::Probe(k),
                        bucket: crate::coverage::bucket(c),
                    })
                    .collect()
            }

            fn run(&self, lineage: &[LineageStep]) -> RunResult {
                // Probe 0 is "round", probe k "streak-k". A probe's count
                // entering a bucket is logged with the time the slice it
                // happened in began, as the coverage region's event log
                // has it.
                let mut counts: BTreeMap<u64, u64> = BTreeMap::new();
                let mut first_seen: HashMap<Feature, u64> = HashMap::new();
                let sample = |t: u64| t / SLICE_NS * SLICE_NS;
                let mut hit = |counts: &mut BTreeMap<u64, u64>, k: u64, t: u64| {
                    let c = counts.entry(k).or_insert(0);
                    *c += 1;
                    let f = Feature {
                        node: 0,
                        point: Point::Probe(k),
                        bucket: crate::coverage::bucket(*c),
                    };
                    first_seen.entry(f).or_insert(sample(t));
                };
                let mut t = ROOT_NS;
                let mut streak = 0;
                let mut best_streak = 0u64;
                let mut best_streak_at = ROOT_NS;
                let mut noisy_max = 0u64;
                let mut noisy_max_at = ROOT_NS;
                let mut failed = false;
                for round in 0..ROUNDS {
                    let at_server = t + MS;
                    let d = draw(lineage, at_server, round);
                    let probe_at = at_server + (d >> 1) % (2 * MS) + MS;
                    hit(&mut counts, 0, probe_at);
                    for i in 0..self.noise {
                        if mix(d ^ (i + 1)).is_multiple_of(2 + i) {
                            hit(&mut counts, 1000 + i, probe_at);
                        }
                    }
                    if self.use_max_probe {
                        let rv = mix(d ^ 0xbeef);
                        if rv > noisy_max {
                            noisy_max = rv;
                            noisy_max_at = sample(probe_at);
                        }
                    }
                    if d & 1 == 1 {
                        streak += 1;
                        if self.use_max_probe {
                            if streak > best_streak {
                                best_streak = streak;
                                best_streak_at = sample(probe_at);
                            }
                        } else {
                            hit(&mut counts, streak, probe_at);
                        }
                    } else {
                        streak = 0;
                    }
                    t = probe_at;
                    if streak >= self.depth {
                        failed = true;
                        break;
                    }
                    t += 5 * MS;
                }
                let features: Vec<(Feature, u64)> = Self::features(&counts)
                    .into_iter()
                    .map(|f| (f, first_seen.get(&f).copied().unwrap_or(t)))
                    .collect();
                let mut r = result(&features, t);
                if self.use_max_probe {
                    r.coverage.max_values.push((0, 9001, best_streak, best_streak_at));
                    // Constant saturated max-probe (like ops_completed = 40).
                    r.coverage.max_values.push((0, 9002, ROUNDS, sample(t)));
                    // Random high-entropy noise max-probe.
                    r.coverage.max_values.push((0, 9003, noisy_max, noisy_max_at));
                }
                r.outcome.wall_ms = (t - ROOT_NS) / MS;
                if failed {
                    r.outcome.passed = false;
                    r.outcome.failure_reasons = vec!["streak".into()];
                }
                r
            }
        }

        /// Runs a search on `workers` simulated workers using the same burst
        /// scheduler as `ExplorePool::search`, until the first failure or
        /// `max_runs`: the runs it took and the virtual milliseconds spent.
        fn search(
            maze: &Maze,
            mode: ExploreMode,
            seed: u64,
            max_runs: usize,
        ) -> (Option<usize>, u64) {
            const WORKERS: usize = 4;
            let cfg = SearchConfig {
                mode,
                max_branches: max_runs,
                time_budget: None,
                base_seed: seed,
                template: BranchConfig::default(),
                sample_ns: Some(20 * MS),
                stop_on_failure: true,
                wall_timeout: None,
            };
            let mut s = Search::new(&cfg, ROOT_NS, WORKERS, 1);
            let mut bursts: Vec<Option<Burst>> = (0..WORKERS).map(|_| None).collect();
            // Runs under way: (end_clock, order, worker_id).
            let mut running: BinaryHeap<Reverse<(u64, u64, usize)>> = BinaryHeap::new();
            let mut jobs: HashMap<u64, (Job, RunResult)> = HashMap::new();
            let mut order = 0u64;
            let mut start = |s: &mut Search,
                             bursts: &mut [Option<Burst>],
                             running: &mut BinaryHeap<Reverse<(u64, u64, usize)>>,
                             jobs: &mut HashMap<u64, (Job, RunResult)>,
                             wid: usize,
                             clock: u64| {
                let was_hit = bursts[wid]
                    .as_ref()
                    .is_some_and(|b| b.remaining > 0 && b.epoch == s.novel_point_epoch);
                if let Some(job) = s.next_job_in_burst(wid, &mut bursts[wid], FORK_BURST) {
                    let mut r = maze.run(&job.lineage);
                    if was_hit {
                        let fork_at = job.lineage.last().map_or(ROOT_NS, |st| st.from_ns);
                        r.outcome.wall_ms = r.outcome.cluster_ns.saturating_sub(fork_at) / MS;
                    }
                    order += 1;
                    running.push(Reverse((clock + r.outcome.wall_ms.max(1), order, wid)));
                    jobs.insert(order, (job, r));
                }
            };
            for wid in 0..WORKERS {
                start(&mut s, &mut bursts, &mut running, &mut jobs, wid, 0);
            }
            let mut runs = 0;
            while let Some(Reverse((clock, id, wid))) = running.pop() {
                runs += 1;
                let (job, r) = jobs.remove(&id).expect("a run under way");
                if s.take(job, r).failed() {
                    return (Some(runs), clock);
                }
                start(&mut s, &mut bursts, &mut running, &mut jobs, wid, clock);
            }
            (None, 0)
        }

        /// The runs each of 8 seeds took to fail the maze at `depth`, or
        /// None where it had not in 20,000, sorted.
        fn runs_to_fail(
            depth: u64,
            noise: u64,
            use_max_probe: bool,
            mode: ExploreMode,
        ) -> Vec<Option<usize>> {
            let maze = Maze {
                depth,
                noise,
                use_max_probe,
            };
            let mut runs: Vec<Option<usize>> = (1..=8)
                .map(|seed| search(&maze, mode, seed, 20_000).0)
                .collect();
            runs.sort_unstable_by_key(|r| r.unwrap_or(usize::MAX));
            runs
        }

        /// Guided search climbs the maze a streak level at a time where
        /// flat search needs the whole streak in one run: at depth 16 flat
        /// takes thousands of runs and guided about a hundred, and at
        /// depth 20, where flat would take about 100,000 (one run in
        /// 2^21 / 22), guided takes a few hundred even with 100 noise probes.
        /// `cargo nextest run -E 'test(guided_climbs)' --no-capture` prints
        /// the runs.
        #[test]
        fn guided_climbs_the_maze_flat_cannot() {
            let flat16 = runs_to_fail(16, 0, false, ExploreMode::Flat);
            let guided16 = runs_to_fail(16, 0, false, ExploreMode::Guided);
            let guided20 = runs_to_fail(20, 0, false, ExploreMode::Guided);
            eprintln!("depth 16 flat   {flat16:?}");
            eprintln!("depth 16 guided {guided16:?}");
            eprintln!("depth 20 guided {guided20:?}");
            let noisy20 = runs_to_fail(20, 20, false, ExploreMode::Guided);
            let noisy100 = runs_to_fail(20, 100, false, ExploreMode::Guided);
            eprintln!("depth 20 guided,  20 noise probes {noisy20:?}");
            eprintln!("depth 20 guided, 100 noise probes {noisy100:?}");
            let median = |runs: &[Option<usize>]| runs[runs.len() / 2].expect("most seeds fail it");
            assert!(
                median(&guided16) * 10 < median(&flat16),
                "guided {guided16:?} against flat {flat16:?}"
            );
            assert!(median(&guided20) < 500, "{guided20:?}");
            assert!(median(&noisy100) < 500, "{noisy100:?}");
        }

        /// A single continuous `probe_max("streak", streak)` climbs to depth
        /// 20 with zero per-level discrete probes, even alongside 100 noise
        /// probes, a constant saturated max-probe, and a random noise
        /// max-probe.
        #[test]
        fn guided_climbs_with_single_max_probe() {
            let max20 = runs_to_fail(20, 0, true, ExploreMode::Guided);
            let max20_noisy = runs_to_fail(20, 100, true, ExploreMode::Guided);
            eprintln!("depth 20 max-probe (0 noise)   {max20:?}");
            eprintln!("depth 20 max-probe (100 noise) {max20_noisy:?}");
            let median = |runs: &[Option<usize>]| runs[runs.len() / 2].expect("most seeds fail it");
            assert!(median(&max20) < 600, "{max20:?}");
            assert!(median(&max20_noisy) < 800, "{max20_noisy:?}");
        }
    }
}
