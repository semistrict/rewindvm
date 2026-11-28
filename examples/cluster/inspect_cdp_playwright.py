#!/usr/bin/env python3
"""Inspect Chrome DevTools Protocol (CDP) inside a recorded Rewind VM cluster
from **outside host Python using Playwright**, inside a read-only in-memory fork.

Because `rewind cluster forward` bridges arbitrary TCP ports into an ephemeral
read-only fork of any recorded cluster at any virtual timestamp `at_ms`:
  - The original recorded cluster on disk is never modified.
  - Multiple protocols can be forwarded simultaneously on the exact same fork
    (e.g., Chrome CDP `desktop:9222`, Umami HTTP `app:3000`, PostgreSQL `db:5432`).
  - Outside Playwright connects straight over CDP (`connect_over_cdp`) to inspect
    the live DOM, form values, cookies, localStorage, console, and JS state at
    that exact historical millisecond.

Run with `uv` (no manual virtualenv needed):
    uv run --with playwright python3 examples/cluster/inspect_cdp_playwright.py <cluster_id> --at-ms 6900

Or pass `--record` to record a fresh 3-VM Wayland Chromium cluster first and
then immediately inspect it in a read-only fork via outside Playwright!
"""

import argparse
import asyncio
import json
import os
import sys
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from rewind import Cluster


async def inspect_cluster_cdp(cluster_id: str, at_ms: int, cdp_port: int, app_port: int) -> dict:
    from playwright.async_api import async_playwright

    forwards = [
        ("desktop", cdp_port, 0),
        ("app", app_port, 0),
    ]
    async with Cluster.forward_fork(cluster_id, at_ms=at_ms, forwards=forwards) as fwd:
        cdp_url = fwd.url("desktop", cdp_port)
        app_url = fwd.url("app", app_port)
        print(
            f"[forward] read-only fork of {fwd.cluster} at {fwd.at_ms}ms VT:\n"
            f"  CDP (desktop:{cdp_port}) -> {cdp_url}\n"
            f"  HTTP (app:{app_port})    -> {app_url}",
            flush=True,
        )

        # 1. Verify raw HTTP protocol forwarding on `app:3000` in the same fork.
        def fetch_json(url: str) -> object:
            with urllib.request.urlopen(url, timeout=15) as r:
                return json.loads(r.read().decode("utf-8"))

        heartbeat = await asyncio.to_thread(fetch_json, f"{app_url}/api/heartbeat")
        cdp_version = await asyncio.to_thread(fetch_json, f"{cdp_url}/json/version")
        print(f"[http] app heartbeat: {heartbeat}", flush=True)
        print(f"[cdp]  browser:       {cdp_version.get('Browser')}", flush=True)

        # 2. Connect real outside Playwright directly over CDP into the forked VM!
        async with async_playwright() as p:
            browser = await p.chromium.connect_over_cdp(cdp_url)
            try:
                pages = [pg for ctx in browser.contexts for pg in ctx.pages]
                assert pages, "no open pages found in forked Chromium"
                page = pages[0]
                title = await page.title()
                url = page.url
                ready_state = await page.evaluate("document.readyState")
                inputs = await page.evaluate(
                    """() => Array.from(document.querySelectorAll('input')).map(el => ({
                        name: el.name || el.id || null,
                        type: el.type,
                        value: el.type === 'password' ? '*'.repeat(el.value.length) : el.value
                    }))"""
                )
                headings = await page.evaluate(
                    "() => Array.from(document.querySelectorAll('h1,h2,h3,button')).map(e => e.innerText.trim()).filter(Boolean)"
                )
                cookies = await browser.contexts[0].cookies()
                result = {
                    "cluster": fwd.cluster,
                    "at_ms": fwd.at_ms,
                    "read_only_fork": True,
                    "app_heartbeat": heartbeat,
                    "cdp_browser": cdp_version.get("Browser"),
                    "page_url": url,
                    "page_title": title,
                    "ready_state": ready_state,
                    "inputs": inputs,
                    "headings_and_buttons": headings,
                    "cookie_names": [c["name"] for c in cookies],
                }
            finally:
                await browser.close()

        print("\n=== PLAYWRIGHT CDP INSPECTION RESULT ===")
        print(json.dumps(result, indent=2))
        return result


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Inspect a recorded Rewind Chromium VM via outside Playwright over CDP in a read-only fork."
    )
    parser.add_argument("cluster", help="Recorded cluster id, prefix, name, or @N.")
    parser.add_argument(
        "--at-ms",
        type=int,
        default=6900,
        help="Virtual timestamp (ms) at which to open the read-only fork (default: 6900).",
    )
    parser.add_argument(
        "--cdp-port",
        type=int,
        default=9222,
        help="Guest Chromium remote debugging port (default: 9222).",
    )
    parser.add_argument(
        "--app-port",
        type=int,
        default=3000,
        help="Guest app HTTP port to forward alongside CDP (default: 3000).",
    )
    args = parser.parse_args()
    asyncio.run(inspect_cluster_cdp(args.cluster, args.at_ms, args.cdp_port, args.app_port))


if __name__ == "__main__":
    main()
