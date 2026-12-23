# -*- coding: utf-8 -*-
"""QA/preview helper: combine a real WebEngine page capture with the exact Qt
native watermark layer drawn at the window's physical resolution.

The page PNG comes from the packaged app via Chrome DevTools Protocol. The
watermark uses watermark_overlay.WatermarkOverlay.paint_watermark, i.e. the
same code that paints the live window overlay.
"""
from __future__ import annotations

import argparse
import json
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from PIL import Image
from PyQt6.QtCore import Qt
from PyQt6.QtGui import QImage, QPainter
from PyQt6.QtWidgets import QApplication

from watermark_overlay import WatermarkOverlay

_APP = None


def render_overlay(profile: dict | None, out: Path, logical_w: int, logical_h: int, scale: float) -> None:
    global _APP
    if QApplication.instance() is None:
        _APP = QApplication(["preview"])
    pixel_w, pixel_h = round(logical_w * scale), round(logical_h * scale)
    image = QImage(pixel_w, pixel_h, QImage.Format.Format_ARGB32_Premultiplied)
    image.fill(Qt.GlobalColor.transparent)
    painter = QPainter(image)
    try:
        painter.scale(scale, scale)
        overlay = WatermarkOverlay()
        overlay.set_profile(profile)
        overlay.paint_watermark(painter, logical_w, logical_h)
    finally:
        painter.end()
    if not image.save(str(out), "PNG"):
        raise RuntimeError("failed to render native watermark layer")


def composite(page_path: Path, out_path: Path, profile: dict | None, logical_w: int, logical_h: int, scale: float) -> None:
    page = Image.open(page_path).convert("RGBA")
    with tempfile.TemporaryDirectory() as tmp:
        overlay_path = Path(tmp) / "overlay.png"
        render_overlay(profile, overlay_path, logical_w, logical_h, scale)
        overlay = Image.open(overlay_path).convert("RGBA")
        if overlay.size != page.size:
            overlay = overlay.resize(page.size, Image.Resampling.LANCZOS)
        result = Image.alpha_composite(page, overlay).convert("RGB")
        out_path.parent.mkdir(parents=True, exist_ok=True)
        result.save(out_path, "PNG", optimize=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--page", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--profile", default="", help="JSON string or path to JSON profile file")
    parser.add_argument("--logical-width", type=int, default=1280)
    parser.add_argument("--logical-height", type=int, default=820)
    parser.add_argument("--scale", type=float, default=1.5)
    args = parser.parse_args()
    profile = None
    if args.profile:
        raw = Path(args.profile).read_text(encoding="utf-8") if Path(args.profile).is_file() else args.profile
        profile = json.loads(raw)
        if isinstance(profile, dict) and "profile" in profile:
            profile = profile["profile"]
    composite(Path(args.page), Path(args.out), profile, args.logical_width, args.logical_height, args.scale)
    print(args.out)
