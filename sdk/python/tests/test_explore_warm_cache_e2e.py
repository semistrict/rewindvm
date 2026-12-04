"""End-to-end Python SDK test for Cluster.explore warm-root caching over
`rewind cluster serve`.

Skips cleanly unless `/dev/kvm`, `REWIND_BIN`, `REWIND_KERNEL`, and
`REWIND_INITRD` are available.
"""

import asyncio
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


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


class ExploreWarmCacheE2ETest(unittest.TestCase):
    def test_warm_cache_matches_cold_boot_end_to_end(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        from rewind import Cluster

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-warm-cache-") as tmp:
                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = tmp
                try:
                    c = Cluster(
                        "sdk-warm-cache",
                        mem_mib=128,
                        cores=1,
                        stop_when="driver",
                        max_virtual_ms=2000,
                        seed=42,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node(
                        "srv",
                        ip="10.0.0.1",
                        role="service",
                        command=["/bin/sh", "-c", "sleep 2"],
                    )
                    c.add_node(
                        "drv",
                        ip="10.0.0.2",
                        role="driver",
                        command=["/bin/sh", "-c", "sleep 0.2; echo drv-done"],
                    )

                    async with c:
                        # Genuinely cold baseline (`jobs=1`, `warm_cache=False`):
                        # no ephemeral sibling snapshot sharing and no cache write.
                        cold = await c.explore(
                            mode="guided",
                            branches=4,
                            warm_ms=100,
                            warm_cache=False,
                            sample_ms=50,
                            seed=42,
                            jobs=1,
                        )
                        self.assertFalse(cold.get("warm_cache_hit"))
                        warm_roots_dir = Path(tmp) / "cache" / "warm-roots"
                        self.assertFalse(
                            warm_roots_dir.exists() and any(warm_roots_dir.iterdir()),
                            "warm_cache=False must not populate persistent warm-roots cache",
                        )

                        # Compare identical `jobs=1` guided searches across cold
                        # (`warm_cache=False`), persistent cache populate, and
                        # persistent cache hit so `first_wave` and branch
                        # lineages match identically (#3028).
                        populate = await c.explore(
                            mode="guided",
                            branches=4,
                            warm_ms=100,
                            warm_cache=True,
                            sample_ms=50,
                            seed=42,
                            jobs=1,
                        )
                        self.assertFalse(populate.get("warm_cache_hit"))
                        self.assertTrue(
                            warm_roots_dir.exists() and any(warm_roots_dir.iterdir()),
                            "warm_cache=True must populate persistent warm-roots cache",
                        )

                        cached = await c.explore(
                            mode="guided",
                            branches=4,
                            warm_ms=100,
                            warm_cache=True,
                            sample_ms=50,
                            seed=42,
                            jobs=1,
                        )
                        self.assertTrue(
                            cached.get("warm_cache_hit"),
                            f"expected persistent warm-root cache hit, got: {cached}",
                        )

                        # Also verify parallel multi-worker restore hits the
                        # persistent warm-root cache cleanly.
                        cached_multi = await c.explore(
                            mode="guided",
                            branches=4,
                            warm_ms=100,
                            warm_cache=True,
                            sample_ms=50,
                            seed=42,
                            jobs=2,
                        )
                        self.assertTrue(
                            cached_multi.get("warm_cache_hit"),
                            f"expected persistent warm-root cache hit for jobs=2, got: {cached_multi}",
                        )

                    for label, rep in (
                        ("cold", cold),
                        ("populate", populate),
                        ("cached", cached),
                        ("cached_multi", cached_multi),
                    ):
                        self.assertEqual(
                            rep.get("errors", 0),
                            0,
                            f"{label} run reported branch errors: {rep}",
                        )
                        self.assertEqual(
                            rep["failed"],
                            0,
                            f"{label} run reported failed branches: {rep}",
                        )
                        self.assertEqual(
                            rep["passed"],
                            4,
                            f"{label} run did not pass all 4 branches: {rep}",
                        )

                    cold_lineages = [o["lineage"] for o in cold["outcomes"]]
                    self.assertEqual(
                        cold_lineages,
                        [o["lineage"] for o in populate["outcomes"]],
                        "cold vs populate branch lineages diverged",
                    )
                    self.assertEqual(
                        cold_lineages,
                        [o["lineage"] for o in cached["outcomes"]],
                        "cold vs cached branch lineages diverged",
                    )

                    for key in (
                        "total_branches",
                        "passed",
                        "failed",
                        "features",
                        "points",
                        "corpus_size",
                        "switch_features",
                        "syscall_features",
                    ):
                        self.assertEqual(
                            cold[key],
                            populate[key],
                            f"cold vs populate mismatch on {key}: {cold} vs {populate}",
                        )
                        self.assertEqual(
                            cold[key],
                            cached[key],
                            f"cold vs cached mismatch on {key}: {cold} vs {cached}",
                        )
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
