# -*- coding: utf-8 -*-
"""Rust GUI 的 Python 业务后端（stdio NDJSON-RPC）。

协议：
  请求（stdin，每行一条 JSON）：{"id": 1, "method": "activation_status", "payload": {...}}
  响应（stdout，每行一条 JSON）：{"id": 1, "result": {...}}

stdout 只用于协议；业务日志和第三方输出统一重定向到 stderr。
激活门禁在业务后端再次强制执行，不依赖前端遮罩或 Rust 侧判断。
"""
from __future__ import annotations

import concurrent.futures
import json
import os
import sys
import threading
import traceback
from typing import Any

PRE_ACTIVATION_METHODS = {"activation_status", "activation_activate"}


def _serve() -> int:
    protocol_out = sys.stdout
    # 业务代码的 print 绝不能污染 stdout 协议流。
    sys.stdout = sys.stderr
    for stream in (protocol_out,):
        try:
            stream.reconfigure(encoding="utf-8", newline="\n")
        except Exception:
            pass
    for stream in (sys.stdin, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

    import bridge as backend_bridge

    bridge = backend_bridge.Bridge()
    license_manager = backend_bridge.LICENSE
    write_lock = threading.Lock()

    def send(obj: dict[str, Any]) -> None:
        line = json.dumps(obj, ensure_ascii=True, separators=(",", ":"), default=str)
        with write_lock:
            try:
                protocol_out.write(line + "\n")
                protocol_out.flush()
            except (BrokenPipeError, OSError):
                pass

    def dispatch(method: str, payload: Any) -> Any:
        if method == "__ping":
            return {"ok": True, "pong": True}
        if not isinstance(method, str) or not method or method.startswith("_"):
            return {"__error": f"不支持的调用: {method}"}
        if method not in PRE_ACTIVATION_METHODS:
            try:
                if not license_manager.status().get("activated"):
                    return {"__error": "软件尚未激活或激活已过期，请先完成设备激活"}
            except Exception:
                return {"__error": "读取激活状态失败，请稍后重试"}
        fn = getattr(bridge, method, None)
        if fn is None or not callable(fn):
            return {"__error": f"不支持的调用: {method}"}
        try:
            return fn(payload)
        except Exception as exc:  # noqa: BLE001
            try:
                backend_bridge.services.logger.exception("[rust-backend] 调用失败: %s", exc)
            except Exception:
                pass
            return {"__error": str(exc) or type(exc).__name__}

    def handle(req: Any) -> None:
        request_id = None
        try:
            if not isinstance(req, dict):
                return
            request_id = req.get("id")
            method = req.get("method")
            payload = req.get("args", req.get("payload"))
            result = dispatch(method, payload)  # type: ignore[arg-type]
            send({"id": request_id, "result": result})
        except Exception as exc:  # noqa: BLE001
            try:
                traceback.print_exc()
            except Exception:
                pass
            send({"id": request_id, "result": {"__error": f"后端处理失败：{exc}"}})

    pool = concurrent.futures.ThreadPoolExecutor(
        max_workers=max(8, min(32, (os.cpu_count() or 4) * 2)),
        thread_name_prefix="rust-backend-rpc",
    )
    try:
        for raw in sys.stdin:
            line = raw.strip()
            if not line:
                continue
            try:
                request = json.loads(line)
            except ValueError as exc:
                send({"id": None, "result": {"__error": f"请求不是合法 JSON：{exc}"}})
                continue
            pool.submit(handle, request)
    except KeyboardInterrupt:
        pass
    finally:
        # 关闭 stdin（Rust 窗口退出）时直接结束，避免长网络请求拖住整个进程。
        try:
            protocol_out.flush()
        except Exception:
            pass
        os._exit(0)


if __name__ == "__main__":
    raise SystemExit(_serve())

