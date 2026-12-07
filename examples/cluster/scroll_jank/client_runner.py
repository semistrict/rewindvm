#!/usr/bin/env python3
"""In-guest client VM: drives a normal Chromium instance via Playwright over the virtual network.

Runs inside the `client` VM (10.0.0.2):
  1. Waits for the `server` VM (10.0.0.1:8000) to come up.
  2. Starts seatd + labwc on /dev/dri/card0 when `display=True` so Chromium paints
     deterministically into Rewind VM's framebuffer (or falls back to headless).
  3. Opens `http://10.0.0.1:8000/client`, waits for fonts + initial paint, and
     parks at `dispatch` so the host snapshots once.
  4. When released with a scenario payload (`buggy` or `fixed`), sends wheel
     scroll events on a fixed virtual tick cadence, freezes composed state
     across each lossless PNG capture so pixels and telemetry describe the exact
     same frame, records the independent intended wheel offset alongside client
     and server scroll telemetry, verifies scroll-sync convergence, packs
     `/tmp/client_frames.tar`, and parks at `client_done` carrying the archive
     metadata until the host extracts it and releases shutdown.
"""

from __future__ import annotations

import json
import math
import os
import shutil
import sys
import time
from pathlib import Path

sys.path.insert(0, "/build")
from guest_common import (
    bootstrap_playwright_env,
    chromium_launch_args,
    pack_dir_to_tar,
    rewind_barrier,
    start_wayland_compositor,
    wait_for_http,
)

bootstrap_playwright_env()
from playwright.sync_api import sync_playwright


def js_round_nonneg(val: float) -> int:
    """Matches JavaScript Math.round() for non-negative scroll offsets (half-up)."""
    return int(math.floor(val + 0.5))


def main() -> None:
    server_url = os.environ.get("SERVER_URL", "http://10.0.0.1:8000")
    width = int(os.environ.get("VIEWPORT_W", "960"))
    height = int(os.environ.get("VIEWPORT_H", "720"))

    print(f"CLIENT_WAITING_FOR_SERVER:{server_url}", flush=True)
    wait_for_http(f"{server_url}/api/health", timeout_s=120.0)
    print("SERVER_REACHABLE", flush=True)

    wl_procs, wl_env = start_wayland_compositor()
    if wl_env:
        os.environ.update(wl_env)

    chromium_args = chromium_launch_args(width, height, wayland=bool(wl_env))

    with sync_playwright() as p:
        browser = p.chromium.launch(
            channel="chromium",
            headless=not bool(wl_env),
            args=chromium_args,
        )
        context = browser.new_context(
            viewport={"width": width, "height": height},
            device_scale_factor=1,
        )
        page = context.new_page()
        page.goto(f"{server_url}/client?mode=buggy", wait_until="networkidle", timeout=30_000)
        page.evaluate("() => window.__scrollClient.waitReady()")
        print("CLIENT_CHROMIUM_READY", flush=True)

        cfg = rewind_barrier("dispatch")
        if isinstance(cfg, str):
            cfg = json.loads(cfg) if cfg.strip() else {}
        cfg = cfg or {}
        mode = str(cfg.get("mode", "buggy"))
        frames = int(cfg.get("frames", 36))
        fps = int(cfg.get("fps", 10))
        delta_y = float(cfg.get("delta_y", 36.0))
        cursor_x = float(cfg.get("cursor_x", 560.0))
        cursor_y = float(cfg.get("cursor_y", 420.0))
        pre_frames = int(cfg.get("pre_frames", 3))
        post_frames = int(cfg.get("post_frames", 8))
        doc_max_scroll_y = int(cfg.get("max_scroll_y", 2000))

        page.evaluate(
            "(m) => { window.__scrollClient.setMode(m); return window.__scrollClient.waitPaint(); }",
            mode,
        )
        page.mouse.move(cursor_x, cursor_y)

        out_dir = Path("/tmp/client_out")
        if out_dir.exists():
            shutil.rmtree(out_dir)
        out_dir.mkdir(parents=True, exist_ok=True)

        tick_s = 1.0 / max(1, fps)
        tick_ms = tick_s * 1000.0
        t0 = time.monotonic()
        trace: list[dict[str, object]] = []
        active_end = max(pre_frames, frames - post_frames)
        expected_y_f = 0.0
        missed_deadlines = 0
        max_tick_overrun_ms = 0.0
        wheel_dispatch_ms: list[float] = []

        for i in range(frames):
            target_t = t0 + i * tick_s
            now = time.monotonic()
            if target_t > now:
                time.sleep(target_t - now)
                now = time.monotonic()
            overrun_ms = max(0.0, (now - target_t) * 1000.0)
            if overrun_ms > max_tick_overrun_ms:
                max_tick_overrun_ms = overrun_ms
            if i > 0 and overrun_ms > (tick_ms * 0.1):
                missed_deadlines += 1

            dy = delta_y if pre_frames <= i < active_end else 0.0
            if dy != 0.0:
                expected_y_f = max(0.0, min(float(doc_max_scroll_y), expected_y_f + dy))
                wheel_dispatch_ms.append(round((time.monotonic() - t0) * 1000.0, 2))
                page.mouse.wheel(0, dy)
            expected_y = js_round_nonneg(expected_y_f)

            # Freeze composed state across the PNG capture so pixels and telemetry
            # always describe the exact same rendered frame.
            st = page.evaluate("() => window.__scrollClient.beginCapture()")
            t_ms = (time.monotonic() - t0) * 1000.0
            frame_name = f"frame_{i:04d}.png"
            try:
                page.screenshot(path=str(out_dir / frame_name), type="png")
            finally:
                page.evaluate("() => window.__scrollClient.endCapture()")

            trace.append(
                {
                    "index": i,
                    "file": frame_name,
                    "t_ms": round(t_ms, 2),
                    "expected_x": 0,
                    "expected_y": expected_y,
                    "pred_x": int(st["predX"]),
                    "pred_y": int(st["predY"]),
                    "srv_x": int(st["srvX"]),
                    "srv_y": int(st["srvY"]),
                    "frame_seq": int(st["frameSeq"]),
                    "req_seq": int(st["reqSeq"]),
                    "acked_seq": int(st["ackedSeq"]),
                    "failed_syncs": int(st["failedSyncs"]),
                    "layer_count": int(st["layerCount"]),
                }
            )

        max_wheel_interval_err_ms = 0.0
        for prev_ms, curr_ms in zip(wheel_dispatch_ms, wheel_dispatch_ms[1:]):
            err = abs((curr_ms - prev_ms) - tick_ms)
            if err > max_wheel_interval_err_ms:
                max_wheel_interval_err_ms = err

        settled = page.evaluate("() => window.__scrollClient.waitSyncSettled(5000)")
        final_expected_y = js_round_nonneg(expected_y_f)
        sync_summary = {
            "req_seq": int(settled["reqSeq"]),
            "acked_seq": int(settled["ackedSeq"]),
            "failed_syncs": int(settled["failedSyncs"]),
            "last_sync_error": settled["lastSyncError"],
            "final_pred_y": int(settled["predY"]),
            "final_srv_y": int(settled["srvY"]),
            "final_expected_y": final_expected_y,
            "missed_deadlines": missed_deadlines,
            "max_tick_overrun_ms": round(max_tick_overrun_ms, 2),
            "max_wheel_interval_err_ms": round(max_wheel_interval_err_ms, 2),
            "wheel_dispatch_ms": wheel_dispatch_ms,
        }
        (out_dir / "trace.json").write_text(json.dumps(trace, indent=2), encoding="utf-8")
        (out_dir / "sync.json").write_text(json.dumps(sync_summary, indent=2), encoding="utf-8")

        tar_path = Path("/tmp/client_frames.tar")
        pack_dir_to_tar(out_dir, tar_path)

        unique_offsets = sorted(
            {(int(item["expected_x"]), int(item["expected_y"])) for item in trace}
            | {(int(item["srv_x"]), int(item["srv_y"])) for item in trace}
        )
        print(
            f"CLIENT_CAPTURED:mode={mode} frames={frames} unique_offsets={len(unique_offsets)} "
            f"missed_deadlines={missed_deadlines} acked={sync_summary['acked_seq']}/{sync_summary['req_seq']} "
            f"final_srv_y={sync_summary['final_srv_y']}",
            flush=True,
        )
        rewind_barrier(
            "client_done",
            {
                "mode": mode,
                "frames": frames,
                "tar": str(tar_path),
                "offsets": [[ox, oy] for ox, oy in unique_offsets],
                "sync": sync_summary,
            },
        )
        browser.close()

    for proc in reversed(wl_procs):
        proc.terminate()


if __name__ == "__main__":
    main()
