#!/usr/bin/env python3
"""Inspect Chrome DevTools Protocol (CDP) inside a recorded Rewind VM cluster
from **outside host Python using Playwright**, inside a read-only in-memory fork.

Uses Rewind's gRPC ``ClusterService`` + bidirectional ``Tunnel`` stream:
  - The original recorded cluster on disk is never modified.
  - Direct Python streams (``session.open_connection("app", 3000)``) require
    zero local TCP ports.
  - External tools that require a TCP URL (like Playwright's
    ``connect_over_cdp``) attach via ``async with session.local_proxy(...)``,
    which tunnels every connection straight over gRPC ``Tunnel``.

Run with ``uv``:
    uv run --with grpclib --with protobuf --with playwright python3 examples/cluster/inspect_cdp_playwright.py <cluster_id> --at-ms 5500
"""

import argparse
import asyncio
import json
import sys
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from rewind import Cluster


async def http_get_json_over_stream(session, node: str, port: int, path: str) -> object:
    """Zero-port HTTP GET directly over a gRPC bidirectional stream."""
    reader, writer = await session.open_connection(node, port)
    try:
        req = (
            f"GET {path} HTTP/1.0\r\n"
            f"Host: {node}:{port}\r\n"
            f"Connection: close\r\n\r\n"
        ).encode("ascii")
        writer.write(req)
        await writer.drain()
        raw = await asyncio.wait_for(reader.read(), timeout=15)
        head, body = raw.split(b"\r\n\r\n", 1)
        if b"transfer-encoding: chunked" in head.lower():
            out = bytearray()
            pos = 0
            while pos < len(body):
                nl = body.find(b"\r\n", pos)
                if nl == -1:
                    break
                size = int(body[pos:nl].split(b";", 1)[0], 16)
                pos = nl + 2
                if size == 0:
                    break
                out.extend(body[pos : pos + size])
                pos += size + 2
            body = bytes(out)
        return json.loads(body.decode("utf-8"))
    finally:
        writer.close()
        await writer.wait_closed()


async def inspect_cluster_cdp(
    cluster_id: str, at_ms: int, cdp_port: int, app_port: int
) -> dict:
    from playwright.async_api import async_playwright

    # Zero-port read-only fork over gRPC:
    async with Cluster.inspect(cluster_id, at_ms=at_ms) as session:
        # 1. Inspect `app:3000` directly over a zero-port Python gRPC stream!
        heartbeat = await http_get_json_over_stream(
            session, "app", app_port, "/api/heartbeat"
        )
        print(
            f"[inspect] read-only fork of {session.cluster} at {session.at_ms}ms VT "
            f"(nodes: {', '.join(session.nodes)})",
            flush=True,
        )
        print(f"[stream]  app:{app_port} heartbeat (zero TCP ports): {heartbeat}", flush=True)

        # 2. Wrap `desktop:9222` in an ephemeral loopback proxy backed by the
        #    same gRPC Tunnel so outside Playwright can `connect_over_cdp`.
        async with session.local_proxy("desktop", cdp_port) as cdp:
            def fetch_json(url: str) -> object:
                with urllib.request.urlopen(url, timeout=15) as r:
                    return json.loads(r.read().decode("utf-8"))

            cdp_version = await asyncio.to_thread(
                fetch_json, f"{cdp.url}/json/version"
            )
            print(f"[cdp]     browser: {cdp_version.get('Browser')} via {cdp.url}", flush=True)

            async with async_playwright() as p:
                browser = await p.chromium.connect_over_cdp(cdp.url)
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
                        "cluster": session.cluster,
                        "at_ms": session.at_ms,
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
        default=5500,
        help="Virtual timestamp (ms) at which to open the read-only fork (default: 5500).",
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
        help="Guest app HTTP port to inspect over a zero-port gRPC stream (default: 3000).",
    )
    args = parser.parse_args()
    asyncio.run(
        inspect_cluster_cdp(args.cluster, args.at_ms, args.cdp_port, args.app_port)
    )


if __name__ == "__main__":
    main()
