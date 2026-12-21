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
from typing import Any, Callable, TextIO
from uuid import UUID, uuid4


SUCCESS = "CODEX MCP QA: PASS (direct tool calls; no model turn)"


def absolute_file(value: str, label: str) -> Path:
    path = Path(value)
    if not path.is_absolute() or not path.is_file():
        raise RuntimeError(f"{label} must be an absolute executable file")
    return path.resolve()


def clean_environment(root: Path, token: str, *, wsl: bool = False) -> dict[str, str]:
    env: dict[str, str] = {}
    for name in ("SYSTEMROOT", "WINDIR", "PATH"):
        value = os.environ.get(name)
        if value:
            env[name] = value
    home = root / "home"
    codex_home = root / "codex-home"
    home.mkdir()
    codex_home.mkdir()
    scratch = root / "tmp"
    scratch.mkdir()
    env.update(
        {
            "HOME": str(home),
            "USERPROFILE": str(home),
            "CODEX_HOME": str(codex_home),
            "KEYBOARD_HELPER_MCP_TOKEN": token,
            "LANG": "C.UTF-8",
            "TEMP": str(scratch),
            "TMP": str(scratch),
            "TMPDIR": str(scratch),
        }
    )
    if os.name == "nt":
        for var in ("APPDATA", "LOCALAPPDATA"):
            directory = root / var
            directory.mkdir()
            env[var] = str(directory)
    if wsl:
        # The Linux process needs interop discovery, but must not inherit
        # WSLENV exports. Only the MCP server gets that setting below.
        for name in ("WSL_INTEROP", "WSL_DISTRO_NAME"):
            if name in os.environ:
                env[name] = os.environ[name]
    env.update(HTTPS_PROXY="http://127.0.0.1:9", HTTP_PROXY="http://127.0.0.1:9",
               ALL_PROXY="http://127.0.0.1:9", NO_PROXY="localhost,127.0.0.1")
    return env


def line_reader(stream: TextIO, output: queue.Queue[object]) -> None:
    try:
        with stream:
            for line in stream:
                output.put(line)
    except (OSError, UnicodeError):
        # Report EOF to the controller, without leaking arbitrary bytes via
        # Python's unhandled thread exception hook.
        pass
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


def codex_command(codex: Path, bridge: Path, endpoint: str, *, wsl: bool = False) -> list[str]:
    command = [
        str(codex),
        "app-server",
        "--stdio",
        "-c",
        f"mcp_servers.notesqa.command={json.dumps(str(bridge))}",
        "-c",
        "mcp_servers.notesqa.args=" + json.dumps(["--endpoint", endpoint]),
        "-c",
        'mcp_servers.notesqa.env_vars=["KEYBOARD_HELPER_MCP_TOKEN"]',
        "-c",
        "analytics.enabled=false",
    ]
    if wsl:
        command += ["-c", 'mcp_servers.notesqa.env={WSLENV="KEYBOARD_HELPER_MCP_TOKEN/w"}']
    return command


def run_codex_checks(
    codex: Path, bridge: Path, endpoint: str, visible_uuid: str, hidden_uuid: str,
    token: str, *, wsl: bool = False, _fixture_edits: Callable[[Any, Any], None] | None = None,
    _fixture_nonce: str | None = None, _temp_parent: Path | None = None,
) -> None:
    if _fixture_edits is not None and (
        _fixture_nonce is None or str(UUID(_fixture_nonce)) != _fixture_nonce
    ):
        raise RuntimeError("write checks require a fresh fixture nonce")
    with tempfile.TemporaryDirectory(
        prefix="keyboard-helper-codex-qa-", dir="/tmp" if wsl else _temp_parent
    ) as raw_root:
        root = Path(raw_root)
        process = subprocess.Popen(
            codex_command(codex, bridge, endpoint, wsl=wsl),
            cwd=root,
            env=clean_environment(root, token, wsl=wsl),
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
            if len(items) != 1 or items[0]["target"]["uuid"] != visible_uuid:
                raise RuntimeError("Codex MCP search did not return exactly the permitted note")
            shown = tool(4, "get_record", items[0]["target"])
            if shown["structuredContent"]["fields"]["content"] != "Разрешённая заметка 🧪":
                raise RuntimeError("Codex MCP Unicode read did not match the fixture")
            denied = tool(
                5,
                "get_record",
                {"kind": "note", "uuid": hidden_uuid},
            )
            if not denied.get("isError"):
                raise RuntimeError("Codex MCP out-of-scope read was not denied")
            if (wsl or _fixture_edits is not None) and denied.get("structuredContent", {}).get("code") != "forbidden":
                raise RuntimeError("Codex MCP did not return the fixture's permission denial")
            if "never expose this private fixture" in json.dumps(denied):
                raise RuntimeError("Codex MCP denial exposed private content")
            if _fixture_edits is not None:
                original = shown["structuredContent"]
                expected = {"kind": "note", "uuid": visible_uuid}
                if (shown.get("isError") or items[0]["target"] != expected
                        or original.get("target") != expected
                        or original["fields"].get("title") != f"Unicode QA note {_fixture_nonce}"):
                    raise RuntimeError("authenticated write fixture identity did not match")
                _fixture_edits(tool, original)
        finally:
            server.close()


def wsl_fixture_edits(hidden: str) -> Callable[[Any, Any], None]:
    """One accepted edit, a replay and a denied request (after the nonce gate)."""
    def edits(tool: Any, original: dict[str, Any]) -> None:
        def revision(value: str) -> str:
            if not isinstance(value, str) or not value:
                raise RuntimeError("write fixture returned no revision")
            return value

        def response(i: int, name: str, params: dict[str, Any]) -> dict[str, Any]:
            answer = tool(i, name, params)
            if answer.get("isError"):
                raise RuntimeError("write fixture tool unexpectedly failed")
            return answer["structuredContent"]

        edit = "WSL QA edit 🧪"
        target = original["target"]
        before = revision(original["revision"])
        mutation = {"target": target, "create": False, "expected_revision": before,
                    "fields": {"content": edit}}
        request = {"request_id": str(uuid4()), "label": "WSL QA edit", "mutations": [mutation]}
        first = response(6, "apply_changes", request)
        records = first["records"]
        if (first["replayed"] is not False or len(records) != 1 or records[0]["target"] != target
                or revision(records[0]["revision"]) == before
                or str(UUID(first["operation_id"])) != first["operation_id"]):
            raise RuntimeError("write fixture did not accept exactly the intended edit")
        replay = response(7, "apply_changes", request)
        if (replay["replayed"] is not True or replay["operation_id"] != first["operation_id"]
                or replay["records"] != records):
            raise RuntimeError("write fixture did not replay the same operation")
        denied = tool(8, "apply_changes", {**request, "request_id": str(uuid4()),
                      "mutations": [{**mutation, "target": {"kind": "note", "uuid": hidden}}]})
        if (denied.get("isError") is not True or denied.get("structuredContent", {}).get("code") != "forbidden"
                or "never expose this private fixture" in json.dumps(denied)):
            raise RuntimeError("write fixture did not deny the out-of-scope edit")
        saved = response(9, "get_record", target)
        if (saved["target"] != target or saved["revision"] != records[0]["revision"]
                or saved["fields"] != {**original["fields"], "content": edit}):
            raise RuntimeError("write fixture read-back did not match")
    return edits


def _native_write_fixture() -> None:
    """Private Rust test entry point, not exposed by the read-only CLI."""
    try:
        fixture = json.loads(sys.stdin.readline(8192))
        nonce = fixture["nonce"]
        visible, hidden = fixture["visible"], fixture["hidden"]
        if any(str(UUID(value)) != value for value in (nonce, visible, hidden)) or visible == hidden:
            raise RuntimeError()
        token = os.environ["KEYBOARD_HELPER_MCP_TOKEN"]
        if len(token) != 64 or any(c not in "0123456789abcdef" for c in token):
            raise RuntimeError()
        endpoint = fixture["endpoint"]
        if os.name == "nt":
            if endpoint != rf"\\.\pipe\keyboard-helper-mcp-{fixture['profile']}":
                raise RuntimeError()
        else:
            p = Path(endpoint)
            if not p.is_absolute() or p.parent.name != f"qa-{UUID(nonce).hex[:12]}" or p.name != "mcp.sock":
                raise RuntimeError()

        def edits(tool: Any, original: dict[str, Any]) -> None:
            def result(i: int, name: str, args: Any, error: str | None = None) -> Any:
                answer = tool(i, name, args)
                body = answer["structuredContent"]
                if bool(answer.get("isError")) != (error is not None) or (
                    error is not None and body.get("code") != error
                ):
                    raise RuntimeError()
                return body

            def group(*mutations: Any) -> Any:
                return {"request_id": str(uuid4()), "label": "QA edits 🧪", "mutations": mutations}

            def update(record: Any, **fields: Any) -> Any:
                return {"target": record["target"], "create": False,
                        "expected_revision": record["revision"], "fields": fields}

            def create(target: Any, **fields: Any) -> Any:
                return {"target": target, "create": True, "fields": fields}

            new, task, box, link, snippet = (
                {"kind": kind, "uuid": str(uuid4())}
                for kind in ("note", "task", "checkbox", "task_link", "snippet")
            )
            request = group(update(original, content="Новое содержимое 🧪"),
                            create(new, title="Новая заметка 🧪", folder_uuid=original["fields"]["folder_uuid"]),
                            create(box, task_uuid=task["uuid"], text="Шаг 🧪"),
                            create(task, title="Проверка 🧪"),
                            create(link, task_uuid=task["uuid"], url="https://example.test/"),
                            create(snippet, name="QA snippet", value="Исходник 🧪"))
            first = result(6, "apply_changes", request)
            replay = result(7, "apply_changes", request)
            if first["replayed"] or not replay["replayed"] or replay["operation_id"] != first["operation_id"]:
                raise RuntimeError()
            if len(first["records"]) != 6 or any(set(row) != {"target", "revision"} for row in first["records"]):
                raise RuntimeError()
            result(8, "apply_changes", group(update(original, content="Stale")), "conflict")
            restricted = update(original, title="Forbidden")
            restricted["target"] = {"kind": "note", "uuid": hidden}
            result(9, "apply_changes", group(restricted), "forbidden")
            actual = result(10, "get_record", original["target"])
            if actual["fields"]["content"] != "Новое содержимое 🧪":
                raise RuntimeError()
            created = result(11, "get_record", new)
            task_before = result(12, "get_record", task)
            snippet_before = result(13, "get_record", snippet)
            check, bookmark = task_before["fields"]["checkboxes"][0], task_before["fields"]["links"][0]
            if check["target"] != box or bookmark["target"] != link or check["fields"]["text"] != "Шаг 🧪":
                raise RuntimeError()
            result(14, "apply_changes", group(update(created, title="Редакция 🧪"),
                   update(task_before, title="Правка задачи 🧪"), update(check, is_checked=True),
                   update(bookmark, label="Ссылка 🧪"), update(snippet_before, value="Новая строка 🧪")))
            if result(15, "get_record", new)["fields"]["title"] != "Редакция 🧪":
                raise RuntimeError()
            task_after = result(16, "get_record", task)["fields"]
            if task_after["title"] != "Правка задачи 🧪" or not task_after["checkboxes"][0]["fields"]["is_checked"] or (
                task_after["links"][0]["fields"]["label"] != "Ссылка 🧪"
            ):
                raise RuntimeError()
            if result(17, "get_record", snippet)["fields"]["value"] != "Новая строка 🧪":
                raise RuntimeError()

        run_codex_checks(absolute_file(fixture["codex"], "Codex"),
                         absolute_file(fixture["bridge"], "bridge"), endpoint, visible,
                         hidden, token, _fixture_edits=edits, _fixture_nonce=nonce)
    except Exception:
        # Neither server diagnostics, content, arguments nor tokens are
        # written to the controller's captured streams.
        print("CODEX MCP WRITE QA: FAIL (isolated acceptance)", file=sys.stderr, flush=True)
        sys.exit(1)
    print("CODEX MCP WRITE QA: PASS (direct calls; isolated profile; no model turn)")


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

    run_codex_checks(codex, bridge, args.endpoint, args.visible_uuid, args.hidden_uuid, token)
    print(SUCCESS, flush=True)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"CODEX MCP QA: FAIL: {error}", file=sys.stderr, flush=True)
        raise SystemExit(1)
