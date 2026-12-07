"""Shared in-guest helpers for the Rewind VM scroll-jank Playwright nodes."""

from __future__ import annotations

import asyncio
import glob
import os
import shutil
import site
import subprocess
import sys
import tarfile
import threading
import time
import urllib.request
from pathlib import Path
from typing import Any

_BUILD_DIR = Path(__file__).resolve().parent


def _ensure_rewind_guest_sdk() -> Any:
    """Unpacks staged `/build/rewind__*.py` SDK modules and imports `rewind.guest`."""
    pkg_dir = _BUILD_DIR / "rewind"
    if not pkg_dir.exists():
        pkg_dir.mkdir(exist_ok=True)
        for src in sorted(_BUILD_DIR.glob("rewind__*.py")):
            (pkg_dir / src.name.removeprefix("rewind__")).write_bytes(src.read_bytes())
    if str(_BUILD_DIR) not in sys.path:
        sys.path.insert(0, str(_BUILD_DIR))
    from rewind import guest  # type: ignore[import-not-found]

    return guest


def _run_coro_sync(coro: Any) -> Any:
    """Runs an async SDK coroutine safely even inside Playwright's greenlet loop."""
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return asyncio.run(coro)

    outcome: dict[str, Any] = {}

    def _worker() -> None:
        try:
            outcome["value"] = asyncio.run(coro)
        except BaseException as exc:
            outcome["error"] = exc

    thread = threading.Thread(target=_worker, daemon=True)
    thread.start()
    thread.join()
    if "error" in outcome:
        raise outcome["error"]
    return outcome.get("value")


def bootstrap_playwright_env() -> None:
    """Adds Nix site-packages and auto-discovers Playwright browsers when needed."""
    try:
        import playwright  # noqa: F401
    except ImportError:
        for sp in sorted(glob.glob("/nix/store/*/lib/python*/site-packages")):
            if os.path.isdir(sp):
                site.addsitedir(sp)

    if not os.environ.get("PLAYWRIGHT_BROWSERS_PATH"):
        for cand in [
            "/opt/pw-browsers",
            *sorted(glob.glob("/nix/store/*-playwright-browsers*")),
        ]:
            if os.path.isdir(cand):
                os.environ["PLAYWRIGHT_BROWSERS_PATH"] = cand
                break

    if not os.environ.get("FONTCONFIG_FILE") and not os.path.exists("/etc/fonts/fonts.conf"):
        for cand in sorted(glob.glob("/nix/store/*-fontconfig-*/etc/fonts/fonts.conf")):
            if os.path.isfile(cand):
                os.environ["FONTCONFIG_FILE"] = cand
                break


def rewind_signal(name: str, payload: Any = None, *, timeout: float = 30.0) -> Any:
    guest = _ensure_rewind_guest_sdk()
    return _run_coro_sync(guest.signal(name, payload, timeout=timeout))


def rewind_barrier(name: str, payload: Any = None, *, timeout: float | None = 300.0) -> Any:
    guest = _ensure_rewind_guest_sdk()
    return _run_coro_sync(guest.barrier(name, payload, timeout=timeout))


def wait_for_http(url: str, timeout_s: float = 120.0) -> None:
    deadline = time.monotonic() + timeout_s
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=3.0) as resp:
                if 200 <= resp.status < 500:
                    return
        except Exception as exc:
            last_err = exc
        time.sleep(0.25)
    raise RuntimeError(f"timed out waiting for {url}: {last_err}")


def start_wayland_compositor() -> tuple[list[subprocess.Popen], dict[str, str]]:
    """Starts seatd and labwc on /dev/dri/card0 when a paravirtual display is present."""
    if not os.path.exists("/dev/dri/card0"):
        return [], {}
    seatd_bin = shutil.which("seatd")
    labwc_bin = shutil.which("labwc")
    if not seatd_bin or not labwc_bin:
        return [], {}

    os.makedirs("/run", exist_ok=True)
    xdg_dir = "/tmp/xdg"
    os.makedirs(xdg_dir, mode=0o700, exist_ok=True)
    os.chmod(xdg_dir, 0o700)

    cfg_dir = "/tmp/labwc-cfg"
    os.makedirs(cfg_dir, exist_ok=True)
    shutil.copyfile("/build/labwc-rc.xml", f"{cfg_dir}/rc.xml")

    procs: list[subprocess.Popen] = []
    seatd_sock = "/run/seatd.sock"
    if os.path.exists(seatd_sock):
        os.unlink(seatd_sock)
    seatd_log = open("/tmp/seatd.log", "wb")
    procs.append(
        subprocess.Popen([seatd_bin, "-l", "error"], stdout=seatd_log, stderr=seatd_log)
    )
    deadline = time.monotonic() + 10.0
    while not os.path.exists(seatd_sock) and time.monotonic() < deadline:
        time.sleep(0.02)
    if not os.path.exists(seatd_sock):
        raise RuntimeError("seatd did not create /run/seatd.sock")

    wl_env = os.environ.copy()
    wl_env.update(
        {
            "XDG_RUNTIME_DIR": xdg_dir,
            "LIBSEAT_BACKEND": "seatd",
            "SEATD_SOCK": seatd_sock,
            "WLR_BACKENDS": "drm",
            "WLR_RENDERER": "pixman",
            "WLR_LIBINPUT_NO_DEVICES": "1",
            "WLR_DRM_DEVICES": "/dev/dri/card0",
            "WLR_NO_HARDWARE_CURSORS": "1",
        }
    )
    labwc_log = open("/tmp/labwc.log", "wb")
    procs.append(
        subprocess.Popen(
            [labwc_bin, "-C", cfg_dir],
            env=wl_env,
            stdout=labwc_log,
            stderr=labwc_log,
        )
    )

    wl_sock = None
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        for entry in sorted(os.listdir(xdg_dir)):
            if entry.startswith("wayland-") and not entry.endswith(".lock"):
                wl_sock = entry
                break
        if wl_sock:
            break
        if procs[-1].poll() is not None:
            labwc_log.flush()
            log_text = Path("/tmp/labwc.log").read_text(errors="replace")
            raise RuntimeError(f"labwc exited early: {log_text}")
        time.sleep(0.05)
    if not wl_sock:
        raise RuntimeError("timed out waiting for labwc Wayland socket")

    print(f"WAYLAND_READY:{wl_sock}", flush=True)
    return procs, {"XDG_RUNTIME_DIR": xdg_dir, "WAYLAND_DISPLAY": wl_sock}


def chromium_launch_args(width: int, height: int, wayland: bool) -> list[str]:
    args = [
        "--no-sandbox",
        "--disable-setuid-sandbox",
        "--disable-dev-shm-usage",
        "--disable-gpu",
        "--disable-background-timer-throttling",
        "--disable-renderer-backgrounding",
        "--font-render-hinting=none",
    ]
    if wayland:
        args.extend(
            [
                "--ozone-platform=wayland",
                f"--window-size={width},{height}",
                "--start-maximized",
            ]
        )
    return args


def pack_dir_to_tar(src_dir: Path, tar_path: Path) -> None:
    tmp_path = tar_path.with_suffix(".tar.tmp")
    with tarfile.open(tmp_path, "w") as tf:
        for item in sorted(src_dir.iterdir()):
            if item.is_file():
                tf.add(item, arcname=item.name)
    os.replace(tmp_path, tar_path)
