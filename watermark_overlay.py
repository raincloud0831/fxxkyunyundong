# -*- coding: utf-8 -*-
"""覆盖整个 WebEngine 窗口的原生透明水印层。

水印由 Qt 直接绘制在窗口最上层，不依赖页面 DOM，因此切换页面、弹窗、
主题或刷新页面都不会丢失，也无法通过修改前端 DOM/JS 关闭。
"""
from __future__ import annotations

import math
from typing import Any

from PyQt6.QtCore import QPointF, QRect, Qt, QTimer
from PyQt6.QtGui import QColor, QFont, QFontMetrics, QPainter
from PyQt6.QtWebEngineWidgets import QWebEngineView
from PyQt6.QtWidgets import QWidget

from license_client import PROFILE_FIELDS


class WatermarkOverlay(QWidget):
    """鼠标完全穿透的半透明平铺水印。"""

    def __init__(self, parent: QWidget | None = None):
        super().__init__(parent)
        self.setAttribute(Qt.WidgetAttribute.WA_TransparentForMouseEvents, True)
        self.setAttribute(Qt.WidgetAttribute.WA_NoSystemBackground, True)
        self.setAttribute(Qt.WidgetAttribute.WA_TranslucentBackground, True)
        self.setAttribute(Qt.WidgetAttribute.WA_ShowWithoutActivating, True)
        self.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        self.setAutoFillBackground(False)
        self._lines: tuple[str, ...] = (
            "fxxkyunyundong",
            "未登录 · 暂无实名信息",
            "登录后自动显示水印",
        )
        self._signature: tuple[str, ...] | None = None

    def set_profile(self, profile: dict[str, Any] | None) -> None:
        if profile and all(str(profile.get(key) or "").strip() for key in PROFILE_FIELDS):
            lines = (
                f"{profile['name']} · {profile['student_id']}",
                str(profile["school"]),
                str(profile["major_class"]),
            )
        else:
            lines = ("fxxkyunyundong", "未登录 · 暂无实名信息", "登录后自动显示水印")
        if lines != self._signature:
            self._signature = lines
            self._lines = lines
            self.update()

    def paintEvent(self, event) -> None:  # noqa: N802 - Qt API
        del event
        painter = QPainter(self)
        try:
            self.paint_watermark(painter, self.width(), self.height())
        finally:
            painter.end()

    def paint_watermark(self, painter: QPainter, width: int, height: int) -> None:
        """在给定画笔上按逻辑尺寸绘制水印；供窗口绘制与离线预览复用同一套布局。"""
        if width <= 0 or height <= 0:
            return
        painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
        painter.setRenderHint(QPainter.RenderHint.TextAntialiasing, True)
        font_main = QFont("Microsoft YaHei UI")
        font_main.setPixelSize(16)
        font_main.setWeight(QFont.Weight.DemiBold)
        font_sub = QFont("Microsoft YaHei UI")
        font_sub.setPixelSize(15)
        font_sub.setWeight(QFont.Weight.Medium)
        metrics_main = QFontMetrics(font_main)
        metrics_sub = QFontMetrics(font_sub)
        line_height_main = 25
        line_height_sub = 23
        line_widths = [
            metrics_main.horizontalAdvance(self._lines[0]),
            metrics_sub.horizontalAdvance(self._lines[1]),
            metrics_sub.horizontalAdvance(self._lines[2]),
        ]
        block_width = max(line_widths)
        block_height = line_height_main + line_height_sub * 2 + 6
        angle = 24.0
        rad = math.radians(angle)
        rotated_width = block_width * math.cos(rad) + block_height * math.sin(rad)
        rotated_height = block_width * math.sin(rad) + block_height * math.cos(rad)
        tile_w = max(390, int(rotated_width + 94))
        tile_h = max(230, int(rotated_height + 70))

        # 中性灰蓝同时适配浅色/深色界面：白底上不刺眼，深色日志框上仍清晰可辨。
        color = QColor(128, 139, 157)
        color.setAlpha(96)
        painter.setPen(color)

        start_x = -tile_w
        start_y = -tile_h
        for row, y in enumerate(range(start_y, height + tile_h, tile_h)):
            offset = (tile_w // 2) if row % 2 else 0
            for x in range(start_x - offset, width + tile_w, tile_w):
                self._draw_tile(
                    painter,
                    QPointF(x + tile_w / 2.0, y + tile_h / 2.0),
                    angle,
                    block_width,
                    block_height,
                    font_main,
                    font_sub,
                    line_height_main,
                    line_height_sub,
                )

    def _draw_tile(
        self,
        painter: QPainter,
        center: QPointF,
        angle: float,
        block_width: int,
        block_height: int,
        font_main: QFont,
        font_sub: QFont,
        line_height_main: int,
        line_height_sub: int,
    ) -> None:
        painter.save()
        try:
            painter.translate(center)
            painter.rotate(-angle)
            metrics_main = QFontMetrics(font_main)
            metrics_sub = QFontMetrics(font_sub)
            y = -block_height / 2.0
            for idx, line in enumerate(self._lines):
                font = font_main if idx == 0 else font_sub
                metrics = metrics_main if idx == 0 else metrics_sub
                painter.setFont(font)
                baseline = y + metrics.ascent()
                x = -metrics.horizontalAdvance(line) / 2.0
                painter.drawText(QPointF(x, baseline), line)
                y += line_height_main if idx == 0 else line_height_sub
        finally:
            painter.restore()


class WatermarkedWebView(QWebEngineView):
    """带原生水印层的 WebEngine 视图。"""

    def __init__(self, parent: QWidget | None = None):
        super().__init__(parent)
        self.watermark = WatermarkOverlay(self)
        self._sync_overlay()

    def _sync_overlay(self) -> None:
        self.watermark.setGeometry(QRect(0, 0, self.width(), self.height()))
        self.watermark.show()
        self.watermark.raise_()

    def resizeEvent(self, event) -> None:  # noqa: N802 - Qt API
        super().resizeEvent(event)
        self._sync_overlay()

    def showEvent(self, event) -> None:  # noqa: N802 - Qt API
        super().showEvent(event)
        QTimer.singleShot(0, self._sync_overlay)

    def keep_watermark_on_top(self) -> None:
        self.watermark.show()
        self.watermark.raise_()
