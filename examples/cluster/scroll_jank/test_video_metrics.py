"""Unit tests for the scroll-jank lossless video pixel-comparison metrics."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
import video_metrics as vm


def make_scrolling_page(scroll_y: int, *, width: int = 320, height: int = 240) -> np.ndarray:
    """Synthetic page with a sticky top bar, alternating bands, and a wide table block."""
    img = np.full((height, width, 3), 255, dtype=np.uint8)

    for y in range(height):
        doc_y = y + scroll_y
        band = (doc_y // 24) % 4
        if band == 0:
            img[y, 40:280] = (230, 236, 244)
        elif band == 2:
            img[y, 40:200] = (45, 55, 72)

    ty0 = max(0, 140 - scroll_y)
    ty1 = min(height, 220 - scroll_y)
    if ty1 > ty0:
        img[ty0:ty1, 60:260] = (24, 96, 180)
        for row in range(ty0, ty1, 16):
            img[row : min(row + 4, ty1), 60:260] = (240, 246, 252)

    img[0:28, :] = (240, 242, 245)
    img[27:28, :] = (180, 190, 200)
    return img


def make_lagging_table_frame(
    pred_y: int, srv_y: int, *, width: int = 320, height: int = 240
) -> np.ndarray:
    """Renders document at pred_y while leaving the table stuck at stale srv_y."""
    img = make_scrolling_page(pred_y, width=width, height=height)
    ty0_pred = max(28, 140 - pred_y)
    ty1_pred = min(height, 220 - pred_y)
    if ty1_pred > ty0_pred:
        img[ty0_pred:ty1_pred, 60:260] = (255, 255, 255)

    ty0_srv = max(28, 140 - srv_y)
    ty1_srv = min(height, 220 - srv_y)
    if ty1_srv > ty0_srv:
        img[ty0_srv:ty1_srv, 60:260] = (24, 96, 180)
        for row in range(ty0_srv, ty1_srv, 16):
            img[row : min(row + 4, ty1_srv), 60:260] = (240, 246, 252)
    return img


class VideoMetricsTests(unittest.TestCase):
    def test_identical_scrolling_frames_cancel_sticky_bar(self) -> None:
        prev_ref = make_scrolling_page(40)
        curr_ref = make_scrolling_page(72)
        a = vm.analyze_frame(
            index=1,
            t_ms=100.0,
            expected_x=0.0,
            expected_y=72.0,
            pred_x=0.0,
            pred_y=72.0,
            srv_x=0.0,
            srv_y=40.0,
            frame_seq=2,
            layer_count=4,
            reference=curr_ref,
            candidate=curr_ref.copy(),
            prev=(prev_ref, prev_ref.copy(), 0.0, 40.0),
            stale_srv_ref=prev_ref,
        )
        self.assertAlmostEqual(a.spatial.ssim, 1.0, places=5)
        self.assertEqual(a.spatial.mae, 0.0)
        self.assertEqual(a.tiles.max_tile_diff32_pct, 0.0)
        self.assertEqual(a.temporal.excess_temporal_pct, 0.0)
        self.assertEqual(a.stale_scroll_ghost_pct, 0.0)
        self.assertFalse(a.temporal.stutter)
        self.assertFalse(a.is_artifact)

    def test_lagging_table_triggers_tile_temporal_and_stale_ghost_metrics(self) -> None:
        ref_prev = make_scrolling_page(20)
        ref_curr = make_scrolling_page(68)
        cand_prev = make_scrolling_page(20)
        cand_curr = make_lagging_table_frame(pred_y=68, srv_y=20)

        a = vm.analyze_frame(
            index=2,
            t_ms=200.0,
            expected_x=0.0,
            expected_y=68.0,
            pred_x=0.0,
            pred_y=68.0,
            srv_x=0.0,
            srv_y=20.0,
            frame_seq=3,
            layer_count=4,
            reference=ref_curr,
            candidate=cand_curr,
            prev=(ref_prev, cand_prev, 0.0, 20.0),
            stale_srv_ref=ref_prev,
        )
        self.assertTrue(a.is_artifact)
        self.assertGreater(a.tiles.max_tile_diff32_pct, 50.0)
        self.assertIsNotNone(a.tiles.worst_bbox)
        self.assertGreater(a.temporal.excess_temporal_pct, 5.0)
        self.assertGreater(a.stale_scroll_ghost_pct, 5.0)

    def test_stalled_client_ignoring_wheels_is_caught_by_independent_expected_y(self) -> None:
        ref0 = make_scrolling_page(0)
        ref1 = make_scrolling_page(36)
        # Client ignored the wheel completely: stays at scroll_y = 0 and reports pred_y = 0.
        a = vm.analyze_frame(
            index=1,
            t_ms=100.0,
            expected_x=0.0,
            expected_y=36.0,
            pred_x=0.0,
            pred_y=0.0,
            srv_x=0.0,
            srv_y=0.0,
            frame_seq=1,
            layer_count=4,
            reference=ref1,
            candidate=ref0.copy(),
            prev=(ref0, ref0.copy(), 0.0, 0.0),
            stale_srv_ref=ref0,
        )
        self.assertTrue(a.is_artifact)
        self.assertTrue(a.temporal.stutter)
        self.assertEqual(a.temporal.measured_ref_dy, 36)
        self.assertEqual(a.temporal.measured_cand_dy, 0)

    def test_unequal_dimensions_fail_loudly(self) -> None:
        ref = make_scrolling_page(0, width=320, height=240)
        truncated = ref[:200, :, :].copy()
        with self.assertRaises(ValueError):
            vm.compare_spatial(ref, truncated)
        with self.assertRaises(ValueError):
            vm.analyze_tiles(ref, truncated)
        with self.assertRaises(ValueError):
            vm.compute_stale_scroll_ghost_pct(ref, ref, truncated)

    def test_empty_displacement_search_returns_none(self) -> None:
        prev = make_scrolling_page(0, width=320, height=240)
        curr = make_scrolling_page(0, width=320, height=240)
        # For h=240, h//3=80 while radius=220; expected_dy=500 yields min_dy=280 > max_dy=80.
        self.assertIsNone(vm.estimate_vertical_shift(prev, curr, expected_dy=500))

    def test_empty_capture_rejected(self) -> None:
        with self.assertRaises(ValueError):
            vm.summarize_video([])
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(ValueError):
                vm.emit_comparison_outputs(Path(td), [], [], [])

    def test_identical_repeating_pattern_not_flagged_as_stutter(self) -> None:
        # Height 120 with a 100-row repeating pattern scrolled by +60px aliases to -40px
        # in both reference and candidate; pixel-identical videos must never flag stutter.
        h, w = 120, 160
        ys0 = np.arange(h, dtype=np.int32)
        ys1 = ys0 + 60

        def stripe(rows: np.ndarray) -> np.ndarray:
            img = np.full((h, w, 3), 255, dtype=np.uint8)
            for idx, r in enumerate(rows):
                if (int(r) % 100) < 25:
                    img[idx, 16:144] = (30, 60, 120)
            return img

        prev_img = stripe(ys0)
        curr_img = stripe(ys1)
        t = vm.analyze_temporal(prev_img, curr_img, prev_img.copy(), curr_img.copy(), 0, 60)
        self.assertEqual(t.measured_ref_dy, t.measured_cand_dy)
        self.assertFalse(t.stutter)

    def test_slowmo_fps_strictly_slower_at_low_rates(self) -> None:
        for rate in (0.5, 1.0, 2.0, 10.0, 30.0):
            slow = vm.slowmo_fps(rate)
            self.assertGreater(slow, 0.0)
            self.assertLess(slow, rate)
        with self.assertRaises(ValueError):
            vm.slowmo_fps(0.0)

    def test_emit_outputs_writes_contact_sheet_and_report(self) -> None:
        ref0 = make_scrolling_page(0)
        ref1 = make_scrolling_page(48)
        cand1 = make_lagging_table_frame(pred_y=48, srv_y=0)

        a0 = vm.analyze_frame(0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1, 4, ref0, ref0)
        a1 = vm.analyze_frame(
            1,
            100.0,
            0.0,
            48.0,
            0.0,
            48.0,
            0.0,
            0.0,
            2,
            4,
            ref1,
            cand1,
            prev=(ref0, ref0, 0.0, 0.0),
            stale_srv_ref=ref0,
        )
        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td)
            summary, report = vm.emit_comparison_outputs(
                out_dir,
                [ref0, ref1],
                [ref0, cand1],
                [a0, a1],
                fps=10.0,
                panel_scale=1,
                write_video=False,
                extra_meta={"mode": "buggy"},
            )
            self.assertEqual(summary.frame_count, 2)
            self.assertEqual(summary.artifact_frames, 1)
            self.assertTrue((out_dir / "worst_frames.png").is_file())
            self.assertTrue((out_dir / "report.json").is_file())
            parsed = json.loads((out_dir / "report.json").read_text(encoding="utf-8"))
            self.assertEqual(parsed["summary"]["artifact_frames"], 1)
            self.assertEqual(report["meta"]["mode"], "buggy")


if __name__ == "__main__":
    unittest.main()
