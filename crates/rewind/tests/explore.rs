//! End-to-end integration tests for `rewind cluster explore --record-failure`
//! on real KVM/HVF clusters (Finding #1424).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rewind_core::cluster::ClusterRun;
use rewind_core::explore::ExploreReport;
use rewind_core::{Guest, Home};
use rewind_trace::cluster::{ClusterSpecFile, ClusterVerdict, NetworkSpecFile, NodeSpecFile};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rewind-explore-it-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("creating temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn require_kvm_and_guest() -> Option<Guest> {
    if rewind_vmm::kvm::open().is_err() {
        eprintln!("skipped: /dev/kvm unavailable");
        return None;
    }
    let Ok(guest) = Guest::from_env() else {
        eprintln!("skipped: REWIND_KERNEL / REWIND_INITRD not set");
        return None;
    };
    Some(guest)
}

fn build_cov_probes(root: &Path) {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let sdk = repo().join("sdk/c");
    let status = Command::new(&cc)
        .args(["-static", "-O2", "-o"])
        .arg(root.join("cov_probes"))
        .arg("-I")
        .arg(&sdk)
        .arg(repo().join("crates/rewind-core/tests/guest/cov_probes.c"))
        .status()
        .unwrap_or_else(|e| panic!("running {cc}: {e}"));
    assert!(status.success(), "{cc} failed to build cov_probes: {status}");
}

/// Finding #1424: `rewind cluster explore --record-failure` replays the exact
/// failing lineage from the baseline warm prefix `[0, warm_ms]` through every
/// branch step (including BUGGIFY activation after warm-up) and publishes a
/// recorded run whose verdict matches the explored failure.
#[test]
fn explore_record_failure_replays_post_warmup_buggify_lineage() {
    let Some(_guest) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root-pwbug");
    build_cov_probes(&root.0);
    let home_dir = TempDir::new("home-pwbug");
    let home_path = home_dir.0.join("home");
    fs::create_dir_all(&home_path).expect("create home dir");

    let spec = ClusterSpecFile {
        name: "pwbug-test".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: None,
            latency_us: Some(1_000),
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: None,
            duplicate_ppm: None,
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![NodeSpecFile {
            name: "n1".into(),
            ip: Some("10.0.0.1".into()),
            root: Some(root.0.clone()),
            image: None,
            packages: Vec::new(),
            entrypoint: None,
            cwd: None,
            command: vec!["/cov_probes".into(), "post-warm-buggify".into()],
            env: Vec::new(),
            uid: None,
            gid: None,
            mem_mib: Some(128),
            cores: Some(1),
            clock_skew_ms: 0,
            clock_drift_ppm: 0,
            role: Some("driver".into()),
            zone: None,
            rack: None,
            dc: None,
            display: false,
            display_width: None,
            display_height: None,
            disk_mib: None,
            disk_image: None,
            disk_mount: None,
            nested_kvm: false,
            files: Vec::new(),
            aliases: Vec::new(),
            extra_hosts: Vec::new(),
        }],
    };
    let spec_path = home_dir.0.join("cluster.json");
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).expect("write spec");

    let output = Command::new(env!("CARGO_BIN_EXE_rewind"))
        .env("REWIND_HOME", &home_path)
        .args([
            "cluster",
            "explore",
            spec_path.to_str().unwrap(),
            "--mode",
            "guided",
            "--warm-ms",
            "20",
            "--branches",
            "24",
            "--jobs",
            "1",
            "--seed",
            "7",
            "--clock",
            "exits",
            "--buggify",
            "--record-failure",
            "--json",
        ])
        .output()
        .expect("running rewind cluster explore");
    // `rewind cluster explore` exits 1 when a bug is found while still writing
    // the full `ExploreReport` JSON to stdout.
    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit code 1 on found failure (status={}): stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let report: ExploreReport = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "parsing ExploreReport JSON: {e}\nstdout={}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    let first_failure = report
        .first_failure
        .as_ref()
        .expect("exploration must trigger post-warm-buggify failure");
    assert!(
        first_failure
            .failure_reasons
            .iter()
            .any(|r| r.contains("post-warm-buggify-fail")),
        "unexpected explored failure reasons: {:?}",
        first_failure.failure_reasons
    );
    let recorded_id = report
        .recorded_run_id
        .as_deref()
        .expect("--record-failure must publish matching recorded_run_id");

    let home = Home::at(home_path).expect("open home");
    let run = ClusterRun::open(&home.clusters().join(recorded_id)).expect("open recorded ClusterRun");
    assert_eq!(
        run.manifest.verdict,
        ClusterVerdict::Failed {
            reasons: first_failure.failure_reasons.clone(),
        },
        "recorded run verdict must match the exact explored failure"
    );
}

fn build_syscall_cov_test(root: &Path) {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let status = Command::new(&cc)
        .args(["-static", "-O2", "-o"])
        .arg(root.join("syscall_cov_test"))
        .arg(repo().join("crates/rewind-core/tests/guest/syscall_cov_test.c"))
        .status()
        .unwrap_or_else(|e| panic!("running {cc}: {e}"));
    assert!(
        status.success(),
        "{cc} failed to build syscall_cov_test: {status}"
    );
}

/// An uninstrumented binary (no rewind.h probes, no SanCov) drives guided
/// coverage growth across a 2-node cluster purely via per-node syscall coverage.
#[test]
fn explore_guided_grows_corpus_from_uninstrumented_syscall_coverage() {
    let Some(_guest) = require_kvm_and_guest() else {
        return;
    };
    let root = TempDir::new("root-uninst-sc");
    build_syscall_cov_test(&root.0);
    let home_dir = TempDir::new("home-uninst-sc");
    let home_path = home_dir.0.join("home");
    fs::create_dir_all(&home_path).expect("create home dir");

    let mk_node = |name: &str, ip: &str, role: &str| NodeSpecFile {
        name: name.into(),
        ip: Some(ip.into()),
        root: Some(root.0.clone()),
        image: None,
        packages: Vec::new(),
        entrypoint: None,
        cwd: None,
        command: vec!["/syscall_cov_test".into(), "explore".into()],
        env: Vec::new(),
        uid: None,
        gid: None,
        mem_mib: Some(128),
        cores: Some(1),
        clock_skew_ms: 0,
        clock_drift_ppm: 0,
        role: Some(role.into()),
        zone: None,
        rack: None,
        dc: None,
        display: false,
        display_width: None,
        display_height: None,
        disk_mib: None,
        disk_image: None,
        disk_mount: None,
        nested_kvm: false,
        files: Vec::new(),
        aliases: Vec::new(),
        extra_hosts: Vec::new(),
    };

    let spec = ClusterSpecFile {
        name: "uninst-syscall-explore".into(),
        mem_mib: Some(128),
        cores: Some(1),
        stop_when: Some("all".into()),
        max_virtual_ms: Some(10_000),
        slice_us: None,
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: None,
            latency_us: Some(1_000),
            jitter_ms: None,
            jitter_us: None,
            drop_ppm: None,
            duplicate_ppm: None,
            links: Vec::new(),
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![
            mk_node("n1", "10.0.0.1", "driver"),
            mk_node("n2", "10.0.0.2", "driver"),
        ],
    };
    let spec_path = home_dir.0.join("cluster.json");
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).expect("write spec");

    let output = Command::new(env!("CARGO_BIN_EXE_rewind"))
        .env("REWIND_HOME", &home_path)
        .args([
            "cluster",
            "explore",
            "--mode",
            "guided",
            "--warm-ms",
            "10",
            "--sample-ms",
            "20",
            "--branches",
            "12",
            "--jobs",
            "1",
            "--seed",
            "7",
            "--json",
        ])
        .arg(&spec_path)
        .output()
        .expect("running rewind cluster explore");

    assert!(
        output.status.success(),
        "explore exited {}: stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let report: ExploreReport = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "parsing ExploreReport JSON: {e}\nstdout={}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert!(
        report.probes.is_empty() && report.sancov.sancov_modules == 0,
        "binary must remain completely uninstrumented"
    );
    assert!(
        report.syscall_features > 0,
        "expected syscall coverage features on uninstrumented binary: {report:?}"
    );
    assert!(
        report.corpus_size >= 2,
        "syscall coverage should grow the guided corpus beyond the first run (got {}): {:?}",
        report.corpus_size,
        report.corpus
    );
    let nodes_with_syscalls: std::collections::BTreeSet<u16> = report
        .corpus
        .iter()
        .flat_map(|e| e.new_syscalls.iter().map(|(node, _)| *node))
        .collect();
    assert_eq!(
        nodes_with_syscalls,
        std::collections::BTreeSet::from([0u16, 1u16]),
        "both nodes must contribute distinct node-scoped syscall coverage: {:?}",
        report.corpus
    );

    // Cold-root (`--warm-ms 0`) determinism: the root checkpoint precedes
    // guest PORT_SETUP, yet successive branches on the same worker must keep
    // periodic sampling enabled and produce identical deterministic lineages.
    let run_cold = || {
        let out = Command::new(env!("CARGO_BIN_EXE_rewind"))
            .env("REWIND_HOME", &home_path)
            .args([
                "cluster",
                "explore",
                "--mode",
                "guided",
                "--warm-ms",
                "0",
                "--sample-ms",
                "20",
                "--branches",
                "6",
                "--jobs",
                "1",
                "--seed",
                "7",
                "--json",
            ])
            .arg(&spec_path)
            .output()
            .expect("running cold-root rewind cluster explore");
        assert!(
            out.status.success(),
            "cold-root explore exited {}: stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<ExploreReport>(&out.stdout).expect("parse cold-root ExploreReport")
    };
    let cold_a = run_cold();
    let cold_b = run_cold();
    assert!(
        cold_a.syscall_features > 0 && cold_a.corpus_size >= 2,
        "cold-root explore should discover syscall coverage and grow corpus: {cold_a:?}"
    );
    let cold_corpus_sig = |r: &ExploreReport| {
        r.corpus
            .iter()
            .map(|e| {
                (
                    e.id,
                    e.parent,
                    e.branch,
                    e.new_features,
                    e.new_syscalls.clone(),
                    e.lineage
                        .iter()
                        .map(|s| (s.from_ns, s.seed, s.schedule))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        cold_corpus_sig(&cold_a),
        cold_corpus_sig(&cold_b),
        "cold-root exploration must be deterministic across runs"
    );
    assert!(
        cold_a.corpus.iter().any(|e| {
            e.lineage.len() >= 2
                && e.lineage.last().is_some_and(|s| s.from_ns > 0)
        }),
        "cold-root guided forks should branch at sampled non-zero timestamps: {:?}",
        cold_a.corpus
    );
}
