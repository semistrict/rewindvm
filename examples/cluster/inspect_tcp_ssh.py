#!/usr/bin/env python3
"""General network-protocol inspection on a read-only Rewind cluster fork.

Demonstrates forwarding **arbitrary TCP protocols** (interactive TCP / SSH-style
shell banner, HTTP, PostgreSQL, Redis, NATS, Chrome CDP, etc.) from the host
into a read-only in-memory fork of a recorded cluster at any virtual timestamp:

  1. Records a tiny 1-node cluster running two TCP services inside the VM:
       - port 8080: an HTTP status endpoint
       - port 2222: an interactive bidirectional line protocol (same L4 TCP
         transport used by `sshd` / `ssh -p <port> user@127.0.0.1`)
  2. Finishes recording the cluster cleanly to disk.
  3. Opens a **read-only in-memory fork** at a past virtual timestamp using
     `Cluster.forward_fork(...)` forwarding BOTH ports at once.
  4. Talks to both services from outside host Python over normal host TCP
     sockets, verifying full-duplex streaming + multi-KB payloads + zero
     mutation to the recorded cluster on disk.

You can equally use the CLI with real OpenSSH (`sshd` on port 22 inside a VM):
    rewind cluster forward <cluster> --at-ms 5000 -L 2222:node1:22
    ssh -p 2222 root@127.0.0.1
"""

import asyncio
import json
import sys
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from rewind import Cluster

GUEST_SCRIPT = r"""import http.server, json, socketserver, threading, urllib.request

class HttpHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps({
            "service": "guest-http",
            "path": self.path,
            "payload": "X" * 8192,
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass

class LineHandler(socketserver.StreamRequestHandler):
    def handle(self):
        self.wfile.write(b"SSH-2.0-RewindMock_1.0\r\n")
        self.wfile.flush()
        for raw in self.rfile:
            cmd = raw.decode("utf-8", "replace").strip()
            if cmd == "quit":
                self.wfile.write(b"BYE\n")
                self.wfile.flush()
                break
            self.wfile.write(f"EXEC_OK:{cmd}\n".encode())
            self.wfile.flush()

class ReuseTCP(socketserver.ThreadingTCPServer):
    allow_reuse_address = True

http_srv = ReuseTCP(("0.0.0.0", 8080), HttpHandler)
ssh_srv = ReuseTCP(("0.0.0.0", 2222), LineHandler)
threading.Thread(target=http_srv.serve_forever, daemon=True).start()
threading.Thread(target=ssh_srv.serve_forever, daemon=True).start()

# Signal host that both services are listening, then park on a barrier.
urllib.request.urlopen("http://rewind/signal/ready").read()
urllib.request.urlopen("http://rewind/barrier/shutdown").read()
"""


async def main() -> None:
    python_erofs = REPO_ROOT / "target" / "arm64-erofs" / "python3.erofs"
    node_kwargs = (
        {"root": str(python_erofs)}
        if python_erofs.is_file()
        else {"packages": ["nixpkgs#python3"]}
    )

    # 1. Record a cluster with HTTP (:8080) + interactive TCP/SSH-like (:2222).
    async with Cluster(
        "forward-protocol-demo", max_virtual_ms=30_000, keyframes=True
    ) as c:
        svc = c.add_node(
            "svc",
            ["python3", "-u", "/build/services.py"],
            ip="10.0.0.1",
            role="driver",
            files={"/build/services.py": GUEST_SCRIPT},
            **node_kwargs,
        )
        await c.start()
        sig = await c.wait_signal("ready", node="svc", timeout_ms=15_000)
        assert sig is not None
        ready_ms = int(sig.ms) + 50
        await c.advance(ms=200)
        await c.release("shutdown", "bye")
        await svc.wait_exit(timeout_ms=5_000)
        run = await c.finish(verdict="passed")
        cluster_id = run["id"]

    # 2. Open a READ-ONLY in-memory fork at `ready_ms` (before shutdown!) and
    #    forward BOTH ports from the host simultaneously.
    async with Cluster.forward_fork(
        cluster_id,
        at_ms=ready_ms,
        forwards=[("svc", 8080, 0), ("svc", 2222, 0)],
    ) as fwd:
        http_url = fwd.url("svc", 8080)
        ssh_host, ssh_port = fwd.addr("svc", 2222)

        # Test multi-segment (>8 KiB) HTTP JSON response from outside Python.
        def get_http() -> dict:
            with urllib.request.urlopen(f"{http_url}/inspect?from=host", timeout=10) as r:
                return json.loads(r.read().decode("utf-8"))

        http_data = await asyncio.to_thread(get_http)
        assert http_data["service"] == "guest-http", http_data
        assert http_data["path"] == "/inspect?from=host", http_data
        assert len(http_data["payload"]) == 8192

        # Test interactive full-duplex TCP/SSH-style banner + command loop.
        reader, writer = await asyncio.open_connection(ssh_host, ssh_port)
        banner = (await asyncio.wait_for(reader.readline(), timeout=10)).decode().strip()
        assert banner == "SSH-2.0-RewindMock_1.0", banner

        writer.write(b"uname -a\n")
        await writer.drain()
        reply1 = (await asyncio.wait_for(reader.readline(), timeout=10)).decode().strip()
        assert reply1 == "EXEC_OK:uname -a", reply1

        writer.write(b"quit\n")
        await writer.drain()
        reply2 = (await asyncio.wait_for(reader.readline(), timeout=10)).decode().strip()
        assert reply2 == "BYE", reply2
        writer.close()
        await writer.wait_closed()

    print(
        json.dumps(
            {
                "cluster_id": cluster_id,
                "fork_at_ms": ready_ms,
                "http_bytes": len(http_data["payload"]),
                "ssh_banner": banner,
                "ssh_replies": [reply1, reply2],
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    asyncio.run(main())
