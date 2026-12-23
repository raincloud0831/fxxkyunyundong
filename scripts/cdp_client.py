# -*- coding: utf-8 -*-
"""QA helper: evaluate JS in the running WebEngine via its remote-debugging port."""
from __future__ import annotations

import json
import sys
import time
import urllib.request

import websocket


def targets(port: int = 9333) -> list[dict]:
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/json", timeout=5) as resp:
        return json.loads(resp.read().decode("utf-8"))


def evaluate(expr: str, port: int = 9333, timeout: float = 20.0):
    pages = [t for t in targets(port) if t.get("type") == "page"]
    if not pages:
        raise RuntimeError("no debuggable page")
    ws = websocket.create_connection(pages[0]["webSocketDebuggerUrl"], timeout=timeout)
    try:
        ws.send(json.dumps({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {"expression": expr, "awaitPromise": True, "returnByValue": True},
        }))
        deadline = time.time() + timeout
        while time.time() < deadline:
            msg = json.loads(ws.recv())
            if msg.get("id") != 1:
                continue
            result = msg.get("result", {})
            if "exceptionDetails" in result:
                raise RuntimeError(json.dumps(result["exceptionDetails"], ensure_ascii=False))
            return result.get("result", {}).get("value")
        raise TimeoutError("evaluate timed out")
    finally:
        ws.close()


if __name__ == "__main__":
    port_no = int(sys.argv[1]) if len(sys.argv) > 1 else 9333
    code = sys.argv[2] if len(sys.argv) > 2 else sys.stdin.read()
    output = evaluate(code, port_no)
    if isinstance(output, (dict, list)):
        print(json.dumps(output, ensure_ascii=False, indent=2))
    else:
        print(output)

