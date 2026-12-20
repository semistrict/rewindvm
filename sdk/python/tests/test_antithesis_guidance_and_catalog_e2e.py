"""Unit and E2E tests for Antithesis guidance hill-climbing and property catalogs."""

import asyncio
import json
import os
import platform
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

FIXTURES = Path(__file__).resolve().parent / "fixtures"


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


class AntithesisGuidanceUnitTest(unittest.TestCase):
    def test_sdk_explore_forwards_strict_properties(self) -> None:
        try:
            from rewind import Cluster
        except Exception as exc:
            self.skipTest(f"Python rewind SDK dependencies unavailable: {exc}")

        cluster = Cluster("unit-strict-props")
        cluster.add_node("n0", command=["/bin/true"])
        captured: dict = {}

        async def _fake_explore(req):
            captured["params"] = json.loads(req.params_json)

            class _Resp:
                json = json.dumps({"strict_properties": True, "unmet_properties": []})

            return _Resp()

        fake_stub = type("Stub", (), {"Explore": AsyncMock(side_effect=_fake_explore)})()

        async def _fake_invoke(fn):
            return await fn(fake_stub)

        cluster._grpc = type(
            "Grpc",
            (),
            {"is_local_target": True, "invoke": AsyncMock(side_effect=_fake_invoke)},
        )()

        res = asyncio.run(
            cluster.explore(
                branches=2,
                strict_properties=True,
                record_max_groups=3,
                minimize_max_trials=12,
                minimize_budget_ms=5000,
                report_html=Path("scorecard.html"),
            )
        )
        self.assertTrue(captured["params"]["strict_properties"])
        self.assertEqual(captured["params"]["record_max_groups"], 3)
        self.assertEqual(captured["params"]["minimize_max_trials"], 12)
        self.assertEqual(captured["params"]["minimize_budget_ms"], 5000)
        self.assertTrue(os.path.isabs(captured["params"]["report_html"]))
        self.assertTrue(captured["params"]["report_html"].endswith("scorecard.html"))
        self.assertTrue(res["strict_properties"])


class AntithesisGuidanceAndCatalogE2ETest(unittest.TestCase):
    def test_guidance_and_strict_properties_cli_and_sdk(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest(
                "requires /dev/kvm or Apple Silicon HVF, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD"
            )

        guest_script = (FIXTURES / "antithesis_guidance_guest.sh").read_text(encoding="utf-8")

        with tempfile.TemporaryDirectory(prefix="rewind-antithesis-guidance-") as td:
            tmp = Path(td)
            home = tmp / "home"
            home.mkdir()
            env = os.environ.copy()
            env["REWIND_HOME"] = str(home)

            def _write_spec(name: str, satisfy_all: bool) -> Path:
                spec_path = tmp / f"{name}.json"
                node_env = ["ANTITHESIS_SDK_LOCAL_OUTPUT=/dev/rewind"]
                if satisfy_all:
                    node_env.append("SATISFY_ALL=1")
                spec_path.write_text(
                    json.dumps(
                        {
                            "name": name,
                            "max_virtual_ms": 5000,
                            "nodes": [
                                {
                                    "name": "n0",
                                    "command": ["/bin/sh", "/guest.sh"],
                                    "env": node_env,
                                    "files": [{"path": "/guest.sh", "contents": guest_script}],
                                    "role": "driver",
                                }
                            ],
                        }
                    ),
                    encoding="utf-8",
                )
                return spec_path

            unmet_spec = _write_spec("guidance-unmet", satisfy_all=False)
            ok_spec = _write_spec("guidance-ok", satisfy_all=True)

            # 1. Without --strict-properties: exits 0, reports guidance + properties + unmet,
            #    and writes self-contained HTML scorecard when --report-html is set.
            cli_html = tmp / "cli-scorecard.html"
            base_res = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(unmet_spec),
                    "--mode",
                    "guided",
                    "--branches",
                    "2",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--report-html",
                    str(cli_html),
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                base_res.returncode,
                0,
                f"stderr:\n{base_res.stderr}\nstdout:\n{base_res.stdout}",
            )
            report = json.loads(base_res.stdout)
            self.assertEqual(report["failed"], 0, report)
            self.assertFalse(report.get("strict_properties", False), report)
            self.assertFalse(report.get("properties_failed", False), report)
            self.assertEqual(report.get("verdict"), "passed", report)
            self.assertEqual(report.get("max_probes", {}), {}, report)

            guidance = report.get("guidance", {})
            self.assertIn("lag_margin", guidance, report)
            self.assertAlmostEqual(guidance["lag_margin"]["best_value"], -3.0)
            self.assertTrue(guidance["lag_margin"]["maximize"])
            self.assertEqual(guidance["lag_margin"]["kind"], "numeric")

            self.assertIn("headroom", guidance, report)
            self.assertAlmostEqual(guidance["headroom"]["best_value"], 1.0)
            self.assertFalse(guidance["headroom"]["maximize"])

            self.assertIn("all_checks", guidance, report)
            self.assertAlmostEqual(guidance["all_checks"]["best_value"], 2.0)
            self.assertEqual(guidance["all_checks"]["kind"], "boolean")

            props = report.get("properties", {})
            for pid in (
                "always_required",
                "always_optional",
                "sometimes_hit",
                "sometimes_never",
                "reachable_never",
                "unreachable_safe",
            ):
                self.assertIn(pid, props, report)
                self.assertTrue(props[pid]["registered"], props[pid])

            self.assertIn("sometimes_warmup_only", props, report)
            self.assertEqual(props["sometimes_warmup_only"]["hits"], 1, props["sometimes_warmup_only"])
            self.assertEqual(props["sometimes_warmup_only"]["true_hits"], 1, props["sometimes_warmup_only"])
            self.assertEqual(props["sometimes_warmup_only"]["branches_true"], 0, props["sometimes_warmup_only"])

            unmet = report.get("unmet_properties", [])
            self.assertEqual(len(unmet), 2, unmet)
            self.assertTrue(any("sometimes_never" in u for u in unmet), unmet)
            self.assertTrue(any("reachable_never" in u for u in unmet), unmet)

            self.assertEqual(report.get("report_html_path"), str(cli_html), report)
            self.assertTrue(cli_html.is_file(), "expected HTML scorecard file")
            html_body = cli_html.read_text(encoding="utf-8")
            self.assertIn("Property Scorecard", html_body)
            self.assertIn("sometimes_never", html_body)
            self.assertIn("UNMET", html_body)
            self.assertIn("lag_margin", html_body)

            # 2. With --strict-properties and unmet properties: exits non-zero.
            strict_fail = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(unmet_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "1",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--strict-properties",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(strict_fail.returncode, 0, strict_fail.stdout)
            strict_report = json.loads(strict_fail.stdout)
            self.assertTrue(strict_report["strict_properties"], strict_report)
            self.assertTrue(strict_report["properties_failed"], strict_report)
            self.assertEqual(strict_report["verdict"], "failed", strict_report)
            self.assertEqual(len(strict_report["unmet_properties"]), 2, strict_report)

            # 3. With --strict-properties and all required properties satisfied: exits 0.
            strict_ok = subprocess.run(
                [
                    rewind_bin,
                    "cluster",
                    "explore",
                    str(ok_spec),
                    "--mode",
                    "flat",
                    "--branches",
                    "1",
                    "-j",
                    "1",
                    "--warm-until-signal",
                    "setup_complete",
                    "--strict-properties",
                    "--json",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                strict_ok.returncode,
                0,
                f"stderr:\n{strict_ok.stderr}\nstdout:\n{strict_ok.stdout}",
            )
            ok_report = json.loads(strict_ok.stdout)
            self.assertTrue(ok_report["strict_properties"], ok_report)
            self.assertFalse(ok_report.get("properties_failed", False), ok_report)
            self.assertEqual(ok_report["verdict"], "passed", ok_report)
            self.assertEqual(ok_report.get("unmet_properties", []), [], ok_report)

            # 4. Python SDK parity via Cluster.explore(..., strict_properties=True).
            try:
                from rewind import Cluster
            except Exception as exc:
                self.skipTest(f"Python rewind SDK dependencies unavailable: {exc}")

            prev_home = os.environ.get("REWIND_HOME")
            os.environ["REWIND_HOME"] = str(home)
            try:
                async def _run_sdk() -> dict:
                    async with Cluster(
                        "guidance-sdk",
                        rewind_bin=rewind_bin,
                        max_virtual_ms=5000,
                        dedicated=True,
                    ) as cluster:
                        cluster.add_node(
                            "n0",
                            command=["/bin/sh", "/guest.sh"],
                            env={"ANTITHESIS_SDK_LOCAL_OUTPUT": "/dev/rewind"},
                            files={"/guest.sh": guest_script},
                            role="driver",
                        )
                        sdk_html = tmp / "sdk-scorecard.html"
                        return await cluster.explore(
                            mode="flat",
                            branches=1,
                            jobs=1,
                            warm_until_signal="setup_complete",
                            strict_properties=True,
                            minimize_max_trials=8,
                            minimize_budget_ms=5000,
                            report_html=sdk_html,
                        )

                sdk_report = asyncio.run(_run_sdk())
                self.assertTrue(sdk_report["strict_properties"], sdk_report)
                self.assertTrue(sdk_report["properties_failed"], sdk_report)
                self.assertEqual(sdk_report["verdict"], "failed", sdk_report)
                self.assertAlmostEqual(sdk_report["guidance"]["lag_margin"]["best_value"], -3.0)
                self.assertEqual(len(sdk_report["unmet_properties"]), 2, sdk_report)
                self.assertTrue((tmp / "sdk-scorecard.html").is_file())
                self.assertEqual(
                    Path(sdk_report["report_html_path"]).resolve(),
                    (tmp / "sdk-scorecard.html").resolve(),
                    sdk_report,
                )
            finally:
                if prev_home is None:
                    os.environ.pop("REWIND_HOME", None)
                else:
                    os.environ["REWIND_HOME"] = prev_home


if __name__ == "__main__":
    unittest.main()
