# -*- coding: utf-8 -*-
"""统一的运行目录与外部配置读取。

源码运行时继续沿用项目根目录下的 data/ 与 logs/；打包为单文件 EXE 后，
静态资源位于 PyInstaller 的临时解包目录，而账号、日志、激活状态等持久数据
必须落在可写且不会随进程退出而消失的目录，因此统一使用
%LOCALAPPDATA%\\FxxkYunYundong。
"""
from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

APP_NAME = "FxxkYunYundong"


def is_frozen() -> bool:
    return bool(getattr(sys, "frozen", False) and hasattr(sys, "_MEIPASS"))


def resource_dir() -> Path:
    """只读资源目录（static 等）。"""
    if is_frozen():
        return Path(sys._MEIPASS).resolve()  # type: ignore[attr-defined]
    return Path(__file__).resolve().parent


def _env_root() -> Path | None:
    raw = os.environ.get("FXXK_DATA_DIR", "").strip()
    if not raw:
        return None
    return Path(raw).expanduser().resolve()


def app_data_root() -> Path:
    """可写持久目录。"""
    override = _env_root()
    if override is not None:
        return override
    if is_frozen():
        base = os.environ.get("LOCALAPPDATA") or str(Path.home() / "AppData" / "Local")
        return Path(base) / APP_NAME
    return Path(__file__).resolve().parent


def data_dir() -> Path:
    path = app_data_root() / "data"
    path.mkdir(parents=True, exist_ok=True)
    return path


def logs_dir() -> Path:
    path = app_data_root() / "logs"
    path.mkdir(parents=True, exist_ok=True)
    return path


def executable_dir() -> Path:
    if getattr(sys, "frozen", False):
        return Path(sys.executable).resolve().parent
    return Path(__file__).resolve().parent


def activation_settings_path() -> Path | None:
    """优先读取 EXE 同目录的 activation_settings.json，其次读源码根目录。"""
    candidates: list[Path] = []
    env_path = os.environ.get("FXXK_ACTIVATION_SETTINGS", "").strip()
    if env_path:
        candidates.append(Path(env_path).expanduser().resolve())
    candidates.append(executable_dir() / "activation_settings.json")
    source_candidate = Path(__file__).resolve().parent / "activation_settings.json"
    if source_candidate not in candidates:
        candidates.append(source_candidate)
    for path in candidates:
        if path.is_file():
            return path
    return None


def _safe_group_url(raw: Any) -> str:
    """只允许通过客户端打开可信的 QQ 加群 https 页面。"""
    url = str(raw or "").strip()
    if not url:
        return ""
    try:
        parsed = urlparse(url)
    except ValueError:
        return ""
    host = (parsed.hostname or "").lower()
    if parsed.scheme != "https":
        return ""
    if host == "qm.qq.com" or host == "jq.qq.com" or host.endswith(".qq.com"):
        return url
    return ""


def activation_settings() -> dict[str, str]:
    raw: dict[str, Any] = {}
    path = activation_settings_path()
    if path is not None:
        try:
            loaded = json.loads(path.read_text(encoding="utf-8-sig"))
            if isinstance(loaded, dict):
                raw = loaded
        except (OSError, ValueError):
            raw = {}
    group = str(os.environ.get("FXXK_QQ_GROUP") or raw.get("qq_group") or "").strip()
    url = str(os.environ.get("FXXK_QQ_GROUP_URL") or raw.get("qq_group_url") or "").strip()
    group = "".join(ch for ch in group if ch.isdigit() or ch in "-_")[:24]
    return {"qq_group": group, "qq_group_url": _safe_group_url(url)}
