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
     ground-truth reference PNGs for every `(pred_y, srv_y)` offset, then runs
     pixel + tile + motion-compensated temporal + stale-scroll ghost analysis.
  3. Restores the warm cluster snapshot (`c.restore("ready")`) in place with zero
     reboot or Chromium restart.
  4. Branch B (`fixed`): runs the fixed client compositor (ancestor-decomposed
     lockstep table scroll, client-side piecewise-linear sticky clamping, and
     vertical scroll chaining) under the exact same virtual network and wheel
     inputs, proving the artifacts are eliminated.

Run on Linux KVM (with Nix) or macOS Apple Silicon HVF (with `REWIND_PLAYWRIGHT_EROFS`):
    uv run examples/cluster/scroll_jank_video.py
"""

from __future__ import annotations

import argparse
import asyncio
import json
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
    "client_viewer.html",
    "client_viewer.js",
    "labwc-rc.xml",
    "guest_common.py",
    "server.py",
    "client_runner.py",
]


def read_guest_files() -> dict[str, str]:
    return {
        f"/build/{name}": (GUEST_DIR / name).read_text(encoding="utf-8")
        for name in GUEST_ASSETS
    }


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


def analyze_branch_capture(
    branch_dir: Path,
    *,
    mode: str,
    fps: int,
    latency_ms: int,
    jitter_us: int,
    panel_scale: int,
    write_video: bool,
) -> tuple[VideoSummary, dict[str, Any]]:
    cand_dir = branch_dir / "cand"
    ref_dir = branch_dir / "ref"
    extract_tar(branch_dir / "client_frames.tar", cand_dir)
    extract_tar(branch_dir / "server_frames.tar", ref_dir)

    trace = json.loads((cand_dir / "trace.json").read_text(encoding="utf-8"))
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
        pred_x = int(item["pred_x"])
        pred_y = int(item["pred_y"])
        srv_x = int(item["srv_x"])
        srv_y = int(item["srv_y"])
        ref_img = get_ref(pred_x, pred_y)
        srv_img = get_ref(srv_x, srv_y)
        cand_img = load_rgb(cand_dir / str(item["file"]))

        prev = None
        if i > 0:
            prev = (
                ref_frames[i - 1],
                cand_frames[i - 1],
                float(trace[i - 1]["pred_x"]),
                float(trace[i - 1]["pred_y"]),
            )

        analysis = analyze_frame(
            index=int(item["index"]),
            t_ms=float(item["t_ms"]),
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

    extra_meta = {
        "mode": mode,
        "fps": fps,
        "latency_ms": latency_ms,
        "rtt_ms": latency_ms * 2,
        "jitter_us": jitter_us,
        "frames": len(trace),
    }
    return emit_comparison_outputs(
        branch_dir,
        ref_frames,
        cand_frames,
        analyses,
        fps=fps,
        panel_scale=panel_scale,
        write_video=write_video,
        extra_meta=extra_meta,
    )


def print_summary(mode: str, summary: VideoSummary, report: dict[str, Any], wall_s: float) -> None:
    print(f"\n=== [{mode.upper()}] Video Fidelity Summary ({summary.frame_count} frames, {wall_s:.2f}s wall) ===")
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


async def run_branch(
    server: Any,
    client: Any,
    *,
    mode: str,
    branch_dir: Path,
    args: argparse.Namespace,
) -> tuple[VideoSummary, dict[str, Any]]:
    t0 = time.perf_counter()
    branch_dir.mkdir(parents=True, exist_ok=True)

    await client.release(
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
        },
    )

    client_done = await client.wait_signal("client_done", timeout_ms=240_000)
    assert client_done is not None, f"{mode}: timed out waiting for client_done"
    client_info = client_done.json()

    await client.cat_to_file(str(client_info["tar"]), branch_dir / "client_frames.tar")

    await server.release("render_refs", {"offsets": client_info["offsets"]})
    refs_done = await server.wait_signal("refs_done", timeout_ms=240_000)
    assert refs_done is not None, f"{mode}: timed out waiting for refs_done"
    server_info = refs_done.json()

    await server.cat_to_file(str(server_info["tar"]), branch_dir / "server_frames.tar")

    summary, report = analyze_branch_capture(
        branch_dir,
        mode=mode,
        fps=args.fps,
        latency_ms=args.latency_ms,
        jitter_us=args.jitter_us,
        panel_scale=args.panel_scale,
        write_video=not args.no_video,
    )
    print_summary(mode, summary, report, time.perf_counter() - t0)
    return summary, report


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
    p.add_argument("--frames", type=int, default=45)
    p.add_argument("--fps", type=int, default=30)
    p.add_argument("--delta-y", type=float, default=32.0)
    p.add_argument("--cursor-x", type=float, default=560.0)
    p.add_argument("--cursor-y", type=float, default=420.0)
    p.add_argument("--pre-frames", type=int, default=3)
    p.add_argument("--post-frames", type=int, default=10)
    p.add_argument(
        "--latency-ms",
        type=int,
        default=45,
        help="One-way virtual Ethernet latency in ms (RTT = 2x, default: 45).",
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
        help="Do not fail if buggy/fixed fidelity gate checks fail.",
    )
    return p.parse_args()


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
        stop_when="driver",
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
            await server.wait_signal("server_ready", timeout_ms=180_000)
            await server.wait_signal("render_refs", barrier=True, timeout_ms=60_000)
            await client.wait_signal("dispatch", barrier=True, timeout_ms=180_000)
            t_boot = time.perf_counter()

            snap: str | None = None
            if args.mode == "both":
                t_snap0 = time.perf_counter()
                snap = await c.snapshot("ready")
                print(
                    f"[setup] booted server + client Chromium in {t_boot - t0:.2f}s; "
                    f"snapshot={time.perf_counter() - t_snap0:.2f}s",
                    flush=True,
                )
            else:
                print(
                    f"[setup] booted server + client Chromium in {t_boot - t0:.2f}s",
                    flush=True,
                )

            modes = ["buggy", "fixed"] if args.mode == "both" else [args.mode]
            results: dict[str, VideoSummary] = {}

            for idx, mode in enumerate(modes):
                if idx > 0 and snap is not None:
                    t_r0 = time.perf_counter()
                    await c.restore(snap)
                    print(
                        f"\n[restore] rolled back both VMs to 'ready' in {(time.perf_counter() - t_r0) * 1000:.1f}ms",
                        flush=True,
                    )
                summary, _ = await run_branch(
                    server,
                    client,
                    mode=mode,
                    branch_dir=out_dir / mode,
                    args=args,
                )
                results[mode] = summary

            await server.release("done")
            await client.release("done")
            exit_res = await client.wait_exit(timeout_ms=30_000)
            assert exit_res["exit_code"] == 0, f"client exited with {exit_res}"

            run = await c.finish(verdict="passed")
            print(
                f"\nRecorded deterministic Rewind VM cluster {run['id']} ({run['verdict']}) "
                f"at {exit_res['cluster_ns'] / 1e6:.1f}ms VT ({time.perf_counter() - t0:.2f}s wall)",
                flush=True,
            )
            print(f"  Replay: rewind cluster replay {run['id']}")
            print(f"  Inspect: rewind open {run['id']}", flush=True)

            if not args.skip_assertions:
                if "buggy" in results:
                    b = results["buggy"]
                    assert b.artifact_frames > 0, f"buggy mode should flag scroll jank artifacts: {b}"
                    assert b.max_tile_diff32_pct >= 20.0, f"buggy mode should show localized tile error: {b}"
                    assert b.max_stale_ghost_pct >= 0.5, f"buggy mode should show stale-scroll ghosting: {b}"
                if "fixed" in results:
                    f = results["fixed"]
                    assert f.min_ssim >= 0.985, f"fixed mode min SSIM regressed: {f}"
                    assert f.max_tile_diff32_pct < 5.0, f"fixed mode tile diff regressed: {f}"
                    assert f.stutter_frames == 0, f"fixed mode had stutter frames: {f}"
                    assert f.artifact_frames == 0, f"fixed mode flagged artifact frames: {f}"
                if "buggy" in results and "fixed" in results:
                    print(
                        f"\n[PASS] Scroll jank caught in buggy mode "
                        f"(min SSIM {results['buggy'].min_ssim:.4f}, "
                        f"tile >32px {results['buggy'].max_tile_diff32_pct:.1f}%, "
                        f"ghost {results['buggy'].max_stale_ghost_pct:.2f}%, "
                        f"artifacts {results['buggy'].artifact_frames}/{results['buggy'].frame_count}) "
                        f"and eliminated in fixed mode "
                        f"(min SSIM {results['fixed'].min_ssim:.4f}, "
                        f"tile >32px {results['fixed'].max_tile_diff32_pct:.1f}%, "
                        f"artifacts {results['fixed'].artifact_frames}/{results['fixed'].frame_count}).",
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
