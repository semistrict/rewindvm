"""Tests that Cluster.explore resolves relative sites_from paths identically to
other host paths for local vs remote targets."""

import asyncio
import importlib
import json
import os
import sys
import types
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


def _import_cluster():
    try:
        from rewind import cluster as mod

        return mod, None
    except ModuleNotFoundError:
        saved = {}
        stubs = {}

        proto_pkg = types.ModuleType("rewind._proto")
        pb2 = types.ModuleType("rewind._proto.cluster_pb2")

        class _Msg:
            def __init__(self, **kwargs):
                for k, v in kwargs.items():
                    setattr(self, k, v)

        pb2.ExploreRequest = _Msg
        pb2.PullImagesRequest = _Msg
        pb2.FromComposeRequest = _Msg
        pb2.ReplayReproducerRequest = _Msg
        pb2.MinimizeReproducerRequest = _Msg
        pb2.OpenInspectionRequest = _Msg
        pb2.ForwardSpecMsg = _Msg
        proto_pkg.cluster_pb2 = pb2

        grpc_mod = types.ModuleType("rewind.grpc_client")
        grpc_mod.AsyncGrpcClient = object
        grpc_mod.TunnelReader = object
        grpc_mod.TunnelWriter = object

        stubs["rewind._proto"] = proto_pkg
        stubs["rewind._proto.cluster_pb2"] = pb2
        stubs["rewind.grpc_client"] = grpc_mod

        for name, mod in stubs.items():
            saved[name] = sys.modules.get(name)
            sys.modules[name] = mod

        for name in ("rewind.cluster", "rewind.node"):
            saved[name] = sys.modules.get(name)
            sys.modules.pop(name, None)

        cluster_mod = importlib.import_module("rewind.cluster")
        return cluster_mod, saved


class ExploreSitesFromPathTest(unittest.TestCase):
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

    def _run_explore_capture(
        self,
        is_local: bool,
        sites_from,
        *,
        minimize: bool = False,
        minimize_out=None,
        edge_buckets: str = "presence",
        sancov: str = "all",
        sancov_nodes=None,
        warm_cache: bool = True,
    ):
        captured = {}

        class _FakeStub:
            async def Explore(self, req):
                captured["params"] = json.loads(req.params_json)
                return SimpleNamespace(json=json.dumps({"ok": True}))

        class _FakeGrpc:
            def __init__(self, local: bool) -> None:
                self.is_local_target = local

            async def invoke(self, fn):
                return await fn(_FakeStub())

        c = self.cluster_mod.Cluster.__new__(self.cluster_mod.Cluster)
        c._grpc = _FakeGrpc(is_local)
        c._seed = 0
        c._epoch = None
        asyncio.run(
            c.explore(
                spec_path="cluster.json",
                sites_from=sites_from,
                minimize=minimize,
                minimize_out=minimize_out,
                edge_buckets=edge_buckets,
                sancov=sancov,
                sancov_nodes=sancov_nodes,
                warm_cache=warm_cache,
            )
        )
        return captured["params"]

    def test_local_target_resolves_relative_sites_from_against_cwd(self) -> None:
        params = self._run_explore_capture(
            True,
            ["build/quorum", Path("other/bin"), "/abs/path/bin"],
            minimize=True,
            minimize_out="out/repro.json",
        )
        cwd = os.getcwd()
        self.assertEqual(
            params["sites_from"],
            [
                os.path.join(cwd, "build/quorum"),
                os.path.join(cwd, "other/bin"),
                "/abs/path/bin",
            ],
        )
        self.assertTrue(params["minimize"])
        self.assertEqual(params["minimize_out"], os.path.join(cwd, "out/repro.json"))

    def test_remote_target_keeps_relative_sites_from_for_server_workdir(self) -> None:
        params = self._run_explore_capture(
            False,
            ["build/quorum", Path("other/bin"), "/abs/path/bin"],
            minimize=True,
            minimize_out=Path("out/repro.json"),
        )
        self.assertEqual(
            params["sites_from"],
            ["build/quorum", "other/bin", "/abs/path/bin"],
        )
        self.assertTrue(params["minimize"])
        self.assertEqual(params["minimize_out"], "out/repro.json")

    def test_explore_sancov_and_edge_bucket_params_and_validation(self) -> None:
        params = self._run_explore_capture(True, None)
        self.assertEqual(params["edge_buckets"], "presence")
        self.assertEqual(params["sancov"], "all")
        self.assertNotIn("sancov_nodes", params)

        params_svc = self._run_explore_capture(
            True, None, edge_buckets="afl", sancov="services"
        )
        self.assertEqual(params_svc["edge_buckets"], "afl")
        self.assertEqual(params_svc["sancov"], "services")

        params_nodes = self._run_explore_capture(
            True, None, sancov_nodes=["host-a", "host-b"]
        )
        self.assertEqual(params_nodes["sancov_nodes"], ["host-a", "host-b"])

        ClusterError = self.cluster_mod.ClusterError
        with self.assertRaises(ClusterError):
            self._run_explore_capture(True, None, edge_buckets="bogus")
        with self.assertRaises(ClusterError):
            self._run_explore_capture(True, None, sancov="bogus")
        with self.assertRaises(ClusterError):
            self._run_explore_capture(True, None, sancov="services", sancov_nodes=["host-a"])
        with self.assertRaises(ClusterError):
            self._run_explore_capture(True, None, sancov_nodes=[])
        with self.assertRaises(ClusterError):
            self._run_explore_capture(True, None, sancov_nodes="host-a")

    def test_explore_warm_cache_param(self) -> None:
        default_params = self._run_explore_capture(True, None)
        self.assertTrue(default_params["warm_cache"])

        disabled_params = self._run_explore_capture(True, None, warm_cache=False)
        self.assertFalse(disabled_params["warm_cache"])

    def test_oci_image_and_compose_host_path_resolution(self) -> None:
        cwd = os.getcwd()
        captured = {}

        class _FakeStub:
            async def PullImages(self, req):
                captured["pull"] = (getattr(req, "spec_path", None), list(req.images))
                return SimpleNamespace(json=json.dumps({"images": []}))

            async def FromCompose(self, req):
                captured["from_compose"] = (req.path, getattr(req, "out_path", None))
                return SimpleNamespace(json=json.dumps({"spec": {}, "out_path": None}))

        class _FakeGrpc:
            def __init__(self, local: bool) -> None:
                self.is_local_target = local

            async def invoke(self, fn):
                return await fn(_FakeStub())

        for is_local in (True, False):
            c = self.cluster_mod.Cluster.__new__(self.cluster_mod.Cluster)
            c._grpc = _FakeGrpc(is_local)
            c._nodes = []
            c._started = False
            c.add_node("svc", image="oci-archive:./img.tar", entrypoint="/usr/bin/env python3 -u")
            c.add_node("hub", image="valkey/valkey:9.2")
            expected_archive = (
                f"oci-archive:{os.path.join(cwd, './img.tar')}"
                if is_local
                else "oci-archive:./img.tar"
            )
            self.assertEqual(c._nodes[0]["image"], expected_archive)
            self.assertEqual(c._nodes[0]["entrypoint"], ["/usr/bin/env", "python3", "-u"])
            self.assertEqual(c._nodes[0]["command"], [])
            self.assertEqual(c._nodes[1]["image"], "valkey/valkey:9.2")

            with self.assertRaises(ValueError):
                c.add_node("bad_mix", image="alpine:3.21", root="./r")
            with self.assertRaises(ValueError):
                c.add_node("bad_empty")

            asyncio.run(
                c.pull(
                    spec_path="docker-compose.yml",
                    images=["oci-dir:./layout", "alpine:3.21"],
                )
            )
            asyncio.run(c.from_compose("docker-compose.yml", output="out/cluster.json"))
            if is_local:
                self.assertEqual(
                    captured["pull"],
                    (
                        os.path.join(cwd, "docker-compose.yml"),
                        [f"oci-dir:{os.path.join(cwd, './layout')}", "alpine:3.21"],
                    ),
                )
                self.assertEqual(
                    captured["from_compose"],
                    (
                        os.path.join(cwd, "docker-compose.yml"),
                        os.path.join(cwd, "out/cluster.json"),
                    ),
                )
            else:
                self.assertEqual(
                    captured["pull"],
                    ("docker-compose.yml", ["oci-dir:./layout", "alpine:3.21"]),
                )
                self.assertEqual(
                    captured["from_compose"],
                    ("docker-compose.yml", "out/cluster.json"),
                )

    def test_add_node_file_modes_aliases_extra_hosts_and_explore_branches(self) -> None:
        captured: list = []

        class _StubGrpc:
            is_local_target = True

            async def invoke(self, fn):
                class _Stub:
                    async def Explore(self, req):
                        captured.append(json.loads(req.params_json))
                        return SimpleNamespace(json='{"total_branches":1,"passed":1,"failed":0}')

                return await fn(_Stub())

        c = self.cluster_mod.Cluster.__new__(self.cluster_mod.Cluster)
        c.name = "demo"
        c._mem_mib = 256
        c._cores = 1
        c._stop_when = "all"
        c._max_virtual_ms = 5000
        c._slice_us = None
        c._seed = None
        c._epoch = None
        c._network = {}
        c._links = []
        c._faults = []
        c._nemesis = None
        c._packages = []
        c._nodes = []
        c._started = False
        c._grpc = _StubGrpc()
        c.add_node(
            "n1",
            ["/bin/sh"],
            image="alpine:3.21",
            files={
                "/etc/plain.conf": "a=1\n",
                "/app/run.sh": ("#!/bin/sh\necho ok\n", 0o755),
                "/app/secret.key": {"contents": "top", "mode": 0o600},
            },
            aliases=["leader.local", "n1.internal"],
            extra_hosts=["peer.ext:10.0.0.99"],
        )
        node = c._nodes[0]
        by_path = {f["path"]: f for f in node["files"]}
        self.assertNotIn("mode", by_path["/etc/plain.conf"])
        self.assertEqual(by_path["/app/run.sh"]["mode"], 0o755)
        self.assertEqual(by_path["/app/secret.key"]["mode"], 0o600)
        self.assertEqual(node["aliases"], ["leader.local", "n1.internal"])
        self.assertEqual(node["extra_hosts"], ["peer.ext:10.0.0.99"])

        asyncio.run(c.explore(time_budget_ms=5000))
        asyncio.run(c.explore(branches=12, time_budget_ms=5000))
        self.assertNotIn("branches", captured[0])
        self.assertEqual(captured[0]["time_budget_ms"], 5000)
        self.assertEqual(captured[1]["branches"], 12)


if __name__ == "__main__":
    unittest.main()
