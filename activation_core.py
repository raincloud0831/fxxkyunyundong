# -*- coding: utf-8 -*-
"""设备机器码与离线激活码校验（客户端只做验证）。"""
from __future__ import annotations

import base64
import ctypes
import hashlib
import os
import platform
import re
import struct
import uuid
from datetime import datetime, timezone
from typing import Any

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

MACHINE_PREFIX = "FXYD"
TOKEN_PREFIX = "FXYD1."
VALID_DAYS = 7
VALID_SECONDS = VALID_DAYS * 24 * 60 * 60
TOKEN_MAGIC = b"FYD1"
SIGN_DOMAIN = b"fxxkyunyundong.activation.v1\x00"

# 用于离线验签的 Ed25519 公钥。
PUBLIC_KEY_B64 = "o76tU0lYoJoqgEGV1cBJSXS3kI5Sfo90nxgKhcNjhVE"

_PAYLOAD = struct.Struct(">4s10sIB")
_SIGNATURE_LEN = 64
_TOKEN_BYTES = _PAYLOAD.size + _SIGNATURE_LEN
_B32_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
_B32_MAP = {c: i for i, c in enumerate(_B32_ALPHABET)}
_B32_MAP.update({"O": 0, "I": 1, "L": 1})
_MACHINE_RE = re.compile(r"^FXYD(?:-[0-9A-HJKMNP-TV-Z]{4}){4}$")
_CLOCK_SKEW_SECONDS = 300


class ActivationError(ValueError):
    """激活流程中可直接展示给用户的错误。"""


class TokenFormatError(ActivationError):
    pass


class TokenSignatureError(ActivationError):
    pass


class DeviceMismatchError(ActivationError):
    pass


class TokenExpiredError(ActivationError):
    pass


class ClockError(ActivationError):
    pass


def _encode_b32(raw: bytes) -> str:
    """RFC 4648 base32 的 Crockford 字母表，无填充。"""
    if not raw:
        return ""
    bits = int.from_bytes(raw, "big")
    bit_len = len(raw) * 8
    out = []
    for shift in range(bit_len - 5, -1, -5):
        if shift >= 0:
            out.append(_B32_ALPHABET[(bits >> shift) & 31])
        else:
            out.append(_B32_ALPHABET[(bits << (-shift)) & 31])
    return "".join(out)


def _decode_b32(text: str) -> bytes:
    if not text:
        return b""
    value = 0
    for char in text:
        if char not in _B32_MAP:
            raise TokenFormatError("机器码格式不正确，请从客户端完整复制")
        value = (value << 5) | _B32_MAP[char]
    extra = len(text) * 5 % 8
    value >>= extra
    return value.to_bytes(len(text) * 5 // 8, "big")


def format_machine_tag(tag: bytes) -> str:
    if len(tag) != 10:
        raise ValueError("machine tag must be 10 bytes")
    encoded = _encode_b32(tag)
    return MACHINE_PREFIX + "-" + "-".join(encoded[i:i + 4] for i in range(0, len(encoded), 4))


def normalize_machine_code(value: Any) -> str:
    text = re.sub(r"[^0-9A-Za-z]", "", str(value or "")).upper()
    if text.startswith(MACHINE_PREFIX):
        text = text[len(MACHINE_PREFIX):]
    text = text.translate(str.maketrans({"O": "0", "I": "1", "L": "1"}))
    if len(text) != 16 or any(ch not in _B32_ALPHABET for ch in text):
        raise TokenFormatError("机器码格式不正确，应为 FXYD-XXXX-XXXX-XXXX-XXXX")
    code = MACHINE_PREFIX + "-" + "-".join(text[i:i + 4] for i in range(0, 16, 4))
    if not _MACHINE_RE.match(code):
        raise TokenFormatError("机器码格式不正确，应为 FXYD-XXXX-XXXX-XXXX-XXXX")
    return code


def machine_tag(machine_code: Any) -> bytes:
    code = normalize_machine_code(machine_code)
    tag = _decode_b32(code[5:].replace("-", ""))
    if len(tag) != 10:
        raise TokenFormatError("机器码格式不正确")
    return tag


def build_machine_code(machine_guid: str, volume_serial: str) -> str:
    """由两项稳定设备信息派生 80 位机器码。"""
    material = (
        "fxxk-yunyundong:device:v1\x00"
        + str(machine_guid or "").strip().lower()
        + "\x00"
        + str(volume_serial or "").strip().lower()
    ).encode("utf-8")
    tag = hashlib.sha256(material).digest()[:10]
    return format_machine_tag(tag)


def _windows_machine_guid() -> str:
    if os.name != "nt":
        return ""
    try:
        import winreg
        flags = winreg.KEY_READ | getattr(winreg, "KEY_WOW64_64KEY", 0)
        with winreg.OpenKey(
            winreg.HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Cryptography",
            0,
            flags,
        ) as key:
            value, _kind = winreg.QueryValueEx(key, "MachineGuid")
            return str(value or "").strip()
    except OSError:
        return ""


def _windows_volume_serial() -> str:
    if os.name != "nt":
        return ""
    try:
        from ctypes import wintypes
        root = (os.environ.get("SystemDrive") or "C:") + "\\"
        serial = wintypes.DWORD(0)
        ok = ctypes.windll.kernel32.GetVolumeInformationW(
            ctypes.c_wchar_p(root), None, 0, ctypes.byref(serial), None, None, None, 0
        )
        return f"{int(serial.value):08X}" if ok else ""
    except Exception:
        return ""


def platform_machine_identity() -> tuple[str, str]:
    """返回 (系统 MachineGuid, 系统盘卷序列号)；全拿不到时退化为稳定主机信息。"""
    if os.name == "nt":
        guid = _windows_machine_guid()
        serial = _windows_volume_serial()
        if guid or serial:
            # 两项都拿不到时不会进入这里；只有一项时仍能稳定派生。
            return guid, serial
    return f"host:{platform.node()}:{uuid.getnode():012X}", "fallback"


def platform_machine_code() -> str:
    guid, serial = platform_machine_identity()
    return build_machine_code(guid, serial)


def _normalize_token(value: Any) -> str:
    text = re.sub(r"\s+", "", str(value or ""))
    if not text:
        raise TokenFormatError("请输入激活码")
    if len(text) < 6 or text[:5].upper() != "FXYD1" or text[5] not in ".-_:":
        raise TokenFormatError("激活码格式不正确，请以 FXYD1. 开头并完整复制")
    body = text[6:]
    if not re.fullmatch(r"[A-Za-z0-9_-]+", body):
        raise TokenFormatError("激活码中含有无法识别的字符，请重新复制")
    return body


def _b64decode(body: str) -> bytes:
    try:
        raw = base64.urlsafe_b64decode((body + "=" * (-len(body) % 4)).encode("ascii"))
    except Exception as exc:  # noqa: BLE001
        raise TokenFormatError("激活码格式不正确，请重新复制") from exc
    if len(raw) != _TOKEN_BYTES:
        raise TokenFormatError("激活码长度不正确，请完整复制")
    return raw


def verify_token(token: Any, machine_code: Any, now: float | None = None) -> dict[str, Any]:
    """校验签名、设备绑定、生成时间与 7 天有效期；失败抛出 ActivationError 子类。"""
    body = _normalize_token(token)
    raw = _b64decode(body)
    payload, signature = raw[:_PAYLOAD.size], raw[_PAYLOAD.size:]
    magic, tag, issued, days = _PAYLOAD.unpack(payload)
    if magic != TOKEN_MAGIC or days != VALID_DAYS:
        raise TokenFormatError("激活码版本或有效期不正确")
    pk_raw = base64.urlsafe_b64decode(PUBLIC_KEY_B64 + "=" * (-len(PUBLIC_KEY_B64) % 4))
    public_key = Ed25519PublicKey.from_public_bytes(pk_raw)
    try:
        public_key.verify(signature, SIGN_DOMAIN + payload)
    except InvalidSignature as exc:
        raise TokenSignatureError("激活码无效或已被篡改，请重新获取") from exc
    expected_tag = machine_tag(machine_code)
    if tag != expected_tag:
        raise DeviceMismatchError("激活码与当前设备不匹配，请重新获取本机激活码")
    current = float(now if now is not None else datetime.now(timezone.utc).timestamp())
    if issued > current + _CLOCK_SKEW_SECONDS:
        raise ClockError("激活码时间晚于本机时间，请校准系统时间后重试")
    expires = issued + VALID_SECONDS
    if current >= expires:
        raise TokenExpiredError("激活码已过期（自签发起 7 天有效），请重新加群获取")
    return {
        "issued_at": issued,
        "expires_at": expires,
        "days": VALID_DAYS,
        "remaining_seconds": max(0, int(expires - current)),
    }
