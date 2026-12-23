# -*- coding: utf-8 -*-
"""客户端激活状态、防回拨与实名水印信息管理。"""
from __future__ import annotations

import json
import os
import threading
import time
from datetime import datetime
from pathlib import Path
from typing import Any

import activation_core
import app_paths
import secure_store
from activation_core import (
    ActivationError,
    ClockError,
    DeviceMismatchError,
    TokenExpiredError,
    TokenFormatError,
    TokenSignatureError,
)

PROFILE_FIELDS = ("name", "student_id", "school", "major_class")
PROFILE_LABELS = {
    "name": "姓名",
    "student_id": "学号",
    "school": "学校",
    "major_class": "专业班级",
}
PROFILE_MAX_LEN = {
    "name": 20,
    "student_id": 24,
    "school": 32,
    "major_class": 32,
}
_CLOCK_ROLLBACK_TOLERANCE = 300
_STATE_WRITE_INTERVAL = 30


def normalize_profile(raw: Any) -> dict[str, str]:
    if not isinstance(raw, dict):
        raise ActivationError("请完整填写使用人信息（姓名、学号、学校、专业班级）")
    result: dict[str, str] = {}
    for key in PROFILE_FIELDS:
        text = " ".join(str(raw.get(key) or "").split())
        if not text:
            raise ActivationError(f"请填写{PROFILE_LABELS[key]}，用于全界面防扩散水印")
        if len(text) > PROFILE_MAX_LEN[key]:
            raise ActivationError(f"{PROFILE_LABELS[key]}不能超过 {PROFILE_MAX_LEN[key]} 个字符")
        if any(ord(ch) < 32 or ch in "\u202a\u202b\u202c\u202d\u202e" for ch in text):
            raise ActivationError(f"{PROFILE_LABELS[key]}包含不支持的字符")
        result[key] = text
    return result


def _clean_text(value: Any, limit: int, fallback: str) -> str:
    text = " ".join(str(value or "").split())
    text = "".join(ch for ch in text if ord(ch) >= 32 and ch not in "\u202a\u202b\u202c\u202d\u202e")
    if not text:
        text = fallback
    if len(text) > limit:
        text = text[:max(1, limit - 1)] + "…"
    return text


def profile_from_session(session: Any) -> dict[str, str]:
    """从原登录接口返回的学生信息中提取水印资料，不修改登录请求或响应。"""
    data = session if isinstance(session, dict) else {}
    name = data.get("realName") or data.get("nickName") or data.get("user") or data.get("studentId")
    student_id = data.get("studentId") or data.get("user")
    school = data.get("school") or data.get("schoolName") or data.get("school_name")
    major = " ".join(str(data.get("major") or "").split())
    class_name = " ".join(str(data.get("className") or "").split())
    if major and class_name:
        major_class = class_name if major in class_name else f"{major} {class_name}"
    else:
        major_class = major or class_name or str(data.get("faculty") or "").strip()
    profile = {
        "name": _clean_text(name, PROFILE_MAX_LEN["name"], "未知用户"),
        "student_id": _clean_text(student_id, PROFILE_MAX_LEN["student_id"], "未提供"),
        "school": _clean_text(school, PROFILE_MAX_LEN["school"], "未提供"),
        "major_class": _clean_text(major_class, PROFILE_MAX_LEN["major_class"], "未提供"),
    }
    return normalize_profile(profile)


def _format_time(timestamp: int | float | None) -> str:
    if not timestamp:
        return ""
    return datetime.fromtimestamp(float(timestamp)).strftime("%Y-%m-%d %H:%M")


class LicenseManager:
    def __init__(self, data_dir: str | os.PathLike[str] | None = None):
        self.data_dir = Path(data_dir) if data_dir else app_paths.data_dir()
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self._state_path = self.data_dir / "activation_state.json"
        self._profile_path = self.data_dir / "watermark_profile.json"
        self._lock = threading.RLock()
        self._profile = self._load_profile()
        self._revision = 1 if self._profile else 0
        self._machine_code: str | None = None
        self._last_state_write = 0.0

    # ── 实名水印资料 ──
    def _load_profile(self) -> dict[str, str] | None:
        if not self._profile_path.is_file():
            return None
        try:
            raw = json.loads(self._profile_path.read_text(encoding="utf-8"))
            profile = normalize_profile(raw.get("profile") if isinstance(raw, dict) and "profile" in raw else raw)
        except Exception:
            return None
        return profile

    def current_profile(self) -> dict[str, str] | None:
        with self._lock:
            return dict(self._profile) if self._profile else None

    def revision(self) -> int:
        with self._lock:
            return self._revision

    def update_profile_from_login(self, session: Any) -> dict[str, str]:
        """仅由桥接层在登录/恢复会话成功后调用，前端无法直接写入水印身份。"""
        profile = profile_from_session(session)
        with self._lock:
            payload = {
                "version": 1,
                "profile": profile,
                "updated_at": int(time.time()),
            }
            tmp = self._profile_path.with_name(
                f"{self._profile_path.name}.{os.getpid()}.tmp"
            )
            tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
            tmp.replace(self._profile_path)
            self._profile = profile
            self._revision += 1
            return dict(profile)

    # ── 激活状态 ──
    def machine_code(self) -> str:
        with self._lock:
            if self._machine_code is None:
                self._machine_code = activation_core.platform_machine_code()
            return self._machine_code

    def _load_state(self) -> tuple[dict[str, Any] | None, str]:
        if not self._state_path.is_file():
            return None, "missing"
        try:
            wrapper = json.loads(self._state_path.read_text(encoding="utf-8"))
            if not isinstance(wrapper, dict) or not wrapper.get("protected"):
                return None, "corrupt"
            plain = secure_store.unprotect(str(wrapper["protected"]))
            state = json.loads(plain)
            if not isinstance(state, dict) or not state.get("token"):
                return None, "corrupt"
            return state, ""
        except Exception:
            return None, "corrupt"

    def _save_state(self, state: dict[str, Any]) -> None:
        protected = secure_store.protect(json.dumps(state, ensure_ascii=False))
        payload = {"version": 1, "protected": protected}
        tmp = self._state_path.with_name(f"{self._state_path.name}.{os.getpid()}.tmp")
        tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
        tmp.replace(self._state_path)
        self._last_state_write = time.time()

    def _status_payload(
        self,
        *,
        activated: bool,
        reason: str = "",
        expired: bool = False,
        issued_at: int | None = None,
        expires_at: int | None = None,
        remaining_seconds: int = 0,
    ) -> dict[str, Any]:
        profile = self.current_profile()
        settings = app_paths.activation_settings()
        days_left = 0
        if activated and remaining_seconds > 0:
            days_left = (remaining_seconds + 86399) // 86400
        return {
            "activated": activated,
            "reason": reason,
            "expired": expired,
            "machine_code": self.machine_code(),
            "profile": profile or {},
            "profile_complete": bool(profile),
            "issued_at": issued_at,
            "expires_at": expires_at,
            "issued_at_text": _format_time(issued_at),
            "expires_at_text": _format_time(expires_at),
            "remaining_seconds": int(max(0, remaining_seconds)),
            "days_left": int(days_left),
            "days_valid": activation_core.VALID_DAYS,
            "qq_group": settings["qq_group"],
            "qq_group_url": settings["qq_group_url"],
            "now": int(time.time()),
        }

    def status(self, now: float | None = None, persist: bool = True) -> dict[str, Any]:
        current = float(now if now is not None else time.time())
        with self._lock:
            state, problem = self._load_state()
            if state is None:
                reason = (
                    "本机激活状态损坏，请重新输入激活码"
                    if problem == "corrupt"
                    else "当前设备尚未激活"
                )
                return self._status_payload(activated=False, reason=reason)
            last_seen = float(state.get("last_seen") or 0)
            try:
                if last_seen > current + _CLOCK_ROLLBACK_TOLERANCE:
                    raise ClockError("检测到系统时间回退，请校准系统时间后重试")
                info = activation_core.verify_token(
                    state.get("token"), self.machine_code(), now=current
                )
            except TokenExpiredError:
                return self._status_payload(
                    activated=False,
                    reason="激活已过期，请重新加群获取激活码",
                    expired=True,
                    issued_at=int(state.get("issued_at") or 0) or None,
                    expires_at=int(state.get("expires_at") or 0) or None,
                )
            except TokenSignatureError:
                return self._status_payload(
                    activated=False, reason="本机激活状态无效，请重新输入激活码"
                )
            except DeviceMismatchError:
                return self._status_payload(
                    activated=False, reason="本机激活状态与设备不匹配，请重新激活"
                )
            except ClockError as exc:
                return self._status_payload(activated=False, reason=str(exc))
            except ActivationError as exc:
                return self._status_payload(activated=False, reason=str(exc))

            if persist and current > last_seen + _STATE_WRITE_INTERVAL:
                state["last_seen"] = int(current)
                try:
                    self._save_state(state)
                except OSError:
                    pass
            return self._status_payload(
                activated=True,
                issued_at=info["issued_at"],
                expires_at=info["expires_at"],
                remaining_seconds=info["remaining_seconds"],
            )

    def activate(self, token: Any, now: float | None = None) -> dict[str, Any]:
        """验证并保存激活状态。签名错误不写盘；到期时间以签发时间为准。"""
        current = float(now if now is not None else time.time())
        with self._lock:
            try:
                info = activation_core.verify_token(token, self.machine_code(), now=current)
            except ActivationError:
                raise
            state = {
                "version": 1,
                "token": str(token).strip(),
                "machine_code": self.machine_code(),
                "issued_at": info["issued_at"],
                "expires_at": info["expires_at"],
                "activated_at": int(current),
                "last_seen": int(current),
            }
            self._save_state(state)
            return self.status(now=current, persist=False)
