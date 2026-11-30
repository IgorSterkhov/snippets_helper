#!/usr/bin/env python3
"""Isolated Codex app-server acceptance for the installed MCP bridge."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, TextIO


SUCCESS = "CODEX MCP QA: PASS (direct tool calls; no model turn)"


def absolute_file(value: str, label: str) -> Path:
    path = Path(value)
    if not path.is_absolute() or not path.is_file():
        raise RuntimeError(f"{label} must be an absolute executable file")
    return path.resolve()


def clean_environment(root: Path, token: str) -> dict[str, str]:
    env: dict[str, str] = {}
    for name in ("SYSTEMROOT", "WINDIR", "PATH", "TEMP", "TMP", "TMPDIR"):
        value = os.environ.get(name)
        if value:
            env[name] = value
    home = root / "home"
    codex_home = root / "codex-home"
    home.mkdir()
    codex_home.mkdir()
    env.update(
        {
            "HOME": str(home),
            "USERPROFILE": str(home),
            "CODEX_HOME": str(codex_home),
            "KEYBOARD_HELPER_MCP_TOKEN": token,
            "LANG": "C.UTF-8",
        }
    )
    if os.name == "nt":
        for var in ("APPDATA", "LOCALAPPDATA"):
            directory = root / var
            directory.mkdir()
            env[var] = str(directory)
    env.update(HTTPS_PROXY="http://127.0.0.1:9", HTTP_PROXY="http://127.0.0.1:9",
               ALL_PROXY="http://127.0.0.1:9", NO_PROXY="localhost,127.0.0.1")
    return env


def line_reader(stream: TextIO, output: queue.Queue[object]) -> None:
    try:
        for line in stream:
            output.put(line)
    finally:
        output.put(None)


class AppServer:
    def __init__(self, process: subprocess.Popen[str]) -> None:
        self.process = process
        self.lines: queue.Queue[object] = queue.Queue()
        self.reader = threading.Thread(
            target=line_reader, args=(process.stdout, self.lines), daemon=True
        )
        self.reader.start()

    def send(self, message: dict[str, Any]) -> None:
        if self.process.stdin is None:
            raise RuntimeError("Codex app-server stdin is unavailable")
        self.process.stdin.write(json.dumps(message, ensure_ascii=False) + "\n")
        self.process.stdin.flush()

    def rpc(self, request_id: int, method: str, params: dict[str, Any]) -> Any:
        self.send({"id": request_id, "method": method, "params": params})
        deadline = time.monotonic() + 20
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(f"Codex app-server timed out during {method}")
            try:
                raw = self.lines.get(timeout=remaining)
            except queue.Empty as exc:
                raise RuntimeError(
                    f"Codex app-server timed out during {method}"
                ) from exc
            if raw is None:
                raise RuntimeError(f"Codex app-server exited during {method}")
            try:
                message = json.loads(str(raw))
            except json.JSONDecodeError as exc:
                raise RuntimeError("Codex app-server emitted non-JSON stdout") from exc
            if message.get("id") == request_id and "method" not in message:
                if "error" in message:
                    raise RuntimeError(f"Codex app-server rejected {method}")
                return message["result"]
            if "id" in message and "method" in message:
                self.send(
                    {
                        "id": message["id"],
                        "error": {
                            "code": -32601,
                            "message": "No interactive requests in offline MCP QA",
                        },
                    }
                )

    def close(self) -> None:
        if self.process.stdin is not None:
            try:
                self.process.stdin.close()
            except BrokenPipeError:
                pass
        try:
            self.process.wait(timeout=4)
        except subprocess.TimeoutExpired:
            self.process.terminate()
            try:
                self.process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=3)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--codex", required=True)
    parser.add_argument("--bridge", required=True)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--visible-uuid", required=True)
    parser.add_argument("--hidden-uuid", required=True)
    args = parser.parse_args()

    codex = absolute_file(args.codex, "--codex")
    bridge = absolute_file(args.bridge, "--bridge")
    token = os.environ.get("KEYBOARD_HELPER_MCP_TOKEN")
    if not token:
        raise RuntimeError("KEYBOARD_HELPER_MCP_TOKEN is required")

    with tempfile.TemporaryDirectory(prefix="keyboard-helper-codex-qa-") as raw_root:
        root = Path(raw_root)
        env = clean_environment(root, token)
        command = [
            str(codex),
            "app-server",
            "--stdio",
            "-c",
            f"mcp_servers.notesqa.command={json.dumps(str(bridge))}",
            "-c",
            "mcp_servers.notesqa.args=" + json.dumps(["--endpoint", args.endpoint]),
            "-c",
            'mcp_servers.notesqa.env_vars=["KEYBOARD_HELPER_MCP_TOKEN"]',
            "-c",
            "analytics.enabled=false",
        ]
        process = subprocess.Popen(
            command,
            cwd=root,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
        )
        assert process.stdout is not None
        server = AppServer(process)
        try:
            server.rpc(
                1,
                "initialize",
                {
                    "clientInfo": {"name": "keyboard-helper-mcp-qa", "version": "1"},
                    "capabilities": {"experimentalApi": True},
                },
            )
            server.send({"method": "initialized"})
            started = server.rpc(
                2,
                "thread/start",
                {
                    "cwd": str(root),
                    "ephemeral": True,
                    "sandbox": "read-only",
                    "approvalPolicy": "never",
                },
            )
            thread_id = started["thread"]["id"]

            def tool(request_id: int, name: str, arguments: dict[str, Any]) -> Any:
                return server.rpc(
                    request_id,
                    "mcpServer/tool/call",
                    {
                        "threadId": thread_id,
                        "server": "notesqa",
                        "tool": name,
                        "arguments": arguments,
                    },
                )

            found = tool(3, "search_records", {"kind": "note", "query": "Unicode QA"})
            items = found["structuredContent"]["items"]
            if len(items) != 1 or items[0]["target"]["uuid"] != args.visible_uuid:
                raise RuntimeError("Codex MCP search did not return exactly the permitted note")
            shown = tool(4, "get_record", items[0]["target"])
            if shown["structuredContent"]["fields"]["content"] != "Разрешённая заметка 🧪":
                raise RuntimeError("Codex MCP Unicode read did not match the fixture")
            denied = tool(
                5,
                "get_record",
                {"kind": "note", "uuid": args.hidden_uuid},
            )
            if not denied.get("isError"):
                raise RuntimeError("Codex MCP out-of-scope read was not denied")
            if "never expose this private fixture" in json.dumps(denied):
                raise RuntimeError("Codex MCP denial exposed private content")
        finally:
            server.close()

    print(SUCCESS, flush=True)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"CODEX MCP QA: FAIL: {error}", file=sys.stderr, flush=True)
        raise SystemExit(1)
