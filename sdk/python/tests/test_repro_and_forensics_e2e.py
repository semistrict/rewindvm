import asyncio
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from tests.test_cluster_paths import _import_cluster


def _e2e_prereqs():
    if not os.path.exists("/dev/kvm"):
        return None
    rewind_bin = os.environ.get("REWIND_BIN")
    kernel = os.environ.get("REWIND_KERNEL")
    initrd = os.environ.get("REWIND_INITRD")
    if not (rewind_bin and kernel and initrd):
        return None
    if not (os.path.isfile(rewind_bin) and os.path.isfile(kernel) and os.path.isfile(initrd)):
        return None
    return rewind_bin


class ReproAndForensicsUnitTests(unittest.TestCase):
    def setUp(self) -> None:
        self.cluster_mod, self._saved = _import_cluster()
        if self._saved is not None:
            self.addCleanup(self._restore_modules)

    def _restore_modules(self) -> None:
        assert self._saved is not None
        for name, prev in self._saved.items():
            if prev is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = prev

    def test_sdk_wires_repro_out_replay_minimize_and_inspect_keep_alive(self) -> None:
        captured: dict[str, object] = {}

        class _FakeStub:
            async def Explore(self, req):
                captured["explore"] = json.loads(req.params_json)
                return SimpleNamespace(json=json.dumps({"reproducer_path": "/tmp/r.json"}))

            async def ReplayReproducer(self, req):
                captured["replay"] = (req.path, req.record, req.wall_timeout_ms)
                return SimpleNamespace(json=json.dumps({"reproduced": True}))

            async def MinimizeReproducer(self, req):
                captured["minimize"] = (req.path, req.out_path, req.jobs, req.max_trials, req.record)
                return SimpleNamespace(json=json.dumps({"minimized_steps": 1}))

            async def OpenInspection(self, req):
                captured["inspect"] = (req.at_ms, req.keep_alive)
                return SimpleNamespace(
                    id=7,
                    cluster="abcd",
                    at_ms=req.at_ms,
                    read_only_fork=True,
                    nodes=["svc"],
                    forwards=[],
                )

        class _FakeGrpc:
            is_local_target = True

            async def invoke(self, fn):
                return await fn(_FakeStub())

        c = self.cluster_mod.Cluster.__new__(self.cluster_mod.Cluster)
        c._grpc = _FakeGrpc()
        c._seed = 0
        c._epoch = None
        c._resolve_cluster = lambda ref: ref

        asyncio.run(c.explore(spec_path="cluster.json", repro_out="/tmp/r.json"))
        self.assertEqual(captured["explore"]["repro_out"], "/tmp/r.json")

        rep = asyncio.run(c.replay_reproducer("/tmp/r.json", record=True, wall_timeout_ms=5000))
        self.assertTrue(rep["reproduced"])
        self.assertEqual(captured["replay"], ("/tmp/r.json", True, 5000))

        mrep = asyncio.run(
            c.minimize_reproducer("/tmp/r.json", out_path="/tmp/min.json", jobs=2, max_trials=16, record=True)
        )
        self.assertEqual(mrep["minimized_steps"], 1)
        self.assertEqual(captured["minimize"], ("/tmp/r.json", "/tmp/min.json", 2, 16, True))

        ins = asyncio.run(c.inspect_start(at_ms=500, cluster="abcd", keep_alive=True))
        self.assertEqual(ins["id"], 7)
        self.assertEqual(captured["inspect"], (500, True))


class ReproAndForensicsE2ETest(unittest.TestCase):
    def test_export_replay_minimize_branch_meta_and_inspect_keep_alive(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        from rewind import Cluster

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-repro-") as tmp:
                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = tmp
                try:
                    repro_path = os.path.join(tmp, "raw-repro.json")
                    min_path = os.path.join(tmp, "min-repro.json")

                    # 1. Explore with --repro-out (no inline minimize), then replay-repro
                    #    and standalone minimize via SDK and CLI.
                    c = Cluster(
                        "repro-e2e",
                        mem_mib=128,
                        cores=1,
                        max_virtual_ms=2_000,
                        stop_when="driver",
                        seed=5,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node(
                        "svc",
                        ip="10.0.0.1",
                        role="service",
                        command=[
                            "/bin/sh",
                            "-c",
                            "while true; do /rewind/tools/bin/nc -l -p 8080 -e /bin/sh -c 'echo pong-keepalive'; done",
                        ],
                    )
                    c.add_node(
                        "drv",
                        ip="10.0.0.2",
                        role="driver",
                        command=["/bin/sh", "-c", "sleep 0.25 && exit 3"],
                    )
                    async with c:
                        exp = await c.explore(
                            mode="flat",
                            branches=2,
                            jobs=1,
                            warm_ms=100,
                            warm_cache=False,
                            nemesis=False,
                            repro_out=repro_path,
                            record_failure=True,
                        )
                        self.assertEqual(exp["reproducer_path"], repro_path)
                        self.assertTrue(os.path.isfile(repro_path))
                        rec_id = exp["recorded_run_id"]
                        self.assertTrue(rec_id)

                        # Show reports branch coordinates alongside base seed/schedule.
                        show = subprocess.run(
                            [rewind_bin, "cluster", "show", rec_id],
                            env={**os.environ, "REWIND_HOME": tmp},
                            capture_output=True,
                            text=True,
                            check=True,
                        )
                        self.assertIn("branch:", show.stdout)

                        # Standalone replay_reproducer via gRPC + SDK reproduces and records.
                        rep = await c.replay_reproducer(repro_path, record=True)
                        self.assertTrue(rep["reproduced"], rep)
                        self.assertTrue(rep.get("recorded_run_id"), rep)

                        # Standalone minimize_reproducer via gRPC + SDK shrinks & writes min_path.
                        mrep = await c.minimize_reproducer(
                            repro_path, out_path=min_path, jobs=1, max_trials=16
                        )
                        self.assertTrue(os.path.isfile(min_path))
                        self.assertEqual(mrep["reproducer_path"], min_path)

                        # CLI replay-repro on minimized file exits 0.
                        cli_rep = subprocess.run(
                            [rewind_bin, "cluster", "replay-repro", min_path, "--json"],
                            env={**os.environ, "REWIND_HOME": tmp},
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        self.assertEqual(cli_rep.returncode, 0, cli_rep.stderr + cli_rep.stdout)
                        self.assertTrue(json.loads(cli_rep.stdout)["reproduced"])

                    # 2. inspect(keep_alive=True) keeps service nodes alive even
                    #    past driver exit at 250ms VT (at_ms=240 + 200ms wall wait).
                    async with Cluster.inspect(
                        rec_id,
                        at_ms=240,
                        keep_alive=True,
                        rewind_bin=rewind_bin,
                    ) as insp:
                        await asyncio.sleep(0.2)
                        reader, writer = await insp.open_connection("svc", 8080)
                        line = await asyncio.wait_for(reader.readline(), timeout=15.0)
                        self.assertEqual(line, b"pong-keepalive\n")
                        writer.close()
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
