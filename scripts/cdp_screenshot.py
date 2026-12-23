# -*- coding: utf-8 -*-
"""QA helper: capture only the WebEngine page via Chrome DevTools Protocol."""
from __future__ import annotations

import base64
import json
import sys
from pathlib import Path

import websocket

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cdp_client


def capture(port: int, path: str) -> None:
    pages = [t for t in cdp_client.targets(port) if t.get("type") == "page"]
    if not pages:
        raise RuntimeError("no debuggable page")
    ws = websocket.create_connection(pages[0]["webSocketDebuggerUrl"], timeout=20)
    try:
        ws.send(json.dumps({
            "id": 1,
            "method": "Page.captureScreenshot",
            "params": {"format": "png", "captureBeyondViewport": False},
        }))
        while True:
            msg = json.loads(ws.recv())
            if msg.get("id") == 1:
                Path(path).parent.mkdir(parents=True, exist_ok=True)
                Path(path).write_bytes(base64.b64decode(msg["result"]["data"]))
                return
    finally:
        ws.close()


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 9333
    out = sys.argv[2] if len(sys.argv) > 2 else "page.png"
    capture(port, out)
    print(out)

