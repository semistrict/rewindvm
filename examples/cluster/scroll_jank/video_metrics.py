"""Lossless video pixel-comparison and temporal scroll-artifact analysis.

Computes per-frame spatial fidelity (SSIM, MAE, PSNR, >32 RGB diff%),
localized 32x32 tile error, motion-compensated temporal churn, 1D row-profile
scroll displacement / stutter detection, and stale-scroll ghost attribution.
Emits `report.json`, a `worst_frames.png` triptych contact sheet, and optional
`comparison.mp4` + `comparison_slowmo.mp4` videos via ffmpeg.
"""

from __future__ import annotations

import json
import math
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional, Sequence

import numpy as np
from PIL import Image, ImageDraw, ImageFont


@dataclass(frozen=True)
class SpatialMetrics:
    ssim: float
    mae: float
    psnr_db: float
    diff12_pct: float
    diff32_pct: float


@dataclass(frozen=True)
class PixelBBox:
    x0: int
    y0: int
    x1: int
    y1: int


@dataclass(frozen=True)
class TileErrorSummary:
    tile_size: int
    max_tile_mae: float
    max_tile_diff32_pct: float
    bad_tile_count: int
    worst_bbox: Optional[PixelBBox]


@dataclass(frozen=True)
class TemporalMetrics:
    expected_dx: int = 0
    expected_dy: int = 0
    measured_cand_dy: Optional[int] = None
    measured_ref_dy: Optional[int] = None
    excess_temporal_pct: float = 0.0
    excess_temporal_mae: float = 0.0
    max_tile_temporal_pct: float = 0.0
    stutter: bool = False


@dataclass(frozen=True)
class FrameAnalysis:
    index: int
    t_ms: float
    expected_x: float
    expected_y: float
    pred_x: float
    pred_y: float
    srv_x: float
    srv_y: float
    frame_seq: int
    layer_count: int
    spatial: SpatialMetrics
    tiles: TileErrorSummary
    temporal: TemporalMetrics
    stale_scroll_ghost_pct: float
    is_artifact: bool


@dataclass(frozen=True)
class VideoSummary:
    frame_count: int
    mean_ssim: float
    min_ssim: float
    p05_ssim: float
    mean_mae: float
    max_mae: float
    max_diff32_pct: float
    max_tile_mae: float
    max_tile_diff32_pct: float
    max_temporal_pct: float
    max_tile_temporal_pct: float
    max_stale_ghost_pct: float
    artifact_frames: int
    stutter_frames: int
    worst_frame_index: int
    worst_temporal_frame_index: int


def load_rgb(path: Path) -> np.ndarray:
    """Loads a lossless PNG image as an (H, W, 3) uint8 RGB array."""
    with Image.open(path) as img:
        return np.asarray(img.convert("RGB"), dtype=np.uint8)


def _require_same_shape(a: np.ndarray, b: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    if a.ndim != 3 or b.ndim != 3 or a.shape[2] < 3 or b.shape[2] < 3:
        raise ValueError(f"expected HxWx3 RGB images, got {a.shape} and {b.shape}")
    if a.shape[:2] != b.shape[:2]:
        raise ValueError(
            f"image dimension mismatch: reference {a.shape[1]}x{a.shape[0]} "
            f"!= candidate {b.shape[1]}x{b.shape[0]}"
        )
    return a[:, :, :3], b[:, :, :3]


def _luma(rgb: np.ndarray) -> np.ndarray:
    r = rgb[:, :, 0].astype(np.float64)
    g = rgb[:, :, 1].astype(np.float64)
    b = rgb[:, :, 2].astype(np.float64)
    return 0.299 * r + 0.587 * g + 0.114 * b


def compare_spatial(ref: np.ndarray, cand: np.ndarray) -> SpatialMetrics:
    """Computes full-frame 8x8 block luminance SSIM, MAE, PSNR, and diff%."""
    r, c = _require_same_shape(ref, cand)
    diff = np.abs(r.astype(np.int16) - c.astype(np.int16))
    mae = float(diff.mean())
    mse = float((diff.astype(np.float64) ** 2).mean())
    psnr_db = 99.0 if mse <= 1e-12 else 10.0 * math.log10((255.0 * 255.0) / mse)

    max_ch = diff.max(axis=2)
    diff12_pct = float((max_ch > 12).mean() * 100.0)
    diff32_pct = float((max_ch > 32).mean() * 100.0)

    # 8x8 non-overlapping block SSIM over Rec.601 luminance.
    lr = _luma(r)
    lc = _luma(c)
    bh = (lr.shape[0] // 8) * 8
    bw = (lr.shape[1] // 8) * 8
    if bh >= 8 and bw >= 8:
        br = lr[:bh, :bw].reshape(bh // 8, 8, bw // 8, 8).transpose(0, 2, 1, 3).reshape(-1, 64)
        bc = lc[:bh, :bw].reshape(bh // 8, 8, bw // 8, 8).transpose(0, 2, 1, 3).reshape(-1, 64)
        mu_r = br.mean(axis=1)
        mu_c = bc.mean(axis=1)
        dr = br - mu_r[:, None]
        dc = bc - mu_c[:, None]
        var_r = (dr * dr).mean(axis=1)
        var_c = (dc * dc).mean(axis=1)
        cov = (dr * dc).mean(axis=1)
        c1 = (0.01 * 255.0) ** 2
        c2 = (0.03 * 255.0) ** 2
        num = (2.0 * mu_r * mu_c + c1) * (2.0 * cov + c2)
        den = (mu_r * mu_r + mu_c * mu_c + c1) * (var_r + var_c + c2)
        ssim = float(np.clip(num / den, -1.0, 1.0).mean())
    else:
        ssim = 1.0 if mae == 0.0 else 0.0

    return SpatialMetrics(
        ssim=ssim,
        mae=mae,
        psnr_db=psnr_db,
        diff12_pct=diff12_pct,
        diff32_pct=diff32_pct,
    )


def analyze_tiles(ref: np.ndarray, cand: np.ndarray, tile_size: int = 32) -> TileErrorSummary:
    """Computes per-tile spatial error metrics and localizes bad tiles."""
    r, c = _require_same_shape(ref, cand)
    h, w = r.shape[0], r.shape[1]
    ts = max(8, tile_size)
    diff = np.abs(r.astype(np.int16) - c.astype(np.int16))
    max_ch = diff.max(axis=2)

    max_tile_mae = 0.0
    max_tile_diff32_pct = 0.0
    bad_tile_count = 0
    bad_x0, bad_y0 = w, h
    bad_x1, bad_y1 = 0, 0
    worst_tile_box: Optional[PixelBBox] = None

    for y0 in range(0, h, ts):
        y1 = min(y0 + ts, h)
        for x0 in range(0, w, ts):
            x1 = min(x0 + ts, w)
            tile_diff = diff[y0:y1, x0:x1]
            tile_max = max_ch[y0:y1, x0:x1]
            mae = float(tile_diff.mean())
            d32_pct = float((tile_max > 32).mean() * 100.0)
            if mae > max_tile_mae:
                max_tile_mae = mae
            if d32_pct > max_tile_diff32_pct:
                max_tile_diff32_pct = d32_pct
                worst_tile_box = PixelBBox(x0=x0, y0=y0, x1=x1, y1=y1)
            if d32_pct >= 5.0 or mae >= 10.0:
                bad_tile_count += 1
                bad_x0 = min(bad_x0, x0)
                bad_y0 = min(bad_y0, y0)
                bad_x1 = max(bad_x1, x1)
                bad_y1 = max(bad_y1, y1)

    if bad_tile_count > 0:
        worst_bbox: Optional[PixelBBox] = PixelBBox(bad_x0, bad_y0, bad_x1, bad_y1)
    elif max_tile_diff32_pct > 1.0:
        worst_bbox = worst_tile_box
    else:
        worst_bbox = None

    return TileErrorSummary(
        tile_size=ts,
        max_tile_mae=max_tile_mae,
        max_tile_diff32_pct=max_tile_diff32_pct,
        bad_tile_count=bad_tile_count,
        worst_bbox=worst_bbox,
    )


def estimate_vertical_shift(
    prev: np.ndarray, curr: np.ndarray, expected_dy: int
) -> Optional[int]:
    """Estimates vertical pixel scroll dy via 1D row-profile L1 cross-correlation."""
    p, c = _require_same_shape(prev, curr)
    h, w = p.shape[0], p.shape[1]
    if w < 32 or h < 120:
        return None

    x0 = w // 10
    x1 = w - x0
    p_prev = _luma(p[:, x0:x1:4]).mean(axis=1)
    p_curr = _luma(c[:, x0:x1:4]).mean(axis=1)

    band_y0 = h // 5
    band_y1 = (h * 4) // 5
    band = p_curr[band_y0:band_y1]
    if float(band.var()) < 4.0:
        return None

    radius = max(48, min(220, abs(expected_dy) + 48))
    min_dy = max(-(h // 3), expected_dy - radius)
    max_dy = min(h // 3, expected_dy + radius)
    if min_dy > max_dy:
        return None

    best_dy: Optional[int] = None
    best_err = float("inf")
    ys = np.arange(band_y0, band_y1, dtype=np.int32)
    for dy in range(min_dy, max_dy + 1):
        py = ys + dy
        valid = (py >= 0) & (py < h)
        count = int(valid.sum())
        if count < 40:
            continue
        avg = float(np.abs(p_curr[ys[valid]] - p_prev[py[valid]]).mean())
        if best_dy is None or avg < best_err - 1e-6 or (
            abs(avg - best_err) <= 1e-6
            and abs(dy - expected_dy) < abs(best_dy - expected_dy)
        ):
            best_err = avg
            best_dy = dy
    return best_dy


def analyze_temporal(
    prev_ref: np.ndarray,
    curr_ref: np.ndarray,
    prev_cand: np.ndarray,
    curr_cand: np.ndarray,
    expected_dx: int,
    expected_dy: int,
) -> TemporalMetrics:
    """Computes motion-compensated temporal churn and stutter between consecutive frames."""
    cr, cc = _require_same_shape(curr_ref, curr_cand)
    pr, pc = _require_same_shape(prev_ref, prev_cand)
    _require_same_shape(pr, cr)
    h, w = cr.shape[0], cr.shape[1]

    x0 = max(0, -expected_dx)
    x1 = min(w, w - expected_dx)
    y0 = max(0, -expected_dy)
    y1 = min(h, h - expected_dy)

    excess_temporal_pct = 0.0
    excess_temporal_mae = 0.0
    max_tile_temporal_pct = 0.0

    if x1 > x0 and y1 > y0:
        ref_curr_win = cr[y0:y1, x0:x1].astype(np.int16)
        ref_prev_win = pr[
            y0 + expected_dy : y1 + expected_dy, x0 + expected_dx : x1 + expected_dx
        ].astype(np.int16)
        cand_curr_win = cc[y0:y1, x0:x1].astype(np.int16)
        cand_prev_win = pc[
            y0 + expected_dy : y1 + expected_dy, x0 + expected_dx : x1 + expected_dx
        ].astype(np.int16)

        ref_d = np.abs(ref_curr_win - ref_prev_win).max(axis=2)
        cand_d = np.abs(cand_curr_win - cand_prev_win).max(axis=2)
        excess = np.maximum(0, cand_d - ref_d)

        excess_mask = excess > 16
        excess_temporal_pct = float(excess_mask.mean() * 100.0)
        excess_temporal_mae = float(excess.mean())

        ts = 32
        full_bad = np.zeros((h, w), dtype=bool)
        full_tot = np.zeros((h, w), dtype=bool)
        full_bad[y0:y1, x0:x1] = excess_mask
        full_tot[y0:y1, x0:x1] = True
        for ty0 in range(0, h, ts):
            ty1 = min(ty0 + ts, h)
            for tx0 in range(0, w, ts):
                tx1 = min(tx0 + ts, w)
                tot = int(full_tot[ty0:ty1, tx0:tx1].sum())
                if tot >= 128:
                    pct = float(full_bad[ty0:ty1, tx0:tx1].sum()) * 100.0 / float(tot)
                    if pct > max_tile_temporal_pct:
                        max_tile_temporal_pct = pct

    measured_cand_dy = estimate_vertical_shift(pc, cc, expected_dy)
    measured_ref_dy = estimate_vertical_shift(pr, cr, expected_dy)
    stutter = False
    if measured_cand_dy is not None and measured_ref_dy is not None:
        diff_dy = abs(measured_cand_dy - measured_ref_dy)
        ref_matches_dir = (
            abs(expected_dy) >= 4
            and measured_ref_dy != 0
            and ((measured_ref_dy > 0) == (expected_dy > 0))
        )
        reversed_dir = (
            ref_matches_dir
            and measured_cand_dy != 0
            and ((measured_cand_dy > 0) != (measured_ref_dy > 0))
        )
        stutter = diff_dy >= 8 or reversed_dir

    return TemporalMetrics(
        expected_dx=expected_dx,
        expected_dy=expected_dy,
        measured_cand_dy=measured_cand_dy,
        measured_ref_dy=measured_ref_dy,
        excess_temporal_pct=excess_temporal_pct,
        excess_temporal_mae=excess_temporal_mae,
        max_tile_temporal_pct=max_tile_temporal_pct,
        stutter=stutter,
    )


def compute_stale_scroll_ghost_pct(
    ref_expected: np.ndarray, ref_srv: np.ndarray, cand: np.ndarray
) -> float:
    """Percentage of spatial-error pixels matching the server's stale scroll reference."""
    rp_u8, ca_u8 = _require_same_shape(ref_expected, cand)
    rs_u8, _ = _require_same_shape(ref_srv, cand)
    if rp_u8.shape[0] == 0 or rp_u8.shape[1] == 0:
        return 0.0
    rp = rp_u8.astype(np.int16)
    rs = rs_u8.astype(np.int16)
    ca = ca_u8.astype(np.int16)
    d_expected = np.abs(rp - ca).max(axis=2)
    d_srv = np.abs(rs - ca).max(axis=2)
    d_ref_changed = np.abs(rp - rs).max(axis=2)
    ghost = (d_expected > 24) & (d_srv <= 14) & (d_ref_changed > 24)
    return float(ghost.mean() * 100.0)


def analyze_frame(
    index: int,
    t_ms: float,
    expected_x: float,
    expected_y: float,
    pred_x: float,
    pred_y: float,
    srv_x: float,
    srv_y: float,
    frame_seq: int,
    layer_count: int,
    reference: np.ndarray,
    candidate: np.ndarray,
    prev: Optional[tuple[np.ndarray, np.ndarray, float, float]] = None,
    stale_srv_ref: Optional[np.ndarray] = None,
) -> FrameAnalysis:
    spatial = compare_spatial(reference, candidate)
    tiles = analyze_tiles(reference, candidate, tile_size=32)
    if prev is not None:
        prev_ref, prev_cand, prev_exp_x, prev_exp_y = prev
        dx = int(round(expected_x - prev_exp_x))
        dy = int(round(expected_y - prev_exp_y))
        temporal = analyze_temporal(prev_ref, reference, prev_cand, candidate, dx, dy)
    else:
        temporal = TemporalMetrics()

    if stale_srv_ref is not None and (
        abs(expected_x - srv_x) > 1.0 or abs(expected_y - srv_y) > 1.0
    ):
        stale_ghost = compute_stale_scroll_ghost_pct(reference, stale_srv_ref, candidate)
    else:
        stale_ghost = 0.0

    is_artifact = (
        spatial.ssim < 0.965
        or spatial.diff32_pct > 2.5
        or tiles.max_tile_diff32_pct >= 18.0
        or temporal.excess_temporal_pct >= 1.5
        or temporal.max_tile_temporal_pct >= 25.0
        or temporal.stutter
        or stale_ghost >= 0.5
    )

    return FrameAnalysis(
        index=index,
        t_ms=t_ms,
        expected_x=expected_x,
        expected_y=expected_y,
        pred_x=pred_x,
        pred_y=pred_y,
        srv_x=srv_x,
        srv_y=srv_y,
        frame_seq=frame_seq,
        layer_count=layer_count,
        spatial=spatial,
        tiles=tiles,
        temporal=temporal,
        stale_scroll_ghost_pct=stale_ghost,
        is_artifact=is_artifact,
    )


def summarize_video(frames: Sequence[FrameAnalysis]) -> VideoSummary:
    if not frames:
        raise ValueError("cannot summarize an empty frame sequence")

    ssims = sorted(f.spatial.ssim for f in frames)
    p05_idx = min(len(ssims) - 1, int(math.floor(len(ssims) * 0.05)))

    worst_frame_index = frames[0].index
    worst_score = float("inf")
    worst_temporal_frame_index = frames[0].index
    worst_temp_val = -1.0

    for f in frames:
        score = (
            f.spatial.ssim
            - f.tiles.max_tile_diff32_pct * 0.002
            - f.stale_scroll_ghost_pct * 0.01
        )
        if score < worst_score:
            worst_score = score
            worst_frame_index = f.index
        t_val = f.temporal.excess_temporal_pct + f.temporal.max_tile_temporal_pct * 0.1
        if t_val > worst_temp_val:
            worst_temp_val = t_val
            worst_temporal_frame_index = f.index

    return VideoSummary(
        frame_count=len(frames),
        mean_ssim=sum(ssims) / len(ssims),
        min_ssim=ssims[0],
        p05_ssim=ssims[p05_idx],
        mean_mae=sum(f.spatial.mae for f in frames) / len(frames),
        max_mae=max(f.spatial.mae for f in frames),
        max_diff32_pct=max(f.spatial.diff32_pct for f in frames),
        max_tile_mae=max(f.tiles.max_tile_mae for f in frames),
        max_tile_diff32_pct=max(f.tiles.max_tile_diff32_pct for f in frames),
        max_temporal_pct=max(f.temporal.excess_temporal_pct for f in frames),
        max_tile_temporal_pct=max(f.temporal.max_tile_temporal_pct for f in frames),
        max_stale_ghost_pct=max(f.stale_scroll_ghost_pct for f in frames),
        artifact_frames=sum(1 for f in frames if f.is_artifact),
        stutter_frames=sum(1 for f in frames if f.temporal.stutter),
        worst_frame_index=worst_frame_index,
        worst_temporal_frame_index=worst_temporal_frame_index,
    )


def frame_analysis_to_dict(f: FrameAnalysis) -> dict[str, Any]:
    return {
        "index": f.index,
        "t_ms": round(f.t_ms, 1),
        "expected_scroll": [f.expected_x, f.expected_y],
        "pred_scroll": [f.pred_x, f.pred_y],
        "srv_scroll": [f.srv_x, f.srv_y],
        "scroll_lag_px": round(math.hypot(f.expected_y - f.srv_y, f.expected_x - f.srv_x), 1),
        "frame_seq": f.frame_seq,
        "layer_count": f.layer_count,
        "ssim": round(f.spatial.ssim, 4),
        "mae": round(f.spatial.mae, 2),
        "psnr_db": round(f.spatial.psnr_db, 2),
        "diff12_pct": round(f.spatial.diff12_pct, 2),
        "diff32_pct": round(f.spatial.diff32_pct, 2),
        "max_tile_mae": round(f.tiles.max_tile_mae, 2),
        "max_tile_diff32_pct": round(f.tiles.max_tile_diff32_pct, 2),
        "bad_tiles": f.tiles.bad_tile_count,
        "worst_bbox": (
            [f.tiles.worst_bbox.x0, f.tiles.worst_bbox.y0, f.tiles.worst_bbox.x1, f.tiles.worst_bbox.y1]
            if f.tiles.worst_bbox is not None
            else None
        ),
        "expected_dy": f.temporal.expected_dy,
        "measured_cand_dy": f.temporal.measured_cand_dy,
        "measured_ref_dy": f.temporal.measured_ref_dy,
        "excess_temporal_pct": round(f.temporal.excess_temporal_pct, 2),
        "max_tile_temporal_pct": round(f.temporal.max_tile_temporal_pct, 2),
        "stale_scroll_ghost_pct": round(f.stale_scroll_ghost_pct, 2),
        "stutter": f.temporal.stutter,
        "is_artifact": f.is_artifact,
    }


def summary_to_dict(s: VideoSummary) -> dict[str, Any]:
    return {
        "frame_count": s.frame_count,
        "mean_ssim": round(s.mean_ssim, 4),
        "min_ssim": round(s.min_ssim, 4),
        "p05_ssim": round(s.p05_ssim, 4),
        "mean_mae": round(s.mean_mae, 2),
        "max_mae": round(s.max_mae, 2),
        "max_diff32_pct": round(s.max_diff32_pct, 2),
        "max_tile_mae": round(s.max_tile_mae, 2),
        "max_tile_diff32_pct": round(s.max_tile_diff32_pct, 2),
        "max_temporal_pct": round(s.max_temporal_pct, 2),
        "max_tile_temporal_pct": round(s.max_tile_temporal_pct, 2),
        "max_stale_ghost_pct": round(s.max_stale_ghost_pct, 2),
        "artifact_frames": s.artifact_frames,
        "stutter_frames": s.stutter_frames,
        "worst_frame_index": s.worst_frame_index,
        "worst_temporal_frame_index": s.worst_temporal_frame_index,
    }


def render_triptych_frame(
    ref: np.ndarray,
    cand: np.ndarray,
    analysis: FrameAnalysis,
    panel_scale: int = 2,
) -> np.ndarray:
    """Renders `[Server Ref | Client | Amplified Diff + BBox]` with a HUD bar."""
    scale = max(1, panel_scale)
    r, c = _require_same_shape(ref, cand)
    r_sub = r[::scale, ::scale]
    c_sub = c[::scale, ::scale]
    ph, pw = r_sub.shape[0], r_sub.shape[1]

    divider = 2
    hud_h = 28
    out_w = (pw * 3 + divider * 2 + 1) & ~1
    out_h = (ph + hud_h + 1) & ~1
    canvas = np.zeros((out_h, out_w, 3), dtype=np.uint8)

    hud_bg = (92, 22, 28) if analysis.is_artifact else (15, 23, 42)
    canvas[:hud_h, :, 0] = hud_bg[0]
    canvas[:hud_h, :, 1] = hud_bg[1]
    canvas[:hud_h, :, 2] = hud_bg[2]

    canvas[hud_h : hud_h + ph, 0:pw] = r_sub
    p2_x = pw + divider
    canvas[hud_h : hud_h + ph, p2_x : p2_x + pw] = c_sub

    p3_x = pw * 2 + divider * 2
    diff = np.abs(r_sub.astype(np.int16) - c_sub.astype(np.int16)).max(axis=2)
    gray = (
        (
            r_sub[:, :, 0].astype(np.uint16) * 30
            + r_sub[:, :, 1].astype(np.uint16) * 59
            + r_sub[:, :, 2].astype(np.uint16) * 11
        )
        // 300
    ).astype(np.uint8)
    heat = np.stack([gray, gray, gray], axis=2)

    mid = (diff > 4) & (diff <= 24)
    if np.any(mid):
        t = np.minimum(255, diff[mid].astype(np.uint16) * 10).astype(np.uint8)
        heat[mid, 0] = t
        heat[mid, 1] = (t.astype(np.uint16) * 3 // 4).astype(np.uint8)
        heat[mid, 2] = gray[mid]

    high = diff > 24
    if np.any(high):
        amp = np.minimum(255, diff[high].astype(np.uint16) * 4).astype(np.uint8)
        heat[high, 0] = 255
        heat[high, 1] = (255 - amp).astype(np.uint8)
        heat[high, 2] = (amp // 2).astype(np.uint8)

    canvas[hud_h : hud_h + ph, p3_x : p3_x + pw] = heat

    canvas[hud_h : hud_h + ph, pw : pw + divider] = (56, 189, 248)
    canvas[hud_h : hud_h + ph, pw * 2 + divider : p3_x] = (56, 189, 248)

    img = Image.fromarray(canvas, mode="RGB")
    draw = ImageDraw.Draw(img)
    font = ImageFont.load_default()
    lag_y = int(round(analysis.expected_y - analysis.srv_y))
    tag = "  [ARTIFACT]" if analysis.is_artifact else ""
    hud_text = (
        f"F{analysis.index:04d}  T={analysis.t_ms:5.0f}ms  "
        f"EY={analysis.expected_y:<4.0f} PY={analysis.pred_y:<4.0f} SY={analysis.srv_y:<4.0f} "
        f"LAG={lag_y:+4d}  SSIM={analysis.spatial.ssim:.4f}  "
        f"TILE={analysis.tiles.max_tile_diff32_pct:4.1f}%  "
        f"TEMP={analysis.temporal.excess_temporal_pct:4.1f}%  "
        f"GHOST={analysis.stale_scroll_ghost_pct:4.1f}%{tag}"
    )
    draw.text((8, 8), hud_text, fill=(248, 250, 252), font=font)

    if analysis.tiles.max_tile_diff32_pct >= 8.0 and analysis.tiles.worst_bbox is not None:
        bbox = analysis.tiles.worst_bbox
        bx0 = p3_x + bbox.x0 // scale
        by0 = hud_h + bbox.y0 // scale
        bx1 = p3_x + min(pw - 1, bbox.x1 // scale)
        by1 = hud_h + min(ph - 1, bbox.y1 // scale)
        draw.rectangle([bx0, by0, bx1, by1], outline=(34, 211, 238), width=2)

    return np.asarray(img, dtype=np.uint8)


def write_contact_sheet(path: Path, frames: Sequence[np.ndarray]) -> None:
    if not frames:
        raise ValueError("cannot write contact sheet from an empty frame list")
    w = frames[0].shape[1]
    gap = 4
    total_h = sum(f.shape[0] for f in frames) + gap * max(0, len(frames) - 1)
    sheet = np.full((total_h, w, 3), 15, dtype=np.uint8)
    y = 0
    for idx, frame in enumerate(frames):
        h = frame.shape[0]
        sheet[y : y + h, :w] = frame
        y += h + (gap if idx + 1 < len(frames) else 0)
    Image.fromarray(sheet, mode="RGB").save(path, format="PNG")


def slowmo_fps(fps: float) -> float:
    """Derives a strictly slower positive slow-motion frame rate from `fps`."""
    fps_val = float(fps)
    if not math.isfinite(fps_val) or fps_val <= 0.0:
        raise ValueError(f"fps must be a positive finite number, got {fps!r}")
    return fps_val / 4.0


def encode_mp4(path: Path, frames: Sequence[np.ndarray], fps: float) -> bool:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg or not frames:
        return False
    h, w = frames[0].shape[0], frames[0].shape[1]
    fps_val = float(fps)
    if not math.isfinite(fps_val) or fps_val <= 0.0:
        raise ValueError(f"fps must be a positive finite number, got {fps!r}")
    cmd = [
        ffmpeg,
        "-y",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        f"{w}x{h}",
        "-r",
        f"{fps_val:.3f}",
        "-i",
        "-",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-crf",
        "14",
        "-preset",
        "medium",
        "-movflags",
        "+faststart",
        str(path),
    ]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE)
    if proc.stdin is None:
        raise RuntimeError(f"ffmpeg did not open stdin pipe for {path}")
    for frame in frames:
        proc.stdin.write(frame.tobytes())
    proc.stdin.close()
    rc = proc.wait()
    if rc != 0:
        raise RuntimeError(f"ffmpeg exited with status {rc} writing {path}")
    return True


def emit_comparison_outputs(
    out_dir: Path,
    ref_frames: Sequence[np.ndarray],
    cand_frames: Sequence[np.ndarray],
    analyses: Sequence[FrameAnalysis],
    *,
    fps: float = 10.0,
    panel_scale: int = 2,
    write_video: bool = True,
    extra_meta: Optional[dict[str, Any]] = None,
) -> tuple[VideoSummary, dict[str, Any]]:
    if not analyses or len(ref_frames) != len(analyses) or len(cand_frames) != len(analyses):
        raise ValueError(
            f"invalid frame counts: ref={len(ref_frames)} cand={len(cand_frames)} analyses={len(analyses)}"
        )
    out_dir.mkdir(parents=True, exist_ok=True)
    summary = summarize_video(analyses)

    triptychs = [
        render_triptych_frame(ref_frames[i], cand_frames[i], analyses[i], panel_scale=panel_scale)
        for i in range(len(analyses))
    ]

    ranked = sorted(
        range(len(analyses)),
        key=lambda i: (
            analyses[i].spatial.ssim
            - analyses[i].tiles.max_tile_diff32_pct * 0.0025
            - analyses[i].temporal.excess_temporal_pct * 0.01
            - analyses[i].stale_scroll_ghost_pct * 0.015
        ),
    )
    selected: list[int] = []
    for idx in ranked:
        if all(abs(s - idx) >= 4 for s in selected):
            selected.append(idx)
            if len(selected) >= 5:
                break
    if not selected:
        selected.append(0)

    worst_png = out_dir / "worst_frames.png"
    write_contact_sheet(worst_png, [triptychs[i] for i in selected])

    mp4_path: Optional[str] = None
    slowmo_path: Optional[str] = None
    if write_video:
        p_rt = out_dir / "comparison.mp4"
        if encode_mp4(p_rt, triptychs, fps=fps):
            mp4_path = str(p_rt)
        p_slow = out_dir / "comparison_slowmo.mp4"
        if encode_mp4(p_slow, triptychs, fps=slowmo_fps(fps)):
            slowmo_path = str(p_slow)

    report = {
        "meta": extra_meta or {},
        "summary": summary_to_dict(summary),
        "artifacts": {
            "worst_frames_png": str(worst_png),
            "comparison_mp4": mp4_path,
            "comparison_slowmo_mp4": slowmo_path,
        },
        "worst_frame_indices": selected,
        "frames": [frame_analysis_to_dict(a) for a in analyses],
    }
    report_path = out_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2), encoding="utf-8")
    return summary, report
