//! End-to-end Go garbage collector (`GOMAXPROCS > 1`) determinism tests.
//!
//! Verifies that Go binaries (both unstripped and `-ldflags="-s -w"` stripped,
//! with concurrent HTTP, mutex/pool contention, explicit `runtime.GC()`, and
//! child `exec.Command` subprocesses) run without hanging under `--cores 4`
//! (`GOMAXPROCS=4`), replay bit-for-bit across every keyframe
//! (`CompareMachine::Every`), and produce identical `trace_hash` across fresh
//! runs.
//!
//! Tests require Linux KVM (`/dev/kvm`), `REWIND_KERNEL`, `REWIND_INITRD`, and
//! `go` on `PATH`. Skipped cleanly otherwise.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rewind_core::Guest;
use rewind_core::cluster::ClusterRunOptions;
use rewind_core::cluster_session::{ClusterSession, LogStream};
use rewind_core::home::Home;
use rewind_core::run::{CompareMachine, Keyframes};
use rewind_trace::cluster::{ClusterSpecFile, NetworkSpecFile, NodeSpecFile};
use rewind_vmm::{ClockSource, CpuModel};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rewind-go-gc-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn default_test_cpu() -> CpuModel {
    #[cfg(target_arch = "x86_64")]
    {
        rewind_vmm::kvm::open()
            .ok()
            .and_then(|kvm| rewind_vmm::cpu::default_model(&kvm).ok())
            .unwrap_or(CpuModel::Host)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        CpuModel::Host
    }
}

fn require_kvm_guest_and_go() -> Option<(Guest, CpuModel)> {
    let (guest, cpu) = require_kvm_and_guest()?;
    if Command::new("go")
        .arg("version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        eprintln!("skipped: go toolchain not on PATH");
        return None;
    }
    Some((guest, cpu))
}

fn compile_go_stress(root_dir: &Path) {
    let bin_dir = root_dir.join("bin");
    fs::create_dir_all(&bin_dir).expect("create /bin");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guest/go_gc_stress.go");
    let goarch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };

    for (name, ldflags) in [("go_stress", ""), ("go_stripped", "-s -w")] {
        let out_path = bin_dir.join(name);
        let mut cmd = Command::new("go");
        cmd.env("CGO_ENABLED", "0")
            .env("GOOS", "linux")
            .env("GOARCH", goarch)
            .arg("build");
        if !ldflags.is_empty() {
            cmd.args(["-ldflags", ldflags]);
        }
        let out = cmd
            .arg("-o")
            .arg(&out_path)
            .arg(&src)
            .output()
            .expect("invoke go build");
        assert!(
            out.status.success(),
            "go build {name} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn go_cluster_spec(root_dir: &Path) -> ClusterSpecFile {
    let make_node = |name: &str, ip: &str, bin: &str, role: &str| NodeSpecFile {
        name: name.into(),
        ip: Some(ip.into()),
        root: Some(root_dir.to_path_buf()),
        image: None,
        packages: Vec::new(),
        entrypoint: None,
        cwd: None,
        command: vec![bin.into()],
        env: Vec::new(),
        uid: None,
        gid: None,
        mem_mib: Some(256),
        cores: Some(4),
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

    ClusterSpecFile {
        name: "go-gc-multicore".into(),
        mem_mib: Some(256),
        cores: Some(4),
        stop_when: Some("all".into()),
        max_virtual_ms: Some(30_000),
        slice_us: Some(500),
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            ..NetworkSpecFile::default()
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![
            make_node("g1", "10.0.0.1", "/bin/go_stress", "driver"),
            make_node("g2", "10.0.0.2", "/bin/go_stripped", "driver"),
        ],
    }
}

fn assert_go_output(node: &str, lines: &[String]) {
    let joined = lines.join("\n");
    assert!(
        lines.iter().any(|l| l.contains("GO_GC_START procs=4")),
        "{node} missing GO_GC_START procs=4:\n{joined}"
    );
    assert!(
        lines.iter().any(|l| l.contains("GO_GC_OK tag=parent procs=4")),
        "{node} missing parent GO_GC_OK:\n{joined}"
    );
    assert!(
        lines.iter().any(|l| l.contains("GO_GC_OK tag=child procs=4")),
        "{node} missing child GO_GC_OK:\n{joined}"
    );
    assert!(
        lines.iter().any(|l| l.contains("GO_GC_ALL_DONE")),
        "{node} missing GO_GC_ALL_DONE:\n{joined}"
    );
}

#[test]
fn go_gc_multicore_and_stripped_determinism() {
    let Some((guest, cpu)) = require_kvm_guest_and_go() else {
        return;
    };

    let root_dir = TempDir::new("root");
    compile_go_stress(&root_dir.0);
    let spec = go_cluster_spec(&root_dir.0);

    // Run 1 (schedule 0): advance, snapshot, finish, restore snapshot, replay(Every).
    let home0_dir = TempDir::new("home-s0");
    let home0 = Home::at(home0_dir.0.clone()).expect("home0");
    let opts0 = ClusterRunOptions {
        seed: 42,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        echo: false,
        ..ClusterRunOptions::default()
    };

    let mut s0 = ClusterSession::start(home0.clone(), &guest, &spec, Path::new("."), &opts0)
        .expect("start go cluster schedule=0");
    let _ = s0
        .advance(Some(20_000_000), None, Some(Duration::from_secs(30)))
        .expect("advance 20ms");
    let (snap_label, _, _) = s0.snapshot(Some("mid-gc".into())).expect("snapshot");
    for node in ["g1", "g2"] {
        let exit = s0
            .wait_exit(Some(node), Some(20_000_000_000), Some(Duration::from_secs(30)))
            .expect("wait_exit");
        let (out, _) = s0.logs(node, LogStream::Output, 0).expect("logs");
        assert_eq!(exit.exit_code, Some(0), "{node} failed: {exit:?}\n{}", out.join("\n"));
        assert_go_output(node, &out);
    }

    // Restore mid-GC snapshot and verify both Go nodes finish identically.
    s0.restore(&snap_label).expect("restore mid-gc snapshot");
    for node in ["g1", "g2"] {
        let exit = s0
            .wait_exit(Some(node), Some(20_000_000_000), Some(Duration::from_secs(30)))
            .expect("wait_exit after restore");
        let (out, _) = s0.logs(node, LogStream::Output, 0).expect("logs after restore");
        assert_eq!(exit.exit_code, Some(0), "{node} failed after restore: {exit:?}\n{}", out.join("\n"));
        assert_go_output(node, &out);
    }
    let run0 = s0.finish(Some(true), None).expect("finish s0");
    let rep0 = run0
        .replay(&home0, CompareMachine::Every)
        .expect("replay(Every) s0");
    assert!(rep0.identical, "schedule=0 replay(Every) diverged: {rep0:?}");

    // Run 2 & Run 3 (schedule 1): verify two independent runs produce bit-for-bit
    // identical trace_hash and whole-machine replay.
    let opts1 = ClusterRunOptions {
        schedule: 1,
        ..opts0
    };
    let mut hashes = Vec::new();
    for tag in ["home-s1-a", "home-s1-b"] {
        let hd = TempDir::new(tag);
        let h = Home::at(hd.0.clone()).expect("home");
        let mut sess = ClusterSession::start(h.clone(), &guest, &spec, Path::new("."), &opts1)
            .expect("start go cluster schedule=1");
        for node in ["g1", "g2"] {
            let exit = sess
                .wait_exit(Some(node), Some(20_000_000_000), Some(Duration::from_secs(30)))
                .expect("wait_exit s1");
            let (out, _) = sess.logs(node, LogStream::Output, 0).expect("logs s1");
            assert_eq!(exit.exit_code, Some(0), "{node} s1 failed: {exit:?}\n{}", out.join("\n"));
            assert_go_output(node, &out);
        }
        let run = sess.finish(Some(true), None).expect("finish s1");
        let rep = run
            .replay(&h, CompareMachine::Every)
            .expect("replay(Every) s1");
        assert!(rep.identical, "schedule=1 ({tag}) replay(Every) diverged: {rep:?}");
        hashes.push(run.manifest.trace_hash);
    }
    assert_eq!(
        hashes[0], hashes[1],
        "two fresh schedule=1 Go GC runs produced different trace hashes"
    );
}

fn require_kvm_and_guest() -> Option<(Guest, CpuModel)> {
    if fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        eprintln!("skipped: /dev/kvm unavailable");
        return None;
    }
    let kernel = std::env::var_os("REWIND_KERNEL").map(PathBuf::from)?;
    let initrd = std::env::var_os("REWIND_INITRD").map(PathBuf::from)?;
    if !kernel.exists() || !initrd.exists() {
        eprintln!("skipped: REWIND_KERNEL or REWIND_INITRD missing");
        return None;
    }
    let cpu = default_test_cpu();
    Some((
        Guest {
            kernel,
            initrd,
            kernel_debug: None,
        },
        cpu,
    ))
}

#[test]
fn syscall_busypoll_yields_deterministically() {
    let Some((guest, cpu)) = require_kvm_and_guest() else {
        return;
    };
    let root_dir = TempDir::new("syscall-spin-root");
    let bin_dir = root_dir.0.join("bin");
    fs::create_dir_all(&bin_dir).expect("create /bin");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guest/syscall_spin_probe.c");
    let bin = bin_dir.join("syscall_spin_probe");
    let cc = Command::new("cc")
        .args(["-O2", "-static", "-pthread"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output();
    let Ok(cc) = cc else {
        eprintln!("skipped: static C compiler unavailable");
        return;
    };
    if !cc.status.success() {
        eprintln!(
            "skipped: static C compile failed: {}",
            String::from_utf8_lossy(&cc.stderr)
        );
        return;
    }

    let spec = ClusterSpecFile {
        name: "syscall-spin-clock".into(),
        mem_mib: Some(128),
        cores: Some(2),
        stop_when: Some("driver".into()),
        max_virtual_ms: Some(15_000),
        slice_us: Some(500),
        packages: Vec::new(),
        network: NetworkSpecFile {
            subnet: Some("10.0.0.0/24".into()),
            latency_ms: Some(1),
            ..NetworkSpecFile::default()
        },
        faults: Vec::new(),
        nemesis: None,
        nodes: vec![NodeSpecFile {
            name: "n1".into(),
            ip: Some("10.0.0.1".into()),
            root: Some(root_dir.0.clone()),
            image: None,
            packages: Vec::new(),
            entrypoint: None,
            cwd: None,
            command: vec!["/bin/syscall_spin_probe".into()],
            env: Vec::new(),
            uid: None,
            gid: None,
            mem_mib: Some(128),
            cores: Some(2),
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

    let opts = ClusterRunOptions {
        seed: 42,
        schedule: 0,
        epoch: Some(1_700_000_000),
        cpu,
        clock: ClockSource::Exits,
        keyframes: Keyframes::Take,
        echo: false,
        ..ClusterRunOptions::default()
    };

    let mut hashes = Vec::new();
    let mut outputs = Vec::new();
    for tag in ["spin-a", "spin-b"] {
        let hd = TempDir::new(tag);
        let h = Home::at(hd.0.clone()).expect("home");
        let mut sess = ClusterSession::start(h.clone(), &guest, &spec, Path::new("."), &opts)
            .expect("start syscall spin session");
        let exit = sess
            .wait_exit(Some("n1"), Some(10_000_000_000), Some(Duration::from_secs(30)))
            .expect("wait_exit syscall spin");
        let (out, _) = sess.logs("n1", LogStream::Output, 0).expect("logs");
        assert_eq!(
            exit.exit_code,
            Some(0),
            "syscall spin failed: {exit:?}\n{}",
            out.join("\n")
        );
        assert!(
            out.iter().any(|l| l.contains("SYSCALL_SPIN_OK")),
            "missing SYSCALL_SPIN_OK:\n{}",
            out.join("\n")
        );
        let run = sess.finish(Some(true), None).expect("finish");
        let rep = run
            .replay(&h, CompareMachine::Every)
            .expect("replay(Every)");
        assert!(rep.identical, "syscall spin replay(Every) diverged: {rep:?}");
        hashes.push(run.manifest.trace_hash);
        outputs.push(out);
    }
    assert_eq!(hashes[0], hashes[1], "trace hashes diverged across fresh runs");
    assert_eq!(outputs[0], outputs[1], "poll counts diverged across fresh runs");
}
