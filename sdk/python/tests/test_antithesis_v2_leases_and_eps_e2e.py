"""Unit and E2E tests for Antithesis v2 coverage leases and EPS-lite edge pausing."""

import asyncio
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

FIXTURES = Path(__file__).resolve().parent / "fixtures"
REPO_ROOT = Path(__file__).resolve().parents[3]


def _e2e_prereqs():
    is_linux_kvm = os.path.exists("/dev/kvm")
    is_macos_hvf = sys.platform == "darwin" and platform.machine() == "arm64"
    if not (is_linux_kvm or is_macos_hvf):
        return None
    rewind_bin = os.environ.get("REWIND_BIN")
    kernel = os.environ.get("REWIND_KERNEL")
    initrd = os.environ.get("REWIND_INITRD")
    if not (rewind_bin and kernel and initrd):
        return None
    if not (os.path.isfile(rewind_bin) and os.path.isfile(kernel) and os.path.isfile(initrd)):
        return None
    return rewind_bin


def _copy_ldd_deps(binary: Path, rootfs: Path) -> None:
    out = subprocess.check_output(["ldd", str(binary)], text=True)
    for line in out.splitlines():
        m = re.search(r"(/[^\s]+\.so[^\s]*)", line)
        if not m:
            continue
        src = Path(m.group(1))
        if src.name == "libvoidstar.so" or not src.exists():
            continue
        dst = rootfs / src.relative_to("/")
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)


def _build_v2_guest_erofs(tmp: Path) -> Path:
    prebuilt = os.environ.get("REWIND_ANTITHESIS_V2_EROFS")
    if prebuilt and os.path.isfile(prebuilt):
        return Path(prebuilt)
    if sys.platform != "linux":
        raise unittest.SkipTest(
            "building Linux EROFS requires Linux host or REWIND_ANTITHESIS_V2_EROFS"
        )
    cc = shutil.which("clang") or shutil.which("cc") or shutil.which("gcc")
    mkfs = shutil.which("mkfs.erofs")
    if not cc or not mkfs:
        raise unittest.SkipTest("requires C compiler and mkfs.erofs")

    link_dir = tmp / "link"
    link_dir.mkdir(parents=True, exist_ok=True)
    stub_so = link_dir / "libvoidstar.so"
    so_cmd = [
        cc,
        "-shared",
        "-fPIC",
        "-O2",
        "-nostdlib",
        "-fno-builtin",
        "-fno-stack-protector",
        "-fno-asynchronous-unwind-tables",
        "-fvisibility=hidden",
        "-Wl,-soname,libvoidstar.so",
    ]
    if platform.machine() == "aarch64":
        so_cmd.append("-mno-outline-atomics")
    so_cmd.extend([str(REPO_ROOT / "sdk/c/libvoidstar.c"), "-o", str(stub_so)])
    subprocess.run(so_cmd, check=True)

    rootfs = tmp / "v2-rootfs"
    (rootfs / "bin").mkdir(parents=True, exist_ok=True)
    guest_bin = rootfs / "bin/antithesis_v2_leases_guest"
    subprocess.run(
        [
            cc,
            "-O2",
            str(FIXTURES / "antithesis_v2_leases_guest.c"),
            f"-L{link_dir}",
            "-lvoidstar",
            "-Wl,-rpath,/usr/lib",
            "-o",
            str(guest_bin),
        ],
        check=True,
    )
    _copy_ldd_deps(guest_bin, rootfs)
    assert not (rootfs / "usr/lib/libvoidstar.so").exists()

    erofs_path = tmp / "v2-guest.erofs"
    subprocess.run(
        [mkfs, "-zlz4hc", str(erofs_path), str(rootfs)],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return erofs_path


class AntithesisV2LeasesUnitTest(unittest.TestCase):
    def test_sdk_explore_forwards_edge_pause_ppm(self) -> None:
        try:
            from rewind import Cluster
        except Exception as exc:
            self.skipTest(f"Python rewind SDK dependencies unavailable: {exc}")

        cluster = Cluster("unit-edge-pause")
        cluster.add_node("n0", command=["/bin/true"])
        captured: dict = {}

        async def _fake_explore(req):
            captured["params"] = json.loads(req.params_json)

            class _Resp:
                json = json.dumps({"edge_pauses": 42})

            return _Resp()

        fake_stub = type("Stub", (), {"Explore": AsyncMock(side_effect=_fake_explore)})()

        async def _fake_invoke(fn):
            return await fn(fake_stub)

        cluster._grpc = type("Grpc", (), {"invoke": AsyncMock(side_effect=_fake_invoke)})()

        res = asyncio.run(
            cluster.explore(branches=2, edge_pause_ppm=50000, edge_pause_mode="adaptive")
        )
        self.assertEqual(captured["params"]["edge_pause_ppm"], 50000)
        self.assertEqual(captured["params"]["edge_pause_mode"], "adaptive")
        self.assertEqual(res["edge_pauses"], 42)

        from rewind.cluster import ClusterError

        with self.assertRaises(ClusterError):
            asyncio.run(cluster.explore(branches=1, edge_pause_mode="bogus"))


class AntithesisV2LeasesAndEpsE2ETest(unittest.TestCase):
    def test_v2_leases_revocation_eps_and_deterministic_replay(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest(
                "requires /dev/kvm or Apple Silicon HVF, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD"
            )

        with tempfile.TemporaryDirectory(prefix="rewind-antithesis-v2-") as td:
            tmp = Path(td)
            home = tmp / "home"
            home.mkdir()
            erofs = _build_v2_guest_erofs(tmp)
            env = os.environ.copy()
            env["REWIND_HOME"] = str(home)

            def _write_spec(name: str, extra_env=None) -> Path:
                spec_path = tmp / f"{name}.json"
                node_env = ["LD_LIBRARY_PATH=/lib"] + list(extra_env or [])
                spec_path.write_text(
                    json.dumps(
                        {
                            "name": name,
                            "max_virtual_ms": 5000,
                            "nodes": [
                                {
                                    "name": "n0",
                                    "root": str(erofs),
                                    "command": ["/bin/antithesis_v2_leases_guest"],
                                    "env": node_env,
                                    "role": "driver",
                                }
                            ],
                        }
                    ),
                    encoding="utf-8",
                )
                return spec_path

            pass_spec = _write_spec("v2-pass", extra_env=["EXPECT_LEASE_CACHE=1"])
            eps_spec = _write_spec("v2-eps", extra_env=["REWIND_EDGE_PAUSE_PPM=0"])
            fail_spec = _write_spec("v2-fail", extra_env=["FAIL_AFTER_PAUSE=1"])

            # 1. Default (edge-pause-ppm=0): v2 ABI negotiated, hot loop cached,
            #    AFL bucket 3 preserved, lease revoked on branch reset, zero pauses.
            res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(pass_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "2",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                res.returncode,
                0,
                f"stderr:\n{res.stderr}\nstdout:\n{res.stdout}",
            )
            report = json.loads(res.stdout)
            self.assertEqual(report["passed"], 2, report)
            self.assertEqual(report["failed"], 0, report)
            self.assertGreaterEqual(report["sancov"]["sancov_modules"], 1, report)
            self.assertEqual(report.get("edge_pauses", 0), 0, report)

            # 2. EPS-lite enabled (--edge-pause-ppm 1000000): host HDR_EDGE_PAUSE_PPM
            #    overrides guest env REWIND_EDGE_PAUSE_PPM=0, and warm-up pauses (303)
            #    are counted once + 37 per branch across 2 branches == 377 exact!
            eps_res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(eps_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "2",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--edge-pause-ppm",
                    "1000000",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                eps_res.returncode,
                0,
                f"stderr:\n{eps_res.stderr}\nstdout:\n{eps_res.stdout}",
            )
            eps_report = json.loads(eps_res.stdout)
            self.assertEqual(eps_report["passed"], 2, eps_report)
            self.assertEqual(eps_report["failed"], 0, eps_report)
            self.assertEqual(eps_report.get("edge_pauses", 0), 377, eps_report)

            # 2b. Adaptive EPS-lite (--edge-pause-ppm 1000000 --edge-pause-mode adaptive):
            #     hot 300-hit edge decays rapidly (and keeps v2 lease caching), cutting
            #     total pauses far below uniform 377 while still pausing every rare
            #     post-branch edge (37 per branch == 74+ total).
            adap_res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(eps_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "2",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--edge-pause-ppm",
                    "1000000",
                    "--edge-pause-mode",
                    "adaptive",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                adap_res.returncode,
                0,
                f"stderr:\n{adap_res.stderr}\nstdout:\n{adap_res.stdout}",
            )
            adap_report = json.loads(adap_res.stdout)
            self.assertEqual(adap_report["passed"], 2, adap_report)
            self.assertEqual(adap_report["failed"], 0, adap_report)
            adap_pauses = adap_report.get("edge_pauses", 0)
            self.assertGreaterEqual(adap_pauses, 74, adap_report)
            self.assertLess(adap_pauses, 180, adap_report)

            # 2c. Guided adaptive EPS-lite starting from --edge-pause-ppm 0:
            #     MutOp::EdgePause injects dynamic SetEdgePause faults across child
            #     forks, yielding non-zero pauses even with base ppm == 0.
            guided_adap_res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(eps_spec),
                    "--mode",
                    "guided",
                    "--branches",
                    "8",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--sample-ms",
                    "1",
                    "--edge-pause-ppm",
                    "0",
                    "--edge-pause-mode",
                    "adaptive",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                guided_adap_res.returncode,
                0,
                f"stderr:\n{guided_adap_res.stderr}\nstdout:\n{guided_adap_res.stdout}",
            )
            guided_adap_report = json.loads(guided_adap_res.stdout)
            self.assertEqual(guided_adap_report["passed"], 8, guided_adap_report)
            self.assertEqual(guided_adap_report["failed"], 0, guided_adap_report)
            self.assertGreater(guided_adap_report.get("edge_pauses", 0), 0, guided_adap_report)

            # 3. Record failure with active adaptive EPS-lite (--edge-pause-ppm 500000)
            #    and verify bit-for-bit deterministic replay (`--machine every`).
            rec_res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(fail_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "1",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--edge-pause-ppm",
                    "500000",
                    "--edge-pause-mode",
                    "adaptive",
                    "--record-failure",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rec_res.returncode, 0, rec_res.stdout)
            rec_report = json.loads(rec_res.stdout)
            self.assertEqual(rec_report["failed"], 1, rec_report)
            self.assertGreater(rec_report.get("edge_pauses", 0), 0, rec_report)
            recorded_id = rec_report.get("recorded_run_id")
            self.assertTrue(recorded_id, rec_report)

            replay = subprocess.run(
                [rewind_bin, "cluster", "replay", str(recorded_id), "--machine", "every"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                replay.returncode,
                0,
                f"replay stderr:\n{replay.stderr}\nstdout:\n{replay.stdout}",
            )

            # 4. Python SDK parity via Cluster.explore(..., edge_pause_ppm=1000000).
            try:
                from rewind import Cluster
            except Exception as exc:
                self.skipTest(f"Python rewind SDK dependencies unavailable: {exc}")

            prev_home = os.environ.get("REWIND_HOME")
            os.environ["REWIND_HOME"] = str(home)
            try:
                async def _run_sdk() -> dict:
                    async with Cluster(
                        "v2-sdk",
                        rewind_bin=rewind_bin,
                        max_virtual_ms=5000,
                        dedicated=True,
                    ) as cluster:
                        cluster.add_node(
                            "n0",
                            root=str(erofs),
                            command=["/bin/antithesis_v2_leases_guest"],
                            env={"LD_LIBRARY_PATH": "/lib"},
                            role="driver",
                        )
                        return await cluster.explore(
                            mode="flat",
                            branches=1,
                            jobs=1,
                            warm_until_signal="setup_complete",
                            edge_pause_ppm=1000000,
                            edge_pause_mode="adaptive",
                        )

                sdk_report = asyncio.run(_run_sdk())
                self.assertEqual(sdk_report["passed"], 1, sdk_report)
                self.assertGreaterEqual(sdk_report.get("edge_pauses", 0), 37, sdk_report)
                self.assertLess(sdk_report.get("edge_pauses", 0), 150, sdk_report)
            finally:
                if prev_home is None:
                    os.environ.pop("REWIND_HOME", None)
                else:
                    os.environ["REWIND_HOME"] = prev_home


if __name__ == "__main__":
    unittest.main()
