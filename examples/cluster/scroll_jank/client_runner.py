#!/usr/bin/env python3
"""In-guest client VM: drives a normal Chromium instance via Playwright over the virtual network.

Runs inside the `client` VM (10.0.0.2):
  1. Waits for the `server` VM (10.0.0.1:8000) to come up.
  2. Starts seatd + labwc on /dev/dri/card0 when `display=True` so Chromium paints
     deterministically into Rewind VM's framebuffer (or falls back to headless).
  3. Opens `http://10.0.0.1:8000/client`, waits for fonts + initial paint, and
     parks at `http://rewind/barrier/dispatch` so the host snapshots once.
  4. When released with a scenario payload (`buggy` or `fixed`), sends wheel
     scroll events at each virtual frame tick, captures lossless client PNGs and
     scroll-state telemetry (`predY`, `srvY`, `frameSeq`), packs `/tmp/client_frames.tar`,
     signals `client_done`, and parks at `done` until the host pulls the archive.
"""

from __future__ import annotations

import json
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
    rewind_signal,
    start_wayland_compositor,
    wait_for_http,
)

bootstrap_playwright_env()
from playwright.sync_api import sync_playwright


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
        page.evaluate(
            "() => document.fonts.ready.then(() => window.__scrollClient.waitPaint())"
        )
        print("CLIENT_CHROMIUM_READY", flush=True)

        dispatch_raw = rewind_barrier("dispatch")
        cfg = json.loads(dispatch_raw) if dispatch_raw.strip() else {}
        mode = str(cfg.get("mode", "buggy"))
        frames = int(cfg.get("frames", 45))
        fps = int(cfg.get("fps", 30))
        delta_y = float(cfg.get("delta_y", 32.0))
        cursor_x = float(cfg.get("cursor_x", 560.0))
        cursor_y = float(cfg.get("cursor_y", 420.0))
        pre_frames = int(cfg.get("pre_frames", 3))
        post_frames = int(cfg.get("post_frames", 10))

        page.evaluate("(m) => { window.__scrollClient.setMode(m); return window.__scrollClient.waitPaint(); }", mode)
        page.mouse.move(cursor_x, cursor_y)

        out_dir = Path("/tmp/client_out")
        if out_dir.exists():
            shutil.rmtree(out_dir)
        out_dir.mkdir(parents=True, exist_ok=True)

        tick_s = 1.0 / max(1, fps)
        t0 = time.monotonic()
        trace: list[dict[str, object]] = []
        active_end = max(pre_frames, frames - post_frames)

        for i in range(frames):
            target_t = t0 + i * tick_s
            now = time.monotonic()
            if target_t > now:
                time.sleep(target_t - now)

            dy = delta_y if pre_frames <= i < active_end else 0.0
            if dy != 0.0:
                page.mouse.wheel(0, dy)

            # Wait one animation frame so optimistic client scroll paints immediately
            # while the /api/scroll HTTP request is still crossing the virtual switch.
            page.evaluate("() => new Promise(r => requestAnimationFrame(r))")
            t_ms = (time.monotonic() - t0) * 1000.0
            frame_name = f"frame_{i:04d}.png"
            page.screenshot(path=str(out_dir / frame_name), type="png")
            st = page.evaluate("() => window.__scrollClient.getState()")

            trace.append(
                {
                    "index": i,
                    "file": frame_name,
                    "t_ms": round(t_ms, 2),
                    "pred_x": int(st["predX"]),
                    "pred_y": int(st["predY"]),
                    "srv_x": int(st["srvX"]),
                    "srv_y": int(st["srvY"]),
                    "frame_seq": int(st["frameSeq"]),
                    "layer_count": int(st["layerCount"]),
                }
            )

        (out_dir / "trace.json").write_text(json.dumps(trace, indent=2), encoding="utf-8")
        tar_path = Path("/tmp/client_frames.tar")
        pack_dir_to_tar(out_dir, tar_path)

        unique_offsets = sorted(
            {
                (int(item["pred_x"]), int(item["pred_y"]))
                for item in trace
            }
            | {
                (int(item["srv_x"]), int(item["srv_y"]))
                for item in trace
            }
        )
        print(
            f"CLIENT_CAPTURED:mode={mode} frames={frames} unique_offsets={len(unique_offsets)}",
            flush=True,
        )
        rewind_signal(
            "client_done",
            {
                "mode": mode,
                "frames": frames,
                "tar": str(tar_path),
                "offsets": [[ox, oy] for ox, oy in unique_offsets],
            },
        )

        rewind_barrier("done")
        browser.close()

    for proc in reversed(wl_procs):
        proc.terminate()


if __name__ == "__main__":
    main()
