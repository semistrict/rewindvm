#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = [
#   "grpclib>=0.4.7",
#   "protobuf>=7.36.2",
#   "numpy>=1.26",
#   "pillow>=10.0",
# ]
# ///
"""2-VM deterministic lossless video pixel-comparison for GitHub Markdown scroll jank.

Boots both the server and a real Playwright-driven Chromium client inside one
deterministic Rewind VM cluster over a virtual L2 switch with realistic RTT:
  - `server` (10.0.0.1): HTTP server hosting the GitHub-style Markdown page
                         (sticky sidebar, sticky file bar, wide overflowing
                         tables) + `/api/scroll` sync API + server-side stock
                         Chromium via Playwright for ground-truth rasterization.
  - `client` (10.0.0.2): Normal stock Chromium via Playwright (headed on Wayland
                         `seatd` + `labwc` when display is enabled, or headless)
                         loading `http://10.0.0.1:8000/client` across the virtual
                         switch (`--latency-ms`) and scrolling with real mouse
                         wheel events.

Workflow:
  1. Boots both VMs and launches both Chromium instances once, then captures ONE
     whole-cluster snapshot (`c.snapshot("ready")`).
  2. Branch A (`buggy`): runs a split client/server scroll session with three
     classic scroll-jank bugs under network RTT (lagging wide tables with stale
     clips, sticky bars evaluating stale server scroll, and scroll-chaining stall
     over horizontal table scrollers). Records lossless client PNGs and server
     ground-truth reference PNGs for the independent intended wheel trajectory
     and server scroll offsets, then runs pixel + tile + motion-compensated
     temporal + stale-scroll ghost analysis.
  3. Restores the warm cluster snapshot (`c.restore("ready")`) in place with zero
     reboot or Chromium restart.
  4. Branch B (`fixed`): runs the fixed client compositor (ancestor-decomposed
     lockstep table scroll, client-side piecewise-linear sticky clamping, and
     vertical scroll chaining) under the exact same virtual network and wheel
     inputs, verifying scroll-sync convergence and artifact elimination before
     recording a passing cluster verdict.

Run on Linux KVM (with Nix) or macOS Apple Silicon HVF (with `REWIND_PLAYWRIGHT_EROFS`):
    uv run examples/cluster/scroll_jank_video.py
"""

from __future__ import annotations

import argparse
import asyncio
import json
import math
import os
import shutil
import sys
import tarfile
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
SDK_DIR = REPO_ROOT / "sdk" / "python"
GUEST_DIR = Path(__file__).with_name("scroll_jank")

sys.path.insert(0, str(SDK_DIR))
sys.path.insert(0, str(GUEST_DIR))

from rewind import Cluster
from video_metrics import (
    VideoSummary,
    analyze_frame,
    emit_comparison_outputs,
    load_rgb,
)

GUEST_ASSETS = [
    "styles.css",
    "markdown_page.html",
    "reference_helper.js",
    "client_viewer.html",
    "client_viewer.js",
    "labwc-rc.xml",
    "guest_common.py",
    "server.py",
    "client_runner.py",
]


def read_guest_files() -> dict[str, str]:
    files = {
        f"/build/{name}": (GUEST_DIR / name).read_text(encoding="utf-8")
        for name in GUEST_ASSETS
    }
    for py in sorted((SDK_DIR / "rewind").glob("*.py")):
        files[f"/build/rewind__{py.name}"] = py.read_text(encoding="utf-8")
    return files


def extract_tar(tar_path: Path, dst_dir: Path) -> None:
    if dst_dir.exists():
        shutil.rmtree(dst_dir)
    dst_dir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(tar_path, "r") as tf:
        for member in tf.getmembers():
            if not member.isfile():
                continue
            target = (dst_dir / Path(member.name).name).resolve()
            if dst_dir.resolve() not in target.parents:
                continue
            src = tf.extractfile(member)
            if src is not None:
                target.write_bytes(src.read())


def effective_fps(trace: list[dict[str, Any]], nominal_fps: int) -> float:
    if len(trace) < 2:
        return float(max(1, nominal_fps))
    dt_ms = float(trace[-1]["t_ms"]) - float(trace[0]["t_ms"])
    if dt_ms <= 0.0:
        return float(max(1, nominal_fps))
    return (len(trace) - 1) * 1000.0 / dt_ms


def analyze_branch_capture(
    branch_dir: Path,
    *,
    mode: str,
    expected_frames: int,
    fps: int,
    latency_ms: int,
    jitter_us: int,
    panel_scale: int,
    write_video: bool,
    sync_info: dict[str, Any],
    server_info: dict[str, Any],
) -> tuple[VideoSummary, dict[str, Any]]:
    cand_dir = branch_dir / "cand"
    ref_dir = branch_dir / "ref"
    extract_tar(branch_dir / "client_frames.tar", cand_dir)
    extract_tar(branch_dir / "server_frames.tar", ref_dir)

    trace = json.loads((cand_dir / "trace.json").read_text(encoding="utf-8"))
    if len(trace) != expected_frames:
        raise ValueError(
            f"{mode}: expected {expected_frames} frames in trace, got {len(trace)}"
        )
    for idx, item in enumerate(trace):
        if int(item["index"]) != idx:
            raise ValueError(
                f"{mode}: non-contiguous trace index at position {idx}: {item['index']!r}"
            )

    ref_cache: dict[tuple[int, int], Any] = {}

    def get_ref(ox: int, oy: int) -> Any:
        key = (ox, oy)
        if key not in ref_cache:
            ref_cache[key] = load_rgb(ref_dir / f"ref_{ox}_{oy}.png")
        return ref_cache[key]

    ref_frames = []
    cand_frames = []
    analyses = []
    for i, item in enumerate(trace):
        expected_x = int(item["expected_x"])
        expected_y = int(item["expected_y"])
        pred_x = int(item["pred_x"])
        pred_y = int(item["pred_y"])
        srv_x = int(item["srv_x"])
        srv_y = int(item["srv_y"])
        ref_img = get_ref(expected_x, expected_y)
        srv_img = get_ref(srv_x, srv_y)
        cand_img = load_rgb(cand_dir / str(item["file"]))

        prev = None
        if i > 0:
            prev = (
                ref_frames[i - 1],
                cand_frames[i - 1],
                float(trace[i - 1]["expected_x"]),
                float(trace[i - 1]["expected_y"]),
            )

        analysis = analyze_frame(
            index=int(item["index"]),
            t_ms=float(item["t_ms"]),
            expected_x=float(expected_x),
            expected_y=float(expected_y),
            pred_x=float(pred_x),
            pred_y=float(pred_y),
            srv_x=float(srv_x),
            srv_y=float(srv_y),
            frame_seq=int(item["frame_seq"]),
            layer_count=int(item["layer_count"]),
            reference=ref_img,
            candidate=cand_img,
            prev=prev,
            stale_srv_ref=srv_img,
        )
        ref_frames.append(ref_img)
        cand_frames.append(cand_img)
        analyses.append(analysis)

    actual_fps = effective_fps(trace, fps)
    extra_meta = {
        "mode": mode,
        "nominal_fps": fps,
        "actual_fps": round(actual_fps, 2),
        "latency_ms": latency_ms,
        "rtt_ms": latency_ms * 2,
        "jitter_us": jitter_us,
        "frames": len(trace),
        "sync": sync_info,
        "server_sync": {
            "server_seq": server_info.get("server_seq"),
            "server_scroll_y": server_info.get("server_scroll_y"),
        },
    }
    return emit_comparison_outputs(
        branch_dir,
        ref_frames,
        cand_frames,
        analyses,
        fps=actual_fps,
        panel_scale=panel_scale,
        write_video=write_video,
        extra_meta=extra_meta,
    )


def print_summary(
    mode: str,
    summary: VideoSummary,
    report: dict[str, Any],
    wall_s: float,
) -> None:
    meta = report["meta"]
    sync = meta["sync"]
    print(
        f"\n=== [{mode.upper()}] Video Fidelity Summary "
        f"({summary.frame_count} frames @ {meta['actual_fps']}fps, {wall_s:.2f}s wall) ==="
    )
    print(
        f"  Spatial  : mean SSIM={summary.mean_ssim:.4f}  p05 SSIM={summary.p05_ssim:.4f}  "
        f"min SSIM={summary.min_ssim:.4f}  max MAE={summary.max_mae:.2f}  max >32px={summary.max_diff32_pct:.2f}%"
    )
    print(
        f"  Localized: max 32x32 tile MAE={summary.max_tile_mae:.2f}  "
        f"max tile >32px={summary.max_tile_diff32_pct:.2f}%"
    )
    print(
        f"  Temporal : max excess churn={summary.max_temporal_pct:.2f}%  "
        f"max tile churn={summary.max_tile_temporal_pct:.2f}%  "
        f"max stale-scroll ghost={summary.max_stale_ghost_pct:.2f}%  "
        f"stutter frames={summary.stutter_frames}"
    )
    print(
        f"  Sync     : acked={sync['acked_seq']}/{sync['req_seq']}  "
        f"failed={sync['failed_syncs']}  final_srv_y={sync['final_srv_y']}  "
        f"final_expected_y={sync['final_expected_y']}  "
        f"missed_deadlines={sync['missed_deadlines']} "
        f"(max_overrun={sync['max_tick_overrun_ms']}ms)"
    )
    print(
        f"  Artifacts: {summary.artifact_frames}/{summary.frame_count} flagged frames  "
        f"(worst spatial: F{summary.worst_frame_index:04d}, worst temporal: F{summary.worst_temporal_frame_index:04d})"
    )
    artifacts = report["artifacts"]
    print(f"  Contact sheet: {artifacts['worst_frames_png']}")
    if artifacts.get("comparison_mp4"):
        print(f"  Comparison MP4: {artifacts['comparison_mp4']}")
    if artifacts.get("comparison_slowmo_mp4"):
        print(f"  Slow-mo MP4   : {artifacts['comparison_slowmo_mp4']}")
    print(f"  JSON report   : {Path(artifacts['worst_frames_png']).with_name('report.json')}", flush=True)


def _require(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


async def run_branch(
    server: Any,
    client: Any,
    *,
    mode: str,
    max_scroll_y: int,
    branch_dir: Path,
    args: argparse.Namespace,
) -> tuple[VideoSummary, dict[str, Any]]:
    t0 = time.perf_counter()
    branch_dir.mkdir(parents=True, exist_ok=True)

    rel_dispatch = await client.release(
        "dispatch",
        {
            "mode": mode,
            "frames": args.frames,
            "fps": args.fps,
            "delta_y": args.delta_y,
            "cursor_x": args.cursor_x,
            "cursor_y": args.cursor_y,
            "pre_frames": args.pre_frames,
            "post_frames": args.post_frames,
            "max_scroll_y": max_scroll_y,
        },
    )
    _require(
        rel_dispatch["released"] == 1,
        f"{mode}: dispatch release missed client: {rel_dispatch}",
    )

    client_done = await client.wait_signal("client_done", barrier=True, timeout_ms=240_000)
    _require(client_done is not None, f"{mode}: timed out waiting for client_done barrier")
    client_info = client_done.json()

    await client.cat_to_file(str(client_info["tar"]), branch_dir / "client_frames.tar")

    rel_refs = await server.release("render_refs", {"offsets": client_info["offsets"]})
    _require(
        rel_refs["released"] == 1,
        f"{mode}: render_refs release missed server: {rel_refs}",
    )

    refs_done = await server.wait_signal("refs_done", barrier=True, timeout_ms=240_000)
    _require(refs_done is not None, f"{mode}: timed out waiting for refs_done barrier")
    server_info = refs_done.json()

    await server.cat_to_file(str(server_info["tar"]), branch_dir / "server_frames.tar")

    summary, report = analyze_branch_capture(
        branch_dir,
        mode=mode,
        expected_frames=args.frames,
        fps=args.fps,
        latency_ms=args.latency_ms,
        jitter_us=args.jitter_us,
        panel_scale=args.panel_scale,
        write_video=not args.no_video,
        sync_info=client_info["sync"],
        server_info=server_info,
    )
    print_summary(mode, summary, report, time.perf_counter() - t0)
    return summary, report


def verify_gates(
    results: dict[str, tuple[VideoSummary, dict[str, Any]]],
    *,
    nominal_fps: int,
) -> None:
    tick_ms = 1000.0 / float(nominal_fps)
    cadence_tol_ms = tick_ms * 0.1

    for mode, (_, report) in results.items():
        sync = report["meta"]["sync"]
        srv_sync = report["meta"]["server_sync"]
        _require(
            sync["final_expected_y"] > 0,
            f"{mode}: scenario did not produce any visible scroll travel: {sync}",
        )
        _require(sync["failed_syncs"] == 0, f"{mode}: scroll sync failures observed: {sync}")
        _require(sync["req_seq"] > 0, f"{mode}: client sent zero /api/scroll requests: {sync}")
        _require(
            sync["acked_seq"] == sync["req_seq"],
            f"{mode}: not all scroll requests were acknowledged: {sync}",
        )
        _require(
            abs(sync["final_srv_y"] - sync["final_expected_y"]) <= 1,
            f"{mode}: client-reported server scroll did not converge: {sync}",
        )
        _require(
            srv_sync["server_seq"] == sync["acked_seq"],
            f"{mode}: authoritative server sequence mismatch: {srv_sync} vs {sync}",
        )
        _require(
            abs(float(srv_sync["server_scroll_y"]) - sync["final_expected_y"]) <= 1.0,
            f"{mode}: authoritative server_scroll_y did not converge: {srv_sync} vs {sync}",
        )
        _require(
            sync["missed_deadlines"] == 0,
            f"{mode}: capture overran wheel schedule ({sync['missed_deadlines']} missed ticks, "
            f"max overrun {sync['max_tick_overrun_ms']}ms); lower --fps or widen tick budget",
        )
        _require(
            sync["max_wheel_interval_err_ms"] <= cadence_tol_ms,
            f"{mode}: wheel dispatch interval drifted by {sync['max_wheel_interval_err_ms']}ms "
            f"(limit {cadence_tol_ms:.1f}ms at {nominal_fps}fps)",
        )

    if "buggy" in results and "fixed" in results:
        b_wheels = results["buggy"][1]["meta"]["sync"]["wheel_dispatch_ms"]
        f_wheels = results["fixed"][1]["meta"]["sync"]["wheel_dispatch_ms"]
        _require(
            len(b_wheels) == len(f_wheels),
            f"wheel dispatch count mismatch between buggy ({len(b_wheels)}) and fixed ({len(f_wheels)})",
        )
        max_cross_diff = max(
            (abs(a - b) for a, b in zip(b_wheels, f_wheels)),
            default=0.0,
        )
        _require(
            max_cross_diff <= cadence_tol_ms,
            f"cross-branch wheel dispatch times diverged by {max_cross_diff:.2f}ms "
            f"(limit {cadence_tol_ms:.1f}ms)",
        )

    if "buggy" in results:
        b = results["buggy"][0]
        _require(b.artifact_frames > 0, f"buggy mode should flag scroll jank artifacts: {b}")
        _require(
            b.max_tile_diff32_pct >= 20.0,
            f"buggy mode should show localized tile error: {b}",
        )
        _require(
            b.max_stale_ghost_pct >= 0.5,
            f"buggy mode should show stale-scroll ghosting: {b}",
        )
    if "fixed" in results:
        f = results["fixed"][0]
        _require(f.min_ssim >= 0.985, f"fixed mode min SSIM regressed: {f}")
        _require(f.max_tile_diff32_pct < 5.0, f"fixed mode tile diff regressed: {f}")
        _require(f.stutter_frames == 0, f"fixed mode had stutter frames: {f}")
        _require(f.artifact_frames == 0, f"fixed mode flagged artifact frames: {f}")


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Deterministic 2-VM Rewind VM scroll-jank video pixel-comparison example."
    )
    p.add_argument(
        "--mode",
        choices=["both", "buggy", "fixed"],
        default="both",
        help="Run buggy and fixed from one warm snapshot, or a single mode (default: both).",
    )
    p.add_argument(
        "--out-dir",
        type=Path,
        default=REPO_ROOT / "target" / "scroll-jank-video",
        help="Output directory for report.json, worst_frames.png, and comparison MP4s.",
    )
    p.add_argument("--width", type=int, default=960)
    p.add_argument("--height", type=int, default=720)
    p.add_argument("--frames", type=int, default=36)
    p.add_argument("--fps", type=int, default=10)
    p.add_argument("--delta-y", type=float, default=36.0)
    p.add_argument("--cursor-x", type=float, default=560.0)
    p.add_argument("--cursor-y", type=float, default=420.0)
    p.add_argument("--pre-frames", type=int, default=3)
    p.add_argument("--post-frames", type=int, default=8)
    p.add_argument(
        "--latency-ms",
        type=int,
        default=120,
        help="One-way virtual Ethernet latency in ms (RTT = 2x, default: 120).",
    )
    p.add_argument("--jitter-us", type=int, default=500)
    p.add_argument(
        "--server-render-delay-ms",
        type=int,
        default=0,
        help="Optional extra server compositor delay per /api/scroll request (default: 0).",
    )
    p.add_argument("--panel-scale", type=int, default=2)
    p.add_argument("--no-video", action="store_true", help="Skip MP4 encoding.")
    p.add_argument(
        "--no-display",
        action="store_true",
        help="Run client Chromium headless instead of headed on Wayland /dev/fb0.",
    )
    p.add_argument(
        "--playwright-erofs",
        default=os.environ.get("REWIND_PLAYWRIGHT_EROFS"),
        help="Prebuilt Playwright+Chromium EROFS root image (defaults to Nix packages).",
    )
    p.add_argument(
        "--skip-assertions",
        action="store_true",
        help="Do not fail if buggy/fixed fidelity, sync, or cadence gate checks fail.",
    )
    args = p.parse_args()
    if args.frames < 2:
        p.error("--frames must be at least 2")
    if args.fps < 1:
        p.error("--fps must be at least 1")
    if args.width < 64 or args.height < 120:
        p.error("--width must be >= 64 and --height must be >= 120")
    if args.pre_frames < 0 or args.post_frames < 0:
        p.error("--pre-frames and --post-frames must be non-negative")
    if args.pre_frames + args.post_frames >= args.frames:
        p.error("--pre-frames + --post-frames must be less than --frames")
    if args.panel_scale < 1:
        p.error("--panel-scale must be at least 1")
    if not math.isfinite(args.delta_y) or args.delta_y <= 0.0:
        p.error("--delta-y must be a positive finite number")
    return args


async def main() -> None:
    args = parse_args()
    display = (not args.no_display) and (
        os.environ.get("REWIND_DISPLAY", "1") not in ("0", "false", "no", "off")
    )
    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    pw_pkgs = [
        "nixpkgs#python3",
        "nixpkgs#python3Packages.playwright",
        "nixpkgs#playwright-driver.browsers-chromium",
        "nixpkgs#dejavu_fonts",
        "nixpkgs#fontconfig",
    ]
    client_pkgs = list(pw_pkgs)
    if display:
        client_pkgs.extend(["nixpkgs#labwc", "nixpkgs#seatd"])

    server_root = (
        {"root": args.playwright_erofs}
        if args.playwright_erofs
        else {"packages": pw_pkgs}
    )
    client_root = (
        {"root": args.playwright_erofs}
        if args.playwright_erofs
        else {"packages": client_pkgs}
    )

    browsers_path = os.environ.get(
        "REWIND_PLAYWRIGHT_BROWSERS_PATH",
        "/opt/pw-browsers" if args.playwright_erofs else "",
    )
    common_env = [
        "HOME=/tmp",
        "XDG_CACHE_HOME=/tmp/cache",
        "XDG_CONFIG_HOME=/tmp/config",
        f"VIEWPORT_W={args.width}",
        f"VIEWPORT_H={args.height}",
    ]
    if browsers_path:
        common_env.append(f"PLAYWRIGHT_BROWSERS_PATH={browsers_path}")

    files = read_guest_files()
    t0 = time.perf_counter()

    async with Cluster(
        "markdown-scroll-jank-video-2vm",
        latency_ms=args.latency_ms,
        jitter_us=args.jitter_us,
        mem_mib=1024,
        stop_when="all",
        max_virtual_ms=300_000,
        slice_us=250,
    ) as c:
        server = c.add_node(
            "server",
            ["python3", "-u", "/build/server.py"],
            ip="10.0.0.1",
            role="service",
            mem_mib=1536,
            env=[
                *common_env,
                "SERVER_PORT=8000",
                f"SERVER_RENDER_DELAY_MS={args.server_render_delay_ms}",
            ],
            files=files,
            **server_root,
        )
        client = c.add_node(
            "client",
            ["python3", "-u", "/build/client_runner.py"],
            ip="10.0.0.2",
            role="driver",
            mem_mib=1536,
            display=display,
            display_width=args.width if display else None,
            display_height=args.height if display else None,
            env=[
                *common_env,
                "SERVER_URL=http://10.0.0.1:8000",
            ],
            files=files,
            **client_root,
        )

        await c.start()
        try:
            srv_ready = await server.wait_signal("server_ready", timeout_ms=180_000)
            _require(srv_ready is not None, "timed out waiting for server_ready")
            max_scroll_y = int(srv_ready.json()["max_scroll_y"])
            await server.wait_signal("render_refs", barrier=True, timeout_ms=60_000)
            await client.wait_signal("dispatch", barrier=True, timeout_ms=180_000)
            t_boot = time.perf_counter()

            snap: str | None = None
            if args.mode == "both":
                t_snap0 = time.perf_counter()
                snap = await c.snapshot("ready")
                print(
                    f"[setup] booted server + client Chromium in {t_boot - t0:.2f}s "
                    f"(max_scroll_y={max_scroll_y}px); snapshot={time.perf_counter() - t_snap0:.2f}s",
                    flush=True,
                )
            else:
                print(
                    f"[setup] booted server + client Chromium in {t_boot - t0:.2f}s "
                    f"(max_scroll_y={max_scroll_y}px)",
                    flush=True,
                )

            modes = ["buggy", "fixed"] if args.mode == "both" else [args.mode]
            results: dict[str, tuple[VideoSummary, dict[str, Any]]] = {}

            for idx, mode in enumerate(modes):
                if idx > 0 and snap is not None:
                    t_r0 = time.perf_counter()
                    await c.restore(snap)
                    print(
                        f"\n[restore] rolled back both VMs to 'ready' in {(time.perf_counter() - t_r0) * 1000:.1f}ms",
                        flush=True,
                    )
                results[mode] = await run_branch(
                    server,
                    client,
                    mode=mode,
                    max_scroll_y=max_scroll_y,
                    branch_dir=out_dir / mode,
                    args=args,
                )

            # Both nodes are already parked on their completion barriers.
            rel_srv = await server.release("refs_done")
            rel_cli = await client.release("client_done")
            _require(rel_srv["released"] == 1, f"expected server parked at refs_done: {rel_srv}")
            _require(rel_cli["released"] == 1, f"expected client parked at client_done: {rel_cli}")

            client_exit = await client.wait_exit(timeout_ms=30_000)
            server_exit = await server.wait_exit(timeout_ms=30_000)
            _require(client_exit["exit_code"] == 0, f"client exited with {client_exit}")
            _require(server_exit["exit_code"] == 0, f"server exited with {server_exit}")

            # Validate all fidelity, sync, and cadence gates BEFORE recording verdict="passed".
            if not args.skip_assertions:
                verify_gates(results, nominal_fps=args.fps)

            run = await c.finish(verdict="passed")
            cluster_ms = max(client_exit["cluster_ns"], server_exit["cluster_ns"]) / 1e6
            print(
                f"\nRecorded deterministic Rewind VM cluster {run['id']} ({run['verdict']}) "
                f"at {cluster_ms:.1f}ms VT ({time.perf_counter() - t0:.2f}s wall)",
                flush=True,
            )
            print(f"  Replay: rewind cluster replay {run['id']}")
            print(f"  Inspect: rewind open {run['id']}", flush=True)

            if not args.skip_assertions and "buggy" in results and "fixed" in results:
                b = results["buggy"][0]
                f = results["fixed"][0]
                print(
                    f"\n[PASS] Scroll jank caught in buggy mode "
                    f"(min SSIM {b.min_ssim:.4f}, tile >32px {b.max_tile_diff32_pct:.1f}%, "
                    f"ghost {b.max_stale_ghost_pct:.2f}%, artifacts {b.artifact_frames}/{b.frame_count}) "
                    f"and eliminated in fixed mode "
                    f"(min SSIM {f.min_ssim:.4f}, tile >32px {f.max_tile_diff32_pct:.1f}%, "
                    f"artifacts {f.artifact_frames}/{f.frame_count}).",
                    flush=True,
                )
        except Exception:
            if c._started:
                for name, handle in [("server", server), ("client", client)]:
                    print(f"\n=== {name} output (tail) ===", file=sys.stderr)
                    for line in (await handle.logs(stream="output"))[-40:]:
                        print(line, file=sys.stderr)
            raise


if __name__ == "__main__":
    asyncio.run(main())
