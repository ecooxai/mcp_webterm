#!/usr/bin/env python3
"""Exercise the action and file tools through the Python MCP SDK (mcp and httpx required)."""
import asyncio
import base64
import json
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import wave
import zlib

import httpx
from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client

BIN = Path(os.environ.get("WEBTERM_TEST_BIN", "target/debug/webterm")).resolve()


async def verify(url, token, workspace):
    async with (
        httpx.AsyncClient(headers={"Authorization": f"Bearer {token}"}, timeout=30) as http,
        streamable_http_client(url + "/mcp", http_client=http) as (reader, writer, _),
        ClientSession(reader, writer) as client,
    ):
        init = await client.initialize()
        assert init.serverInfo.name == "webterm"
        assert "1,000 words" in init.instructions and "8 KiB" in init.instructions and "--full" not in init.instructions
        await client.send_ping()
        tools = {tool.name: tool for tool in (await client.list_tools()).tools}
        assert set(tools) == {"webterm", "get_image", "get_textfiles", "get_audios", "computer_use"}
        assert tools["webterm"].inputSchema["required"] == ["action"]
        assert set(tools["webterm"].inputSchema["properties"]["action"]["enum"]) == {
            "bash", "python", "read", "type", "destroy"
        }

        async def call(action, **arguments):
            response = await client.call_tool("webterm", {"action": action, **arguments})
            assert not response.isError, response
            assert response.structuredContent == json.loads(response.content[0].text)
            return response.structuredContent

        async def error(name, **arguments):
            response = await client.call_tool(name, arguments)
            assert response.isError, response
            return response.content[0].text

        async def wait_for(terminal_id, predicate, **arguments):
            for _ in range(100):
                value = await call("read", terminal_id=terminal_id, **arguments)
                if predicate(value):
                    return value
                await asyncio.sleep(0.05)
            raise AssertionError(value)

        folder = str(workspace)
        bash = await call(
            "bash",
            workspace=folder,
            cmd="printf '%s\\n' old-marker; for i in {1..1300}; do echo w-$i; done",
            task="Verify MCP actions",
            summary="80/100 Checking command and read",
        )
        terminal_id = bash["terminal_id"]
        assert bash["workspace_id"] == folder and bash["exit_code"] == 0, bash
        assert "filter" in bash["read_more"]
        read = await call("read", terminal_id=terminal_id)
        assert read["truncated"]
        assert read["text"].split() == [f"w-{i}" for i in range(301, 1301)]
        older = await call("read", terminal_id=terminal_id, workspace=folder, filter="grep -nFx old-marker")
        assert older["text"].strip() == "1:old-marker" and older["filter_exit_code"] == 0
        missing = await call("read", terminal_id=terminal_id, filter="grep -Fx absent")
        assert missing["text"] == "" and missing["filter_exit_code"] == 1 and missing["exit_code"] == 0
        assert "unknown argument" in await error("webterm", action="read", terminal_id=terminal_id, full=True)
        assert "workspace" in await error("webterm", action="read", terminal_id=terminal_id, workspace=str(workspace.parent))
        assert "unknown argument" in await error("webterm", action="bash", workspace=folder, text="pwd")
        wide = await call("python", workspace=folder, cmd="print('old-marker' + '界' * 4000 + 'end', end='')")
        wide_id = wide["terminal_id"]
        tail = await call("read", terminal_id=wide_id)
        assert tail["truncated"] and tail["text"] == "界" * 2729 + "end", tail
        filtered = await call("read", terminal_id=wide_id, filter="cat")
        assert filtered["text"] == tail["text"] and filtered["truncated"], filtered
        assert (await call("read", terminal_id=wide_id, filter="grep -oF old-marker"))["text"] == "old-marker\n"

        # After the command exits, type to the interactive shell and test its scrollback too.
        await call("type", terminal_id=terminal_id,
                   text="echo $(printf '%s%s' deep -history); seq 2500", keys="Enter")
        deep = await wait_for(terminal_id, lambda value: value["filter_exit_code"] == 0,
                              filter="grep -Fx deep-history")
        assert deep["text"].strip() == "deep-history", deep

        python = await call("python", workspace=folder, cmd="print('ready', flush=True); print('got:' + input())", wait_s=0)
        python_id = python["terminal_id"]
        assert python["running"] and python["exit_code"] is None
        await wait_for(python_id, lambda value: "ready" in value["text"])
        await call("type", terminal_id=python_id, text="世界", keys=["Shift+a", "Enter"])
        received = await wait_for(python_id, lambda value: not value["running"])
        assert received["exit_code"] == 0 and "got:世界A" in received["text"]

        raw = await call(
            "python", workspace=folder, wait_s=0,
            cmd="import os, tty\ntty.setraw(0)\nprint('raw-ready', flush=True)\n"
                "data = b''\nwhile len(data) < 12:\n    data += os.read(0, 12 - len(data))\n"
                "print(data.hex(), flush=True)",
        )
        raw_id = raw["terminal_id"]
        await wait_for(raw_id, lambda value: "raw-ready" in value["text"])
        await call("type", terminal_id=raw_id, keys=["Ctrl+c", "Alt+b", "Shift+Tab", "Ctrl+Shift+Left"])
        received = await wait_for(raw_id, lambda value: not value["running"])
        assert "031b621b5b5a1b5b313b3644" in received["text"], received
        failed = await call("bash", workspace=folder, cmd="echo diagnostic >&2; exit 7")
        assert failed["exit_code"] == 7 and "diagnostic" in failed["text"]

        result = await client.call_tool("get_textfiles", {"workspace_id": folder, "paths": ["a.txt", "b.txt"]})
        assert not result.isError
        assert [item.text for item in result.content] == ["line one\n世界\n", ""]
        assert [item["path"] for item in result.structuredContent["files"]] == ["a.txt", "b.txt"]
        result = await client.call_tool("get_audios", {"workspace_id": folder, "paths": ["tone.wav", "second.wav"]})
        assert not result.isError
        assert all(item.type == "audio" and item.mimeType == "audio/wav" for item in result.content)
        assert base64.b64decode(result.content[0].data) == (workspace / "tone.wav").read_bytes()
        assert base64.b64decode(result.content[1].data) == (workspace / "second.wav").read_bytes()
        result = await client.call_tool("get_image", {
            "workspace_id": folder, "path": "tiny.png", "task": "Verify MCP actions",
            "summary": "95/100 Validating native image content",
        })
        assert not result.isError and result.content[0].type == "image", result
        assert result.content[0].mimeType == "image/jpeg"
        assert "escapes workspace" in await error("get_textfiles", workspace_id=folder, paths=["escape"])
        assert "supported audio" in await error("get_audios", workspace_id=folder, paths=["a.txt"])
        assert "byte budget" in await error("get_textfiles", workspace_id=folder, paths=["large.txt"])

        live = await call("bash", workspace=folder, cmd='echo "$$"; exec sleep 60', wait_s=0)
        assert live["running"]
        live_pid = int((await wait_for(live["terminal_id"], lambda value: value["text"].strip().isdigit()))["text"])
        for tid in [terminal_id, wide_id, python_id, raw_id, failed["terminal_id"], live["terminal_id"]]:
            destroyed = await call("destroy", terminal_id=tid, workspace=folder)
            assert destroyed["status"] == "destroyed" and destroyed["terminal_id"] == tid
            assert "terminal" in await error("webterm", action="read", terminal_id=tid)
        for _ in range(60):
            if not Path(f"/proc/{live_pid}").exists():
                break
            await asyncio.sleep(0.05)
        else:
            raise AssertionError("destroy left the running command alive")


def png_chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def main():
    with tempfile.TemporaryDirectory(prefix="webterm-mcp-") as directory:
        root = Path(directory)
        workspace = root / "workspace"
        workspace.mkdir()
        (workspace / "a.txt").write_text("line one\n世界\n", encoding="utf-8")
        (workspace / "b.txt").touch()
        (workspace / "large.txt").write_bytes(b"x" * (256 * 1024 + 1))
        (root / "outside.txt").write_text("outside workspace")
        (workspace / "escape").symlink_to(root / "outside.txt")
        for name, frame in [("tone.wav", b"\x80"), ("second.wav", b"\x90")]:
            with wave.open(str(workspace / name), "wb") as audio:
                audio.setparams((1, 1, 8000, 0, "NONE", "not compressed"))
                audio.writeframes(frame * 800)
        (workspace / "tiny.png").write_bytes(
            b"\x89PNG\r\n\x1a\n"
            + png_chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
            + png_chunk(b"IDAT", zlib.compress(b"\x00\x81\x42\x24"))
            + png_chunk(b"IEND", b"")
        )
        token = secrets.token_urlsafe(32)
        token_file = root / "token"
        token_file.touch(mode=0o600)
        token_file.write_text(token)
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        url = f"http://127.0.0.1:{port}"
        config = root / "webterm.toml"
        config.write_text(
            f'listen = "127.0.0.1:{port}"\ndatabase_path = "{root}/state.db"\n'
            f'runtime_socket = "{root}/rt.sock"\ntmux_socket = "{root}/tmux.sock"\n'
            f'workspace_roots = ["{workspace}"]\n'
            f'auth_token_file = "{token_file}"\n'
        )
        env = {key: val for key, val in os.environ.items() if not key.startswith("WEBTERM_")}
        env["WEBTERM_PROXY_LISTEN"] = "127.0.0.1:0"
        with (root / "server.log").open("w") as log, subprocess.Popen(
            [str(BIN), "--config", str(config), "--passwd", secrets.token_urlsafe(18)],
            env=env, stdout=log, stderr=subprocess.STDOUT,
        ) as server:
            try:
                for _ in range(100):
                    if server.poll() is not None:
                        raise AssertionError("server exited during startup")
                    try:
                        with urllib.request.urlopen(url + "/health", timeout=1):
                            break
                    except urllib.error.URLError:
                        time.sleep(0.05)
                else:
                    raise AssertionError("server did not become healthy")
                asyncio.run(verify(url, token, workspace))
            except Exception:
                print((root / "server.log").read_text())
                raise
            finally:
                if server.poll() is None:
                    server.terminate()
                    server.wait(timeout=10)
    print("MCP SDK integration passed")


if __name__ == "__main__":
    main()
