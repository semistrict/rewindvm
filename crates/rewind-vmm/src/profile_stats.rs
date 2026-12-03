//! Lightweight env-gated (`REWIND_PROFILE_EXPLORE=1`) timing and exit-reason
//! counters for profiling multi-node `explore` workloads.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub const EV_KINDS: usize = 16;

/// Returns `true` when `REWIND_PROFILE_EXPLORE=1` is set in the environment.
#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("REWIND_PROFILE_EXPLORE")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

#[derive(Debug)]
pub struct ProfileCounters {
    pub vcpu_run_calls: AtomicU64,
    pub vcpu_run_ns: AtomicU64,

    pub exit_port_emit: AtomicU64,
    pub exit_port_clock: AtomicU64,
    pub exit_port_timer: AtomicU64,
    pub exit_port_idle: AtomicU64,
    pub exit_port_other_io: AtomicU64,
    pub exit_virtio_net: AtomicU64,
    pub exit_virtio_blk: AtomicU64,
    pub exit_virtio_console: AtomicU64,
    pub exit_virtio_rng: AtomicU64,
    pub exit_virtio_fs: AtomicU64,
    pub exit_virtio_vsock: AtomicU64,
    pub exit_mmio_other: AtomicU64,
    pub exit_intr: AtomicU64,

    pub emit_by_kind: [AtomicU64; EV_KINDS],

    pub drain_io_calls: AtomicU64,
    pub drain_io_nonempty: AtomicU64,
    pub drain_io_ns: AtomicU64,
    pub after_step_ns: AtomicU64,
    pub io_handler_ns: AtomicU64,
    pub virtio_mmio_ns: AtomicU64,
    pub write_event_ns: AtomicU64,
    pub sample_calls: AtomicU64,
    pub sample_ns: AtomicU64,
    pub finish_ns: AtomicU64,

    pub rewind_calls: AtomicU64,
    pub rewind_pages: AtomicU64,
    pub rewind_dirty_log_ns: AtomicU64,
    pub rewind_plan_ns: AtomicU64,
    pub rewind_saved_ram_ns: AtomicU64,
    pub rewind_copy_ns: AtomicU64,
    pub rewind_apply_state_ns: AtomicU64,

    pub ckpt_calls: AtomicU64,
    pub ckpt_pages: AtomicU64,
    pub ckpt_dirty_log_ns: AtomicU64,
    pub ckpt_copy_ns: AtomicU64,
    pub ckpt_state_ns: AtomicU64,
}

impl ProfileCounters {
    const fn new() -> Self {
        Self {
            vcpu_run_calls: AtomicU64::new(0),
            vcpu_run_ns: AtomicU64::new(0),
            exit_port_emit: AtomicU64::new(0),
            exit_port_clock: AtomicU64::new(0),
            exit_port_timer: AtomicU64::new(0),
            exit_port_idle: AtomicU64::new(0),
            exit_port_other_io: AtomicU64::new(0),
            exit_virtio_net: AtomicU64::new(0),
            exit_virtio_blk: AtomicU64::new(0),
            exit_virtio_console: AtomicU64::new(0),
            exit_virtio_rng: AtomicU64::new(0),
            exit_virtio_fs: AtomicU64::new(0),
            exit_virtio_vsock: AtomicU64::new(0),
            exit_mmio_other: AtomicU64::new(0),
            exit_intr: AtomicU64::new(0),
            emit_by_kind: [const { AtomicU64::new(0) }; EV_KINDS],
            drain_io_calls: AtomicU64::new(0),
            drain_io_nonempty: AtomicU64::new(0),
            drain_io_ns: AtomicU64::new(0),
            after_step_ns: AtomicU64::new(0),
            io_handler_ns: AtomicU64::new(0),
            virtio_mmio_ns: AtomicU64::new(0),
            write_event_ns: AtomicU64::new(0),
            sample_calls: AtomicU64::new(0),
            sample_ns: AtomicU64::new(0),
            finish_ns: AtomicU64::new(0),
            rewind_calls: AtomicU64::new(0),
            rewind_pages: AtomicU64::new(0),
            rewind_dirty_log_ns: AtomicU64::new(0),
            rewind_plan_ns: AtomicU64::new(0),
            rewind_saved_ram_ns: AtomicU64::new(0),
            rewind_copy_ns: AtomicU64::new(0),
            rewind_apply_state_ns: AtomicU64::new(0),
            ckpt_calls: AtomicU64::new(0),
            ckpt_pages: AtomicU64::new(0),
            ckpt_dirty_log_ns: AtomicU64::new(0),
            ckpt_copy_ns: AtomicU64::new(0),
            ckpt_state_ns: AtomicU64::new(0),
        }
    }

    pub fn reset(&self) {
        let fields: &[&AtomicU64] = &[
            &self.vcpu_run_calls,
            &self.vcpu_run_ns,
            &self.exit_port_emit,
            &self.exit_port_clock,
            &self.exit_port_timer,
            &self.exit_port_idle,
            &self.exit_port_other_io,
            &self.exit_virtio_net,
            &self.exit_virtio_blk,
            &self.exit_virtio_console,
            &self.exit_virtio_rng,
            &self.exit_virtio_fs,
            &self.exit_virtio_vsock,
            &self.exit_mmio_other,
            &self.exit_intr,
            &self.drain_io_calls,
            &self.drain_io_nonempty,
            &self.drain_io_ns,
            &self.after_step_ns,
            &self.io_handler_ns,
            &self.virtio_mmio_ns,
            &self.write_event_ns,
            &self.sample_calls,
            &self.sample_ns,
            &self.finish_ns,
            &self.rewind_calls,
            &self.rewind_pages,
            &self.rewind_dirty_log_ns,
            &self.rewind_plan_ns,
            &self.rewind_saved_ram_ns,
            &self.rewind_copy_ns,
            &self.rewind_apply_state_ns,
            &self.ckpt_calls,
            &self.ckpt_pages,
            &self.ckpt_dirty_log_ns,
            &self.ckpt_copy_ns,
            &self.ckpt_state_ns,
        ];
        for f in fields {
            f.store(0, Ordering::Relaxed);
        }
        for k in &self.emit_by_kind {
            k.store(0, Ordering::Relaxed);
        }
    }

    pub fn format_summary(&self, label: &str) -> String {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let ms = |a: &AtomicU64| g(a) as f64 / 1e6;
        let kind_names = [
            "0", "CONSOLE", "OUTPUT", "EXEC", "FORK", "EXIT", "SIGNAL", "OPEN", "UNLINK",
            "RENAME", "MARK", "READ_OPEN", "CLOSE", "IO", "SWITCH", "15",
        ];
        let mut kinds = Vec::new();
        for (i, name) in kind_names.iter().enumerate() {
            let c = g(&self.emit_by_kind[i]);
            if c > 0 {
                kinds.push(format!("{name}={c}"));
            }
        }
        format!(
            "[PROFILE {label}] vcpu_run={} ({:.1}ms) exits: emit={} clock={} timer={} idle={} other_io={} vnet={} vblk={} vcon={} vrng={} vfs={} vvsock={} mmio={} intr={} | emit_kinds:[{}] | host: drain_io={}/{} ({:.1}ms) io_hdl={:.1}ms virtio={:.1}ms after_step={:.1}ms write_ev={:.1}ms sample={}({:.1}ms) finish={:.1}ms | rewind={} ({}pg: dirty={:.1}ms plan={:.1}ms save_ram={:.1}ms copy={:.1}ms apply={:.1}ms) | ckpt={} ({}pg: dirty={:.1}ms copy={:.1}ms state={:.1}ms)",
            g(&self.vcpu_run_calls),
            ms(&self.vcpu_run_ns),
            g(&self.exit_port_emit),
            g(&self.exit_port_clock),
            g(&self.exit_port_timer),
            g(&self.exit_port_idle),
            g(&self.exit_port_other_io),
            g(&self.exit_virtio_net),
            g(&self.exit_virtio_blk),
            g(&self.exit_virtio_console),
            g(&self.exit_virtio_rng),
            g(&self.exit_virtio_fs),
            g(&self.exit_virtio_vsock),
            g(&self.exit_mmio_other),
            g(&self.exit_intr),
            kinds.join(" "),
            g(&self.drain_io_nonempty),
            g(&self.drain_io_calls),
            ms(&self.drain_io_ns),
            ms(&self.io_handler_ns),
            ms(&self.virtio_mmio_ns),
            ms(&self.after_step_ns),
            ms(&self.write_event_ns),
            g(&self.sample_calls),
            ms(&self.sample_ns),
            ms(&self.finish_ns),
            g(&self.rewind_calls),
            g(&self.rewind_pages),
            ms(&self.rewind_dirty_log_ns),
            ms(&self.rewind_plan_ns),
            ms(&self.rewind_saved_ram_ns),
            ms(&self.rewind_copy_ns),
            ms(&self.rewind_apply_state_ns),
            g(&self.ckpt_calls),
            g(&self.ckpt_pages),
            ms(&self.ckpt_dirty_log_ns),
            ms(&self.ckpt_copy_ns),
            ms(&self.ckpt_state_ns),
        )
    }
}

pub static STATS: ProfileCounters = ProfileCounters::new();

#[inline]
pub fn add(counter: &AtomicU64, val: u64) {
    counter.fetch_add(val, Ordering::Relaxed);
}
