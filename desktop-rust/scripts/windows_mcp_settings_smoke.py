"""End-to-end QA of the settings screen in the guarded disposable Windows install."""

from contextlib import contextmanager
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
import tomllib

from mcp_codex_smoke import AppServer, clean_environment
from windows_mcp_write_profile import exact_path, require


def validate_setup(source, helper, endpoint):
    """Do not launch anything from UI text until it matches this exact test install."""
    if len(source) > 8192:
        raise ValueError("Unexpected setup size")
    try:
        data = tomllib.loads(source)
    except tomllib.TOMLDecodeError:
        raise ValueError("Unexpected MCP client setup") from None
    if (set(data) == {"mcp_servers"} and isinstance(data["mcp_servers"], dict)
            and set(data["mcp_servers"]) == {"keyboard_helper"}):
        item = data["mcp_servers"]["keyboard_helper"]
        if (isinstance(item, dict) and set(item) == {"command", "args", "env_vars"}
                and isinstance(item["command"], str)
                and Path(item["command"]) == helper
                and item["args"] == ["--endpoint", endpoint]
                and item["env_vars"] == ["KEYBOARD_HELPER_MCP_TOKEN"]):
            try:
                exact_path(Path(item["command"]))
            except (OSError, RuntimeError):
                raise ValueError("Unexpected installed helper") from None
            return "keyboard_helper"
    raise ValueError("Unexpected MCP client setup")


READ_TOOLS = frozenset(("list_note_folders", "list_task_metadata", "get_record", "search_records"))


@contextmanager
def codex_client(tmp, config, server_name, token):
    from windows_conflict_smoke import windows_roots

    _, _, runner_tmp = windows_roots()
    codex = runner_tmp / "desktop-qa-codex/node_modules/@openai/codex/vendor/x86_64-pc-windows-msvc/bin/codex.exe"
    require(tmp.parent == runner_tmp and tmp.name.startswith("desktop-qa-") and token not in config
            and re.fullmatch(r"[0-9a-f]{64}", token) is not None, "isolated Codex setup")
    exact_path(tmp, directory=True)
    exact_path(codex)
    # Only the setup shown to the user is written, to a fresh disposable
    # CODEX_HOME; the synthetic key travels in the child environment only.
    with tempfile.TemporaryDirectory(prefix="settings-client-", dir=tmp) as directory:
        root = Path(directory)
        env = clean_environment(root, token)
        with (Path(env["CODEX_HOME"]) / "config.toml").open("x", encoding="utf-8") as stream:
            stream.write(config)
        process = subprocess.Popen(
            [str(codex), "app-server", "--stdio", "-c", "analytics.enabled=false"],
            cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, encoding="utf-8",
        )
        server = AppServer(process)
        try:
            server.rpc(1, "initialize", {"clientInfo": {"name": "settings-qa", "version": "1"},
                                         "capabilities": {"experimentalApi": True}})
            server.send({"method": "initialized"})
            session = server.rpc(2, "thread/start", {"cwd": directory, "ephemeral": True,
                                                     "sandbox": "read-only", "approvalPolicy": "never"})
            thread = session["thread"]["id"]
            request_id = 2

            def rpc(method, args):
                nonlocal request_id
                request_id += 1
                return server.rpc(request_id, method, {"threadId": thread, **args})

            def call(tool, arguments):
                return rpc("mcpServer/tool/call", {
                    "server": server_name,
                    "tool": tool, "arguments": arguments,
                })

            def inventory():
                response = rpc("mcpServerStatus/list", {"serverName": server_name, "detail": "toolsAndAuthOnly"})
                rows = response.get("data", [])
                require(len(rows) == 1 and rows[0]["name"] == server_name
                        and not response.get("nextCursor") and isinstance(rows[0]["tools"], dict), "Codex inventory")
                return frozenset(rows[0]["tools"])

            yield call, inventory
        finally:
            server.close()


def _read_in_codex(tmp, config, server_name, token, fixture):
    with codex_client(tmp, config, server_name, token) as (call, inventory):
        require(inventory() == READ_TOOLS, "read-only inventory")
        folders = call("list_note_folders", {}).get("structuredContent", {}).get("items", [])
        require([r.get("uuid") for r in folders] == [fixture.folder], "selected folder")
        result = call("get_record", {"kind": "note", "uuid": fixture.note})
        record = result.get("structuredContent", {})
        require(result.get("isError") is False and record.get("target", {}).get("uuid") == fixture.note
                and record.get("fields", {}).get("content") == "В среду 🌱", "read-only fixture result")
        require(call("search_records", {"kind": "task"}).get("isError") is True, "unchecked Tasks module")


def run_settings_acceptance(*, pw, installed_app, installed_bridge, db, tmp, fixture, app, page_named, staged_hash=None):
    stage = "I501"
    try:
        with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as conn:
            fixture.verify_profile(conn)
            if conn.execute("SELECT count(*) FROM agent_mcp_access WHERE enabled=1").fetchone() != (0,):
                raise ValueError("Expected disabled test profile")
        with app(pw, installed_app, tmp, "user-mcp-settings-webview") as browser:
            main = page_named(browser, "index.html")
            main.locator('.tab-btn[title="Settings"]').click()
            main.locator('.settings-tab-btn[data-tab-id="mcp"]').click()
            main.get_by_test_id("open-mcp-settings").click()
            stage = "I502"
            page = page_named(browser, "mcp-settings.html")
            page.bring_to_front()
            stage = "I503"
            notes = page.get_by_test_id("mcp-module-notes")
            notes.wait_for()
            if notes.is_checked():
                raise ValueError("Unexpected default grant")
            notes.check()
            page.locator(f'[data-testid="mcp-folder"][value="{fixture.folder}"]').check()
            page.get_by_test_id("mcp-enable").click()
            stage = "I504"
            page.get_by_test_id("mcp-issue").click()
            page.get_by_test_id("mcp-token-reveal").click()
            token = page.get_by_test_id("mcp-token").input_value()
            if not re.fullmatch("[a-f0-9]{64}", token):
                raise ValueError("Missing one-time test key")
            stage = "I505"
            setup = page.get_by_test_id("mcp-setup").input_value()
            endpoint = rf"\\.\pipe\keyboard-helper-mcp-{fixture.profile}"
            server_name = validate_setup(setup, installed_bridge, endpoint)
            stage = "I506"
            _read_in_codex(tmp, setup, server_name, token, fixture)
            stage = "I507"
            page.get_by_test_id("mcp-disable").click()
            page.get_by_test_id("mcp-confirm").click()
            page.get_by_test_id("mcp-enable").wait_for(state="visible")
            with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as conn:
                fixture.verify_profile(conn)
                if conn.execute("SELECT enabled, secret_hash IS NULL FROM agent_mcp_access").fetchall() != [(0, 1)]:
                    raise ValueError("Disable did not revoke authorization")
    except Exception:
        # Playwright details and Codex output may include field contents. Never
        # emit them, even in this synthetic fixture.
        raise RuntimeError("Windows installer acceptance failed at fixture " + stage) from None
    print("PASS: installed Settings granted a folder, generated a working Codex config, then revoked access.")
    if staged_hash is not None:
        from windows_mcp_installed_write import run_installed_write

        return run_installed_write(pw=pw, installed_app=installed_app, installed_bridge=installed_bridge,
                                   db=db, tmp=tmp, fixture=fixture, app=app, page_named=page_named, staged_hash=staged_hash)
