#!/usr/bin/env python3
"""Verify real XTEST events and JPEG responses against an isolated X11 display.

Requires Tkinter, Pillow, a running WebTerm, and a separate local X11 display
with XTEST. Supply WEBTERM_PASSWORD and pass the display, for example :91.
"""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from io import BytesIO
import json
import os
from threading import Event
import time
import tkinter as tk
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from PIL import Image


def verify(args, events, ready):

    def rpc(method, params=None, authenticated=True):
        query = "?" + urlencode({"passwd": os.environ["WEBTERM_PASSWORD"]}) if authenticated else ""
        body = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}}
        request = Request(
            args.url.rstrip("/") + "/mcp" + query,
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json"},
        )
        with urlopen(request, timeout=15) as response:
            return json.load(response)["result"]

    def call(action, **kwargs):
        return rpc("tools/call", {"name": "computer_use", "arguments": {
            "display": args.display, "action": action, **kwargs,
        }})

    def shot(action=None, **kwargs):
        if action is None:
            result = rpc("tools/call", {"name": "computer_use", "arguments": {
                "display": args.display, **kwargs,
            }})
        else:
            result = call(action, **kwargs)
        assert not result["isError"], result["content"][0]
        block, = result["content"]
        assert (block["type"], block["mimeType"]) == ("image", "image/jpeg")
        jpeg = base64.b64decode(block["data"], validate=True)
        meta = result["structuredContent"]
        assert (meta["display"], meta["bytes"]) == (args.display, len(jpeg))
        with Image.open(BytesIO(jpeg)) as image:
            assert image.format == "JPEG" and image.size == (meta["width"], meta["height"])
            return image.getpixel((380, 260))

    assert ready.wait(timeout=5)
    try:
        rpc("tools/list", authenticated=False)
    except HTTPError as error:
        assert error.code == 401
    else:
        raise AssertionError("unauthenticated MCP request succeeded")

    tool = next(tool for tool in rpc("tools/list")["tools"] if tool["name"] == "computer_use")
    assert tool["inputSchema"]["properties"]["display"]["default"] == ":0"
    assert "actions" in tool["inputSchema"]["properties"]
    assert tool["inputSchema"]["properties"]["points"]["minItems"] == 2
    assert call("screenshot", display="remote:0")["isError"]
    assert call("screenshot", x=5)["isError"]
    assert call("click", x=-1, y=50)["isError"]
    targets = [{"x": 115, "y": 150}, {"x": 250, "y": 160}]
    assert call("click", points=targets, x=10, y=10)["isError"]
    assert call("click", points=targets, count=2)["isError"]
    assert call("click", points=[targets[0], {"x": -1, "y": 50}])["isError"]
    assert call("scroll", direction="down", x=50)["isError"]
    assert call("drag", path=[{"x": 50, "y": 50}])["isError"]
    assert call("type", keys=["Ctrl+A", "ThisKeyDoesNotExist"])["isError"]
    assert not events

    start = time.monotonic()
    before = shot("screenshot")
    assert time.monotonic() - start < 1, "screenshot retained the old one-second delay"
    shot("move", x=80, y=100)
    assert ("move", 80, 100, 0) in events, events

    after = shot("click", x=80, y=100, count=2)
    assert before[2] > 160 and after[1] > 160 and after[2] < 100, (before, after)
    assert sum(row[:2] == ("press", 1) for row in events) == 2, events
    shot("click", x=90, y=100, button="right")
    assert ("press", 3, 90, 100) in events and ("release", 3, 90, 100) in events, events

    start = len(events)
    shot("click", points=targets)
    assert [row for row in events[start:] if row[0] in ("press", "release")] == [
        ("press", 1, 115, 150), ("release", 1, 115, 150),
        ("press", 1, 250, 160), ("release", 1, 250, 160),
    ], events[start:]

    start = len(events)
    shot(actions=[{"action": "click", "x": 115, "y": 150},
                  {"action": "type", "text": "hello"}], settle_ms=50)
    batch = events[start:]
    assert ("press", 1, 115, 150) in batch, batch
    assert "".join(row[2] for row in batch if row[0] == "key" and row[2].isprintable()) == "hello", batch
    assert batch.index(("press", 1, 115, 150)) < next(i for i, row in enumerate(batch) if row[0] == "key"), batch
    assert call("click", x=30, y=30, actions=[{"action": "click", "x": 50, "y": 50}])["isError"]
    assert rpc("tools/call", {"name": "computer_use", "arguments": {"display": args.display, "actions": []}})["isError"]
    start = len(events)
    assert rpc("tools/call", {"name": "computer_use", "arguments": {"display": args.display, "actions": [
        {"action": "click", "x": 115, "y": 150}, {"action": "click", "x": -1, "y": 50}]}})["isError"]
    assert not events[start:], events[start:]
    assert rpc("tools/call", {"name": "computer_use", "arguments": {"display": args.display, "actions": [
        {"action": "click", "x": 115, "y": 150}, {"action": "type", "keys": ["ThisKeyDoesNotExist"]}]}})["isError"]
    assert not events[start:], events[start:]

    for direction, button in [("up", 4), ("down", 5), ("left", 6), ("right", 7)]:
        start = len(events)
        shot("scroll", x=95, y=100, direction=direction, ticks=2)
        assert events[start:].count(("press", button, 95, 100)) == 2, events[start:]

    start = len(events)
    shot("drag", path=[{"x": 70, "y": 210}, {"x": 170, "y": 105}, {"x": 280, "y": 210}],
         duration_ms=650)
    drag = events[start:]
    assert ("press", 1, 70, 210) in drag and ("release", 1, 280, 210) in drag, drag
    assert any(kind == "move" and 130 < x < 220 and y < 125 and state & 256
               for kind, x, y, state in drag if kind == "move"), drag
    shot("move", x=300, y=200)
    assert events[-1] == ("move", 300, 200, 0), events[-1]

    start = len(events)
    shot("type", text="aB!?", keys=["Return", "Ctrl+Shift+X", "Meta+F8"])
    keys = [row for row in events[start:] if row[0] == "key"]
    assert "".join(char for _, _, char, _ in keys if char.isprintable()) == "aB!?", keys
    assert any(name == "Return" for _, name, _, _ in keys), keys
    assert any(name.lower() == "x" and state & 5 == 5 for _, name, _, state in keys), keys
    assert any(name == "F8" and state & 64 for _, name, _, state in keys), keys

    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(shot, "drag", path=[{"x": 300, "y": 100}, {"x": 320, "y": 100}],
                              duration_ms=1000)
        deadline = time.monotonic() + 5
        while ("press", 1, 300, 100) not in events and time.monotonic() < deadline:
            time.sleep(0.01)
        assert ("press", 1, 300, 100) in events
        busy = call("screenshot")
        assert busy["isError"] and "active" in busy["content"][0]["text"], busy
        pending.result()
    # A tracked screenshot must be retrievable as the exact original JPEG and
    # neither the replay index nor frame bytes are public.
    task = f"Computer replay integration {time.time_ns()}"
    tracked = call("screenshot", task=task, summary="90/100 Testing replay")
    assert not tracked["isError"], tracked
    original = base64.b64decode(tracked["content"][0]["data"], validate=True)
    replay_path = "/api/v1/computer-replay/tasks"
    try:
        urlopen(args.url.rstrip("/") + replay_path, timeout=15)
    except HTTPError as error:
        assert error.code == 401
    else:
        raise AssertionError("unauthenticated replay index succeeded")
    login = Request(args.url.rstrip("/") + "/api/v1/login",
                    data=json.dumps({"password": os.environ["WEBTERM_PASSWORD"]}).encode(),
                    headers={"Content-Type": "application/json", "Origin": args.url.rstrip("/")})
    with urlopen(login, timeout=15) as response:
        session = json.load(response)["session_token"]

    def replay_get(path):
        request = Request(args.url.rstrip("/") + path, headers={"x-webterm-session": session})
        return urlopen(request, timeout=15)

    with replay_get(replay_path) as response:
        tasks = json.load(response)["tasks"]
    item = next(item for item in tasks if item["name"] == task)
    assert item["frame_count"] >= 1, item
    with replay_get(replay_path + "/" + str(item["id"])) as response:
        detail = json.load(response)
    assert detail["task"]["name"] == task, detail
    frame = next(frame for entry in detail["entries"] for frame in entry["frames"])
    try:
        urlopen(args.url.rstrip("/") + frame["url"], timeout=15)
    except HTTPError as error:
        assert error.code == 401
    else:
        raise AssertionError("unauthenticated replay frame succeeded")
    with replay_get(frame["url"]) as response:
        assert response.headers.get_content_type() == "image/jpeg"
        assert "no-store" in response.headers.get("Cache-Control", "")
        assert response.read() == original
    print(f"Verified authenticated X11 input, JPEG captures and replay on {args.display}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("display", help="isolated display, for example :91")
    parser.add_argument("--url", default="http://127.0.0.1:10000")
    args = parser.parse_args()
    if args.display.split(".")[0] == ":0":
        parser.error("use a dedicated test display so test input cannot interrupt the desktop")

    window = tk.Tk(screenName=args.display)
    window.overrideredirect(True)
    window.geometry("460x300+0+0")
    window.configure(background="#1544d0")
    window.events = []
    ready = Event()
    window.bind("<Motion>", lambda e: window.events.append(("move", e.x_root, e.y_root, e.state)))

    def press(event):
        window.events.append(("press", event.num, event.x_root, event.y_root))
        if event.num == 1:
            window.after(30, lambda: window.configure(background="#28c237"))

    window.bind("<ButtonPress>", press)

    def wheel(event):
        # Tk can translate X11 wheel buttons into mouse-wheel events.
        button = (6 if event.delta > 0 else 7) if event.state & 1 else (4 if event.delta > 0 else 5)
        window.events.append(("press", button, event.x_root, event.y_root))

    window.bind("<MouseWheel>", wheel)
    window.bind("<Shift-MouseWheel>", wheel)
    window.bind("<ButtonRelease>",
                lambda e: window.events.append(("release", e.num, e.x_root, e.y_root)))
    window.bind("<KeyPress>",
                lambda e: window.events.append(("key", e.keysym, e.char, e.state)))

    def focus():
        window.focus_force()
        ready.set()

    window.after(100, focus)
    with ThreadPoolExecutor(max_workers=1) as pool:
        checked = pool.submit(verify, args, window.events, ready)

        def stop_when_done():
            if checked.done():
                window.destroy()
            else:
                window.after(50, stop_when_done)

        window.after(50, stop_when_done)
        window.mainloop()
        checked.result()


if __name__ == "__main__":
    main()
