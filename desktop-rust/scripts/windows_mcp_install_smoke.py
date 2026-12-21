"""Disposable Windows NSIS + installed MCP helper acceptance.

This module is called only after ``windows_conflict_smoke.windows_paths`` has
guarded a fresh GitHub-hosted runner and the GUI smoke has created its isolated
fixture.  It deliberately has no standalone installer entry point.
"""

import contextlib
import hashlib
import json
import os
from pathlib import Path
import queue
import re
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid


BRANCH = "refs/heads/qa/windows-desktop-smoke"
APP_EXE = "keyboard-helper.exe"
BRIDGE_EXE = "keyboard-helper-mcp.exe"
MAX_LINE = 1024 * 1024
ROOT = Path(__file__).resolve().parents[1]


def _require(condition, fixture):
    if not condition:
        raise RuntimeError(f"Windows installer acceptance failed at fixture {fixture}")


def _inside(path, parent):
    try:
        path.relative_to(parent)
        return True
    except ValueError:
        return False


def _sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.digest()


def _nsis_command(installer, destination):
    installer = Path(installer).resolve()
    destination = Path(destination).resolve()
    _require(installer.is_file() and destination.is_absolute(), "I101")
    _require(not any(character.isspace() or character == '"'
                     for character in str(destination)), "I107")
    # NSIS requires /D to be the final argument. subprocess supplies an argv,
    # not a shell string, so whitespace in RUNNER_TEMP cannot change parsing.
    return [str(installer), "/S", f"/D={destination}"]


def _bridge_launch(helper, endpoint, token, source_environment):
    helper = Path(helper).resolve()
    _require(helper.is_file(), "I102")
    _require(re.fullmatch(r"\\\\\.\\pipe\\keyboard-helper-mcp-[0-9a-f-]{36}", endpoint) is not None,
             "I103")
    _require(re.fullmatch(r"[0-9a-f]{64}", token) is not None, "I104")
    keep = {"SYSTEMROOT", "WINDIR", "TEMP", "TMP"}
    environment = {key: value for key, value in source_environment.items()
                   if key.upper() in keep}
    environment["KEYBOARD_HELPER_MCP_TOKEN"] = token
    command = [str(helper), "--endpoint", endpoint]
    _require(token not in "\0".join(command), "I105")
    return command, environment


def _exact_executable(root, name):
    matches = [path for path in Path(root).rglob("*")
               if path.is_file() and path.name.casefold() == name.casefold()]
    _require(len(matches) == 1, "I106")
    return matches[0]


def _assert_pe(path, fixture):
    with path.open("rb") as executable:
        _require(executable.read(2) == b"MZ", fixture)


def _no_existing_processes():
    for image in (APP_EXE, BRIDGE_EXE, "whisper-server.exe", "llama-server.exe"):
        result = subprocess.run(
            ["tasklist.exe", "/FI", f"IMAGENAME eq {image}", "/FO", "CSV", "/NH"],
            check=False, capture_output=True, timeout=15,
        )
        _require(result.returncode == 0, "I201")
        _require(f'"{image.casefold()}"' not in result.stdout.decode(errors="ignore").casefold(),
                 "I202")


def _no_existing_install():
    import winreg

    uninstall = r"Software\Microsoft\Windows\CurrentVersion\Uninstall"
    for hive in (winreg.HKEY_CURRENT_USER, winreg.HKEY_LOCAL_MACHINE):
        for view in (winreg.KEY_WOW64_32KEY, winreg.KEY_WOW64_64KEY):
            try:
                key = winreg.OpenKey(hive, uninstall, 0, winreg.KEY_READ | view)
            except FileNotFoundError:
                continue
            with key:
                count = winreg.QueryInfoKey(key)[0]
                for index in range(count):
                    try:
                        child = winreg.OpenKey(key, winreg.EnumKey(key, index))
                        with child:
                            display, _ = winreg.QueryValueEx(child, "DisplayName")
                    except FileNotFoundError:
                        continue
                    _require(str(display).casefold() != "keyboard helper", "I203")


def _guard(source_exe, db, tmp):
    _require(sys.platform == "win32"
             and os.environ.get("GITHUB_ACTIONS") == "true"
             and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
             and os.environ.get("GITHUB_REF") == BRANCH, "I204")
    workspace = Path(os.environ.get("GITHUB_WORKSPACE", "")).resolve()
    runner_temp = Path(os.environ.get("RUNNER_TEMP", "")).resolve()
    appdata = Path(os.environ.get("APPDATA", "")).resolve()
    local = Path(os.environ.get("LOCALAPPDATA", "")).resolve()
    source_exe, db, tmp = Path(source_exe).resolve(), Path(db).resolve(), Path(tmp).resolve()
    _require(workspace == ROOT.parent and runner_temp.is_dir() and _inside(tmp, runner_temp), "I205")
    _require(tmp.is_dir() and not tmp.is_symlink(), "I206")
    _require(source_exe.is_file() and source_exe.name.casefold() == APP_EXE, "I207")
    _require(_inside(source_exe, ROOT / "src-tauri" / "target"), "I208")
    _require(db == appdata / "keyboard-helper" / "keyboard_helper.db" and db.is_file(), "I209")
    _require(not (local / "Keyboard Helper").exists()
             and not (local / "Programs" / "Keyboard Helper").exists(), "I210")
    config = json.loads((ROOT / "src-tauri" / "tauri.conf.json").read_text(encoding="utf-8"))
    # Tauri's omitted default is currentUser. Reject any future perMachine or
    # both-mode change before allowing this silent acceptance to run.
    mode = config.get("bundle", {}).get("windows", {}).get("nsis", {}).get("installMode")
    _require(mode in (None, "currentUser"), "I211")
    _no_existing_processes()
    _no_existing_install()
    return source_exe, db, tmp


def _artifacts():
    raw_installer = os.environ.get("WINDOWS_MCP_NSIS_INSTALLER", "")
    raw_bridge = os.environ.get("WINDOWS_MCP_STAGED_BRIDGE", "")
    _require(raw_installer != "" and raw_bridge != "", "I212")
    installer, bridge = Path(raw_installer), Path(raw_bridge)
    _require(installer.is_absolute() and bridge.is_absolute(), "I213")
    installer, bridge = installer.resolve(), bridge.resolve()
    _require(installer.is_file() and installer.name.casefold().endswith("-setup.exe"), "I214")
    _require(_inside(installer, ROOT / "src-tauri" / "target"), "I215")
    _require(bridge.parent == ROOT / "src-tauri" / "binaries"
             and re.fullmatch(r"keyboard-helper-mcp-[\w-]+\.exe", bridge.name) is not None
             and bridge.is_file(), "I216")
    return installer, bridge


def _run_installer(installer, install_dir):
    allowed = {
        "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "PATH", "COMSPEC",
        "USERPROFILE", "APPDATA", "LOCALAPPDATA", "PROGRAMFILES",
        "PROGRAMFILES(X86)", "PROGRAMDATA", "COMPUTERNAME", "USERNAME",
    }
    result = subprocess.run(
        _nsis_command(installer, install_dir), cwd=install_dir.parent,
        env={key: value for key, value in os.environ.items()
             if key.upper() in allowed},
        check=False, capture_output=True, timeout=180,
    )
    _require(result.returncode == 0, "I301")


class _Bridge:
    def __init__(self, helper, endpoint, token):
        command, environment = _bridge_launch(helper, endpoint, token, os.environ)
        self._token = token.encode("ascii")
        self._lines = queue.Queue(maxsize=8)
        self.process = subprocess.Popen(
            command, cwd=Path(helper).parent, env=environment,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        _require(self._token not in "\0".join(self.process.args).encode(), "I302")
        self._reader = threading.Thread(target=self._read_stdout, daemon=True)
        self._reader.start()

    def _read_stdout(self):
        while True:
            line = self.process.stdout.readline(MAX_LINE + 2)
            try:
                self._lines.put(line, timeout=1)
            except queue.Full:
                return
            if not line:
                return

    def send(self, value, response=True):
        _require(self.process.poll() is None, "I303")
        encoded = json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        _require(len(encoded) <= MAX_LINE and self._token not in encoded, "I304")
        try:
            self.process.stdin.write(encoded + b"\n")
            self.process.stdin.flush()
        except (BrokenPipeError, OSError):
            raise RuntimeError("Windows installer acceptance failed at fixture I305") from None
        if not response:
            return None
        try:
            line = self._lines.get(timeout=8)
        except queue.Empty:
            raise RuntimeError("Windows installer acceptance failed at fixture I306") from None
        _require(0 < len(line) <= MAX_LINE + 1 and self._token not in line, "I307")
        try:
            return json.loads(line)
        except (UnicodeDecodeError, json.JSONDecodeError):
            raise RuntimeError("Windows installer acceptance failed at fixture I308") from None

    @staticmethod
    def initialize_frame():
        return {
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                       "clientInfo": {"name": "windows-installer-qa", "version": "1"}},
        }

    def initialize(self):
        reply = self.send(self.initialize_frame())
        _require(reply.get("result", {}).get("protocolVersion") == "2025-11-25", "I309")
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"}, response=False)

    @staticmethod
    def tool_frame(name, arguments):
        return {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}

    def call(self, name, arguments):
        reply = self.send(self.tool_frame(name, arguments))
        _require(reply.get("id") == 2 and "result" in reply, "I318")
        return reply["result"]

    def initialize_and_read(self, note_uuid):
        self.initialize()
        result = self.call("get_record", {"kind": "note", "uuid": note_uuid})
        record = result.get("structuredContent", {})
        _require(result.get("isError") is False and record.get("target", {}).get("uuid") == note_uuid,
                 "I310")
        _require(record.get("fields", {}).get("title") == "QA — план встречи"
                 and record.get("fields", {}).get("content") == "В среду 🌱", "I311")

    def ping(self):
        reply = self.send({"jsonrpc": "2.0", "id": 3, "method": "ping", "params": {}})
        _require(reply.get("result") == {}, "I312")

    def wait_for_installer_exit(self, *, disconnected=False):
        try:
            status = self.process.wait(timeout=12)
        except subprocess.TimeoutExpired:
            raise RuntimeError("Windows installer acceptance failed at fixture I313") from None
        _require(status != 0, "I314")
        diagnostics = self.process.stderr.read(MAX_LINE + 1)
        _require(len(diagnostics) <= MAX_LINE and self._token not in diagnostics, "I315")
        if disconnected:
            _require(status == 1 and diagnostics.rstrip(b"\r\n") ==
                     b"keyboard-helper-mcp: Desktop MCP connection disconnected"
                     and self._lines.get(timeout=2) == b"", "I319")

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)
        diagnostics = self.process.stderr.read(MAX_LINE + 1)
        _require(len(diagnostics) <= MAX_LINE and self._token not in diagnostics, "I317")
        for pipe in (self.process.stdin, self.process.stdout, self.process.stderr):
            if pipe is not None:
                pipe.close()
        self._reader.join(timeout=2)


def bridge_denied_before_dispatch(code, stdout, stderr, *, endpoint_present):
    expected = (
        b"Could not authenticate the desktop MCP connection; check the app and credential"
        if endpoint_present else
        b"Desktop MCP endpoint is unavailable; start the desktop app and enable MCP"
    )
    return (code == 1 and stdout == b"" and stderr in
            (b"keyboard-helper-mcp: " + expected + b"\n", b"keyboard-helper-mcp: " + expected + b"\r\n"))


def _ready_bridge(helper, endpoint, token, note_uuid):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        process = _Bridge(helper, endpoint, token)
        try:
            process.initialize_and_read(note_uuid)
            return process
        except RuntimeError:
            process.close()
            time.sleep(.25)
    raise RuntimeError("Windows installer acceptance failed at fixture I316")


@contextlib.contextmanager
def _seed_access(db, fixture):
    token = secrets.token_hex(32)
    with sqlite3.connect(db, timeout=5) as connection:
        fixture.verify_profile(connection)
        _require(connection.execute("SELECT count(*) FROM agent_mcp_access").fetchone() == (0,), "I401")
        connection.execute(
            "INSERT INTO agent_mcp_access(singleton,enabled,modules,note_folders,credential_id,secret_hash) "
            "VALUES(1,1,?,?,?,?)",
            (json.dumps(["notes"], separators=(",", ":")),
             json.dumps([fixture.folder], separators=(",", ":")),
             str(uuid.uuid4()), hashlib.sha256(token.encode("ascii")).digest()),
        )
    try:
        yield token
    finally:
        with sqlite3.connect(db, timeout=5) as connection:
            fixture.verify_profile(connection)
            connection.execute("DELETE FROM agent_mcp_access WHERE singleton=1")


def _run_install_acceptance(*, pw, source_exe, db, tmp, fixture, app, page_named):
    source_exe, db, tmp = _guard(source_exe, db, tmp)
    installer, staged_bridge = _artifacts()
    install_dir = tmp / "nsis-current-user"
    _require(not os.path.lexists(install_dir), "I402")
    _nsis_command(installer, install_dir)  # Validate its raw /D tail before opening SQLite.
    staged_hash = _sha256(staged_bridge)
    endpoint = rf"\\.\pipe\keyboard-helper-mcp-{fixture.profile}"

    with _seed_access(db, fixture) as token:
        _run_installer(installer, install_dir)
        installed_app = _exact_executable(install_dir, APP_EXE)
        installed_bridge = _exact_executable(install_dir, BRIDGE_EXE)
        _assert_pe(installed_app, "I403")
        _assert_pe(installed_bridge, "I404")
        _require(_sha256(installed_bridge) == staged_hash, "I405")

        # Make a same-version reinstall observably replace the helper, even if
        # its bytes are identical. An old timestamp also avoids if-newer skips.
        replacement_stamp = 946684800
        os.utime(installed_bridge, (replacement_stamp, replacement_stamp))
        before_reinstall_mtime = installed_bridge.stat().st_mtime_ns

        with app(pw, installed_app, tmp, "installed-mcp-webview") as browser:
            page_named(browser, "index.html")
            bridge = _ready_bridge(installed_bridge, endpoint, token, fixture.note)
            try:
                # This is the last operation before the installer starts: it
                # proves stdin and the authenticated app pipe are both live.
                bridge.ping()
                _require(bridge.process.poll() is None and bridge.process.stdin is not None
                         and not bridge.process.stdin.closed, "I406")
                _run_installer(installer, install_dir)
                bridge.wait_for_installer_exit()
            finally:
                bridge.close()

        installed_app = _exact_executable(install_dir, APP_EXE)
        installed_bridge = _exact_executable(install_dir, BRIDGE_EXE)
        _assert_pe(installed_app, "I407")
        _require(_sha256(installed_bridge) == staged_hash, "I408")
        _require(installed_bridge.stat().st_mtime_ns != before_reinstall_mtime, "I409")

        with app(pw, installed_app, tmp, "reinstalled-mcp-webview") as browser:
            page_named(browser, "index.html")
            bridge = _ready_bridge(installed_bridge, endpoint, token, fixture.note)
            try:
                bridge.ping()
            finally:
                bridge.close()

    print("PASS: disposable current-user NSIS install replaced its live helper and the reinstalled helper read the isolated fixture.")
    from windows_mcp_settings_smoke import run_settings_acceptance
    return run_settings_acceptance(pw=pw, installed_app=installed_app, installed_bridge=installed_bridge,
                                   db=db, tmp=tmp, fixture=fixture, app=app, page_named=page_named,
                                   staged_hash=staged_hash)


def run_install_acceptance(*, pw, source_exe, db, tmp, fixture, app, page_named):
    """Install, exercise and reinstall the real bundle on the guarded QA VM."""
    try:
        return _run_install_acceptance(
            pw=pw, source_exe=source_exe, db=db, tmp=tmp, fixture=fixture,
            app=app, page_named=page_named,
        )
    except RuntimeError as exc:
        if re.fullmatch(r"Windows installer acceptance failed at fixture I\d{3}", str(exc)):
            raise
        raise RuntimeError("Windows installer acceptance failed at fixture I499") from None
    except Exception:
        raise RuntimeError("Windows installer acceptance failed at fixture I499") from None


class PortableContractTests(unittest.TestCase):
    def test_nsis_command_keeps_destination_last_and_contains_no_shell(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            installer = root / "Keyboard Helper setup.exe"
            installer.touch()
            destination = root / "fresh-install"
            command = _nsis_command(installer, destination)
        self.assertEqual(command, [str(installer.resolve()), "/S", f"/D={destination.resolve()}"])
        self.assertEqual(command[-1], f"/D={destination.resolve()}")

    def test_nsis_command_rejects_ambiguous_destination_whitespace(self):
        with tempfile.TemporaryDirectory() as raw:
            installer = Path(raw) / "setup.exe"
            installer.touch()
            with self.assertRaises(RuntimeError):
                _nsis_command(installer, Path(raw) / "fresh install")

    def test_helper_token_is_environment_only(self):
        with tempfile.TemporaryDirectory() as raw:
            helper = Path(raw) / "keyboard-helper-mcp.exe"
            helper.touch()
            token = "a1" * 32
            endpoint = r"\\.\pipe\keyboard-helper-mcp-12345678-1234-1234-1234-123456789abc"
            command, environment = _bridge_launch(helper, endpoint, token, {"SYSTEMROOT": r"C:\Windows"})
        self.assertEqual(command, [str(helper.resolve()), "--endpoint", endpoint])
        self.assertNotIn(token, " ".join(command))
        self.assertEqual(environment["KEYBOARD_HELPER_MCP_TOKEN"], token)
        self.assertEqual(set(environment), {"SYSTEMROOT", "KEYBOARD_HELPER_MCP_TOKEN"})

    def test_exact_executable_rejects_duplicate_case_variants(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            (root / "Keyboard-Helper.exe").touch()
            self.assertEqual(_exact_executable(root, "keyboard-helper.exe").name, "Keyboard-Helper.exe")
            (root / "nested").mkdir()
            (root / "nested" / "keyboard-helper.EXE").touch()
            with self.assertRaises(RuntimeError):
                _exact_executable(root, "keyboard-helper.exe")

    def test_seeded_access_is_hashed_and_removed(self):
        class Fixture:
            profile = "12345678-1234-1234-1234-123456789abc"
            folder = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"

            @staticmethod
            def verify_profile(connection):
                self.assertEqual(
                    connection.execute("SELECT profile_uuid FROM agent_local_profile").fetchall(),
                    [(Fixture.profile,)],
                )

        with tempfile.TemporaryDirectory() as raw:
            db = Path(raw) / "fixture.db"
            with sqlite3.connect(db) as connection:
                connection.executescript("""
                    CREATE TABLE agent_local_profile(singleton INTEGER PRIMARY KEY, profile_uuid TEXT);
                    INSERT INTO agent_local_profile VALUES(1,'12345678-1234-1234-1234-123456789abc');
                    CREATE TABLE agent_mcp_access(singleton INTEGER PRIMARY KEY, enabled INTEGER,
                        modules TEXT, note_folders TEXT, credential_id TEXT, secret_hash BLOB);
                """)
            with _seed_access(db, Fixture()) as token:
                with sqlite3.connect(db) as connection:
                    row = connection.execute(
                        "SELECT enabled,modules,note_folders,length(secret_hash) FROM agent_mcp_access"
                    ).fetchone()
                self.assertEqual(row, (1, '["notes"]', '["aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"]', 32))
                self.assertEqual(len(token), 64)
            with sqlite3.connect(db) as connection:
                self.assertEqual(connection.execute("SELECT count(*) FROM agent_mcp_access").fetchone(), (0,))


def _self_test():
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(PortableContractTests)
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    raise SystemExit(0 if result.wasSuccessful() else 1)


if __name__ == "__main__" and os.environ.get("WINDOWS_MCP_INSTALL_SELF_TEST") == "1":
    _self_test()
