"""End-to-end KVM tests for universal Antithesis libvoidstar.so & JSONL support."""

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


def _build_c_guest_erofs(tmp: Path) -> Path:
    prebuilt = os.environ.get("REWIND_ANTITHESIS_C_EROFS")
    if prebuilt and os.path.isfile(prebuilt):
        return Path(prebuilt)
    clang = shutil.which("clang")
    cc = clang or shutil.which("cc") or shutil.which("gcc")
    mkfs = shutil.which("mkfs.erofs")
    if not cc or not mkfs:
        raise unittest.SkipTest("requires C compiler and mkfs.erofs")

    # Build a temporary link-time libvoidstar.so so the C guest links dynamically
    # against SONAME libvoidstar.so, then omit libvoidstar.so from the EROFS image
    # to prove rewind-init automatically injects /usr/lib/libvoidstar.so at boot.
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

    rootfs = tmp / "c-rootfs"
    (rootfs / "bin").mkdir(parents=True, exist_ok=True)
    guest_bin = rootfs / "bin/antithesis_c_guest"
    compile_cmd = [cc, "-O2"]
    if clang:
        compile_cmd.extend(["-fsanitize-coverage=trace-pc-guard", "-fno-sanitize-link-runtime"])
    compile_cmd.extend(
        [
            str(FIXTURES / "antithesis_c_guest.c"),
            f"-L{link_dir}",
            "-lvoidstar",
            "-Wl,-rpath,/usr/lib",
            "-o",
            str(guest_bin),
        ]
    )
    subprocess.run(compile_cmd, check=True)
    _copy_ldd_deps(guest_bin, rootfs)
    # Explicitly verify the EROFS image contains NO libvoidstar.so.
    assert not (rootfs / "usr/lib/libvoidstar.so").exists()

    erofs_path = tmp / "c-guest.erofs"
    subprocess.run(
        [mkfs, "-zlz4hc", str(erofs_path), str(rootfs)],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return erofs_path


class AntithesisLibvoidstarE2ETest(unittest.TestCase):
    def test_c_sancov_auto_injected_libvoidstar_explore_and_replay(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        with tempfile.TemporaryDirectory(prefix="rewind-antithesis-c-") as td:
            tmp = Path(td)
            home = tmp / "home"
            home.mkdir()
            erofs = _build_c_guest_erofs(tmp)

            # 1. Passing explore with --warm-until-signal setup_complete: verifies
            #    auto-injected /usr/lib/libvoidstar.so, trace-pc-guard + dynamic
            #    coverage registration, and catalog hit:false non-failure.
            pass_spec = tmp / "pass.json"
            pass_spec.write_text(
                json.dumps(
                    {
                        "name": "antithesis-c-pass",
                        "max_virtual_ms": 5000,
                        "nodes": [
                            {
                                "name": "n0",
                                "root": str(erofs),
                                "command": ["/bin/antithesis_c_guest"],
                                "env": ["LD_LIBRARY_PATH=/lib"],
                                "role": "driver",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            env = {**os.environ, "REWIND_HOME": str(home)}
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
                    "--sancov",
                    "all",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, f"stderr:\n{res.stderr}\nstdout:\n{res.stdout}")
            report = json.loads(res.stdout)
            self.assertEqual(report["failed"], 0, report)
            self.assertEqual(report["warm_until_signal"], "setup_complete", report)
            self.assertGreater(report["sancov"]["sancov_modules"], 0, report)
            self.assertGreater(report["points"], 0, report)

            # 2. Failing assertion via libvoidstar.so: caught by explore, recorded,
            #    and bit-for-bit replayable under --machine every.
            fail_spec = tmp / "fail.json"
            fail_spec.write_text(
                json.dumps(
                    {
                        "name": "antithesis-c-fail",
                        "max_virtual_ms": 5000,
                        "nodes": [
                            {
                                "name": "n0",
                                "root": str(erofs),
                                "command": ["/bin/antithesis_c_guest"],
                                "env": ["LD_LIBRARY_PATH=/lib", "FAIL_MODE=always"],
                                "role": "driver",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            fail_res = subprocess.run(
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
                    "--record-failure",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(fail_res.returncode, 0, "expected failing assertion exit")
            self.assertTrue(fail_res.stdout.strip(), f"stderr:\n{fail_res.stderr}")
            fail_report = json.loads(fail_res.stdout)
            self.assertEqual(fail_report["failed"], 1, fail_report)
            first_failure = fail_report["first_failure"]
            self.assertIsNotNone(first_failure, fail_report)
            summary = json.dumps(first_failure)
            self.assertIn("c_invariant", summary)
            recorded_id = fail_report.get("recorded_run_id")
            self.assertTrue(recorded_id, fail_report)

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

            # 3. Oversized (>6 KiB) failing assertion with nested decoy `id` in
            #    `details`: compacted into valid JSON and still caught as a failure.
            oversized_spec = tmp / "oversized.json"
            oversized_spec.write_text(
                json.dumps(
                    {
                        "name": "antithesis-c-oversized",
                        "max_virtual_ms": 5000,
                        "nodes": [
                            {
                                "name": "n0",
                                "root": str(erofs),
                                "command": ["/bin/antithesis_c_guest"],
                                "env": ["LD_LIBRARY_PATH=/lib", "FAIL_MODE=oversized"],
                                "role": "driver",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            ov_res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(oversized_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "1",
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
            self.assertNotEqual(ov_res.returncode, 0, "expected oversized failing assertion")
            self.assertTrue(ov_res.stdout.strip(), f"stderr:\n{ov_res.stderr}")
            ov_report = json.loads(ov_res.stdout)
            self.assertEqual(ov_report["failed"], 1, ov_report)
            ov_summary = json.dumps(ov_report["first_failure"])
            self.assertIn("c_oversized_invariant", ov_summary)
            self.assertIn("_truncated", ov_summary)

            # 4. Oversized (>6 KiB) numeric & boolean antithesis_guidance payloads:
            #    compacted into valid JSON and surfaced in ExploreReport.guidance.
            ov_guid_spec = tmp / "oversized_guidance.json"
            ov_guid_spec.write_text(
                json.dumps(
                    {
                        "name": "antithesis-c-oversized-guidance",
                        "max_virtual_ms": 5000,
                        "nodes": [
                            {
                                "name": "n0",
                                "root": str(erofs),
                                "command": ["/bin/antithesis_c_guest"],
                                "env": ["LD_LIBRARY_PATH=/lib", "FAIL_MODE=oversized_guidance"],
                                "role": "driver",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            og_res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(ov_guid_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "1",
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
                og_res.returncode,
                0,
                f"stderr:\n{og_res.stderr}\nstdout:\n{og_res.stdout}",
            )
            og_report = json.loads(og_res.stdout)
            self.assertEqual(og_report["failed"], 0, og_report)
            guidance = og_report.get("guidance", {})
            self.assertIn("c_oversized_num", guidance, og_report)
            self.assertAlmostEqual(guidance["c_oversized_num"]["best_value"], -3.5)
            self.assertIn("c_oversized_bool", guidance, og_report)
            self.assertAlmostEqual(guidance["c_oversized_bool"]["best_value"], 2.0)
            self.assertIn("c_oversized_bool_map", guidance, og_report)
            self.assertAlmostEqual(guidance["c_oversized_bool_map"]["best_value"], 3.0)

    def test_fallback_jsonl_via_sdk(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm or Apple Silicon HVF, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")
        try:
            from rewind import Cluster
        except Exception as exc:
            self.skipTest(f"Python rewind SDK dependencies unavailable: {exc}")

        with tempfile.TemporaryDirectory(prefix="rewind-antithesis-fallback-") as td:
            home = Path(td) / "home"
            home.mkdir()
            fallback_script = (FIXTURES / "antithesis_fallback_guest.sh").read_text(
                encoding="utf-8"
            )
            prev_home = os.environ.get("REWIND_HOME")
            os.environ["REWIND_HOME"] = str(home)
            try:
                async def _run_fallback() -> None:
                    async with Cluster(
                        "antithesis-fallback",
                        rewind_bin=rewind_bin,
                        max_virtual_ms=5000,
                        dedicated=True,
                    ) as cluster:
                        cluster.add_node(
                            "n0",
                            command=["/bin/sh", "/fallback.sh"],
                            env={"ANTITHESIS_SDK_LOCAL_OUTPUT": "/dev/rewind"},
                            files={"/fallback.sh": fallback_script},
                            role="driver",
                        )
                        await cluster.start()
                        sig1 = await cluster.wait_signal("setup_complete", timeout_ms=4000)
                        self.assertEqual(sig1.name, "setup_complete")
                        self.assertEqual(sig1.node, "n0")
                        self.assertIn("fallback", sig1.payload)

                        sig2 = await cluster.wait_signal("fallback_done", timeout_ms=4000)
                        self.assertEqual(sig2.name, "fallback_done")
                        self.assertIn("true", sig2.payload)

                        await cluster.wait_exit(node="n0", timeout_ms=4000)
                        res = await cluster.finish()
                        self.assertEqual(res["verdict"], "passed")

                asyncio.run(_run_fallback())
            finally:
                if prev_home is None:
                    os.environ.pop("REWIND_HOME", None)
                else:
                    os.environ["REWIND_HOME"] = prev_home

    def test_python_ctypes_voidstar_via_sdk(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")
        py_real = os.path.realpath(sys.executable)
        if sys.platform != "linux" or not py_real.startswith("/nix/store/"):
            self.skipTest(f"requires Linux nix-store python interpreter, got {sys.platform}:{py_real}")
        try:
            from rewind import Cluster
        except Exception as exc:
            self.skipTest(f"Python rewind SDK dependencies unavailable: {exc}")

        with tempfile.TemporaryDirectory(prefix="rewind-antithesis-py-") as td:
            home = Path(td) / "home"
            home.mkdir()
            py_pkg = "/".join(py_real.split("/")[:4])
            py_script = (FIXTURES / "antithesis_py_guest.py").read_text(encoding="utf-8")
            prev_home = os.environ.get("REWIND_HOME")
            os.environ["REWIND_HOME"] = str(home)
            try:
                async def _run_python(fail_unreachable: bool) -> str:
                    env_map = {"FAIL_UNREACHABLE": "1"} if fail_unreachable else {}
                    async with Cluster(
                        f"antithesis-py-{'fail' if fail_unreachable else 'pass'}",
                        rewind_bin=rewind_bin,
                        max_virtual_ms=8000,
                        packages=[py_pkg],
                        dedicated=True,
                    ) as cluster:
                        cluster.add_node(
                            "n0",
                            command=[py_real, "/guest.py"],
                            env=env_map,
                            files={"/guest.py": py_script},
                            role="driver",
                        )
                        await cluster.start()
                        sig = await cluster.wait_signal("setup_complete", timeout_ms=6000)
                        self.assertEqual(sig.name, "setup_complete")
                        self.assertIn("python", sig.payload)
                        await cluster.wait_exit(node="n0", timeout_ms=6000)
                        res = await cluster.finish()
                        return str(res["verdict"])

                self.assertEqual(asyncio.run(_run_python(False)), "passed")
                self.assertNotEqual(asyncio.run(_run_python(True)), "passed")
            finally:
                if prev_home is None:
                    os.environ.pop("REWIND_HOME", None)
                else:
                    os.environ["REWIND_HOME"] = prev_home


if __name__ == "__main__":
    unittest.main()
