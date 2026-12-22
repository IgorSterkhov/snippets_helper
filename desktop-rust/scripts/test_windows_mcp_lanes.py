"""Portable acceptance of installed QA lane selection and lifecycle evidence."""

import contextlib
from io import StringIO
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
from types import ModuleType, SimpleNamespace
import unittest
from unittest.mock import Mock, patch
from uuid import uuid4

import windows_conflict_smoke as gui
import windows_mcp_install_smoke as install
import windows_mcp_installed_write as write
import windows_mcp_installed_ui as installed_ui
from windows_mcp_tray import OwnedWindows
from windows_mcp_write_profile import checked_db, exact_path


ENV = {"WINDOWS_MCP_NSIS_INSTALLER": "setup.exe", "WINDOWS_MCP_STAGED_BRIDGE": "helper.exe"}
CONFLICT = "PASS: native Windows WebView2 rejected a stale choice, accepted a fresh version, and restored once after restart."
MCP = [
    "PASS: disposable current-user NSIS install replaced its live helper and the reinstalled helper read the isolated fixture.",
    "PASS: installed Settings granted a folder, generated a working Codex config, then revoked access.",
    CONFLICT,
    "PASS: installed MCP trusted writes and recovery",
]
TRAY = "PASS: installed tray opened the main window and exited gracefully with and without access."


def fixture_db(root):
    db = root / "keyboard_helper.db"
    fixture = gui.Fixture()
    fixture.profile = "12345678-1234-4234-8234-123456789abc"
    with contextlib.closing(sqlite3.connect(db)) as conn, conn:
        conn.executescript("""
            CREATE TABLE agent_local_profile(profile_uuid TEXT);
            CREATE TABLE agent_mcp_access(singleton INTEGER PRIMARY KEY, enabled INTEGER,
                modules TEXT, note_folders TEXT, credential_id TEXT, secret_hash BLOB);
        """)
        conn.execute("INSERT INTO agent_local_profile VALUES(?)", (fixture.profile,))
    fixture.database_id = checked_db(db, db)
    return db, fixture


def grants(db, statement="SELECT credential_id FROM agent_mcp_access"):
    with contextlib.closing(sqlite3.connect(db)) as conn, conn:
        return conn.execute(statement).fetchall()


def owned_root(raw):
    return Path(raw).resolve(strict=True)


class InstalledLanesTest(unittest.TestCase):
    def test_owned_temp_alias_works_but_guard_still_rejects_it(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw).resolve(strict=True)
            (root / "child").mkdir()
            alias = root / "child" / ".."
            self.assertNotEqual(alias, root)
            with self.assertRaises(RuntimeError):
                exact_path(alias, directory=True)
            db, fixture = fixture_db(owned_root(alias))
            self.assertEqual(checked_db(db, db), fixture.database_id)

    def test_explicit_lane_required(self):
        for flags, env in (
            (["--require-installer"], ENV),
            (["--installed-suite", "tray"], ENV),
            (["--require-installer", "--installed-suite", "PRIVATE"], ENV),
            (["--require-installer", "--installed-suite", "tray", "--installed-suite", "mcp"], ENV),
            (["--require-installer", "--installed-suite", "tray", "mcp"], ENV),
            (["--require-installer", "--installed-suite", "mcp"], {}),
            (["--require-installer", "--installed-suite", "tray"], {"WINDOWS_MCP_NSIS_INSTALLER": "setup.exe"}),
            ([], ENV),
            ([], {"WINDOWS_MCP_STAGED_BRIDGE": ""}),
        ):
            with (self.subTest(flags=flags, env=env), patch.dict(os.environ, env, clear=True),
                  patch.object(gui, "windows_paths") as paths, contextlib.redirect_stderr(StringIO()) as err):
                cli = getattr(gui, "cli", None)
                self.assertIsNotNone(cli, "the smoke must expose its real CLI lane selector")
                with self.assertRaises(SystemExit) as stopped:
                    cli(flags)
                self.assertNotEqual(stopped.exception.code, 0)
                paths.assert_not_called()
                self.assertNotIn("PRIVATE", err.getvalue())

    def test_artifact_paths_are_checked_before_starting_any_context(self):
        with (tempfile.TemporaryDirectory() as raw,
              patch.dict(os.environ, ENV, clear=True), patch.object(gui, "windows_paths") as paths,
              patch.object(gui, "windows_roots") as roots, patch.object(gui, "denied_egress") as proxy):
            root = owned_root(raw)
            paths.return_value = root / "app.exe", root / "fixture.db"
            roots.return_value = (root, root, root)
            with self.assertRaisesRegex(RuntimeError, r"fixture I213$"):
                gui.main(True, installed_suite="tray")
            proxy.assert_not_called()

    def route(self, root, lane, *, late=None, result=True):
        events = []
        db, fixture = fixture_db(root)
        out = StringIO()

        @contextlib.contextmanager
        def proxy(_):
            try:
                yield 1
            finally:
                self.assertEqual(out.getvalue(), "")
                events.append("proxy closed")
                if late == "proxy":
                    fixture.proxy_publication.set()

        @contextlib.contextmanager
        def tls(*_):
            try:
                yield "loopback", root / "ca.pem"
            finally:
                self.assertEqual(out.getvalue(), "")
                events.append("peer closed")
                if late == "peer":
                    fixture.peer_publication.set()
                if late == "original":
                    fixture.sent_original = True

        def run_install(**kwargs):
            events.append(kwargs["suite"])
            return result

        def run_conflict(*_args, **_kwargs):
            events.append("conflict")

        playwright = ModuleType("playwright")
        sync_api = ModuleType("playwright.sync_api")
        sync_api.sync_playwright = contextlib.nullcontext
        with (contextlib.ExitStack() as stack, contextlib.redirect_stdout(out)):
            for name, value in {
                "windows_paths": lambda: (root / "app.exe", db),
                "windows_roots": lambda: (root, root, root),
                "Fixture": lambda: fixture,
                "denied_egress": proxy,
                "tls_peer": tls,
                "app": lambda *args, **kwargs: contextlib.nullcontext(Mock()),
                "page_named": lambda *_: Mock(),
                "_run_webview_recovery": run_conflict,
            }.items():
                stack.enter_context(patch.object(gui, name, value, create=True))
            stack.enter_context(patch.object(fixture, "seed"))
            stack.enter_context(patch("windows_mcp_experiment.capture_startup_defaults"))
            stack.enter_context(patch("windows_mcp_write_profile.checked_db", return_value=fixture.database_id))
            stack.enter_context(patch.dict("sys.modules", {"playwright": playwright, "playwright.sync_api": sync_api}))
            stack.enter_context(patch.dict(os.environ, ENV if lane else {}, clear=True))
            stack.enter_context(patch.object(install, "_artifacts", return_value=(root / "setup.exe", root / "helper.exe")))
            stack.enter_context(patch.object(install, "run_install_acceptance", side_effect=run_install))
            if late or result is not True:
                # Failed evidence must be propagated with no success marker.
                with self.assertRaises(RuntimeError):
                    gui.main(lane is not None, installed_suite=lane)
            else:
                gui.main(lane is not None, installed_suite=lane)
        return events, out.getvalue().splitlines()

    def test_final_markers_are_disjoint_and_after_both_listeners_close(self):
        for lane, work, lines in ((None, ["conflict"], [CONFLICT]),
                                  ("mcp", ["mcp", "conflict"], MCP),
                                  ("tray", ["tray"], [TRAY])):
            with self.subTest(lane=lane), tempfile.TemporaryDirectory() as raw:
                self.assertEqual(self.route(owned_root(raw), lane), (work + ["peer closed", "proxy closed"], lines))

    def test_late_signals_and_failed_lane_prevent_every_success_marker(self):
        for lane in ("mcp", "tray"):
            for late in ("peer", "proxy", "original", None):
                with self.subTest(lane=lane, late=late), tempfile.TemporaryDirectory() as raw:
                    work = [lane] + (["conflict"] if lane == "mcp" and late else [])
                    self.assertEqual(self.route(owned_root(raw), lane, late=late, result=(late is not None)),
                                     (work + ["peer closed", "proxy closed"], []))

    def test_does_not_create_or_modify_replacement_database_before_seed_or_cleanup(self):
        with tempfile.TemporaryDirectory() as raw:
            root = owned_root(raw)
            db, fixture = fixture_db(root)
            original = root / "original.db"
            db.rename(original)
            with self.assertRaises(RuntimeError), install._seed_access(db, fixture, expected_db=db):
                self.fail("missing DB was opened")
            self.assertFalse(db.exists())
            original.rename(db)
            with self.assertRaises(RuntimeError), install._seed_access(db, fixture, expected_db=db):
                db.rename(original)
                fixture_db(root)  # A valid-looking path is not the seeded inode.
            self.assertEqual(len(grants(original)), 1)
            self.assertEqual(grants(db), [])

    def test_cleanup_refuses_replaced_grant(self):
        with tempfile.TemporaryDirectory() as raw:
            db, fixture = fixture_db(owned_root(raw))
            with self.assertRaises(RuntimeError), install._seed_access(db, fixture, expected_db=db):
                grants(db, "UPDATE agent_mcp_access SET credential_id='replacement'")
            self.assertEqual(grants(db), [("replacement",)])


class TestProcess:
    def __init__(self):
        self._handle = 918273
        self.pid = 14
        self.status = None

    def poll(self):
        return self.status

    def wait(self, *, timeout):
        if self.status is None:
            raise subprocess.TimeoutExpired("owned fixture", timeout)
        return self.status

    def terminate(self):
        raise AssertionError("Popen.terminate is not acceptance evidence")


class InstalledMcpTest(unittest.TestCase):
    def test_request_sync_closes_log_after_one_ready_request(self):
        class StatusPage:
            def __init__(self, opened, stuck=False):
                self.opened = opened
                self.stuck = stuck
                self.busy = True
                self.requests = 0
                self.front = False

            def bring_to_front(self):
                self.front = True

            def locator(self, selector):
                if selector == '.sb-popup':
                    return self.Popup(self)
                if selector == '#status-bar .sb-sync':
                    return self.Status(self)
                raise AssertionError(selector)

            def wait_for_function(self, expression):
                if expression != "!document.querySelector('#status-bar .sb-dot-syncing')":
                    raise AssertionError(expression)
                self.busy = False

            class Popup:
                def __init__(self, page):
                    self.page = page

                def is_visible(self):
                    return self.page.opened

                def wait_for(self, *, state='visible'):
                    if self.page.opened != (state == 'visible'):
                        raise TimeoutError('popup state: ' + state)

            class Status:
                def __init__(self, page):
                    self.page = page

                def click(self):
                    if not self.page.front:
                        raise AssertionError('window not foreground')
                    if self.page.opened:
                        if not self.page.stuck:
                            self.page.opened = False
                    else:
                        self.page.opened = True
                        if not self.page.busy:
                            self.page.requests += 1

        for opened in (False, True):
            with self.subTest(initially_open=opened):
                page = StatusPage(opened)
                installed_ui.request_sync(page)
                self.assertEqual(page.requests, 1)
                self.assertFalse(page.opened, 'log must not overlap Settings')

        page = StatusPage(False, stuck=True)
        with self.assertRaises(TimeoutError):
            installed_ui.request_sync(page)
        self.assertEqual(page.requests, 1)

    def stop(self, *, failure=None):
        events = []
        owned = OwnedWindows.__new__(OwnedWindows)
        owned.proc = TestProcess()
        owned.alive = Mock(side_effect=RuntimeError("owner lost") if failure == "owner" else None)
        owned.main_visible = Mock(return_value=(failure == "shown"))
        owned.tray = Mock(side_effect=AssertionError("Explorer unavailable"))

        def terminate(handle, status):
            events.append(("terminate", handle, status))
            if failure == "race":
                owned.proc.status = 0  # Death after alive(), before native termination.
                return False
            owned.proc.status = 0 if failure == "wrong exit" else status
            return True

        owned.terminate_process = terminate
        bridge = Mock()
        bridge.process.poll.return_value = None
        bridge.process.stdin.closed = False
        bridge.wait_for_installer_exit.side_effect = (
            RuntimeError("bridge never disconnected") if failure == "bridge" else
            lambda *, disconnected: events.append(("disconnect", disconnected)))
        profile = Mock()
        with (patch.object(write, "_Bridge", return_value=bridge),
              patch.object(write, "_assert_released", side_effect=lambda *_: events.append("released"), create=True),
              patch.object(write, "deny_replay", side_effect=lambda *a, **k: events.append(("replay", k["endpoint_present"]))),
              patch.object(write, "_no_existing_processes", side_effect=lambda: events.append("no processes"))):
            stop = getattr(write, "_interrupt_for_restart", None)
            self.assertIsNotNone(stop, "MCP needs a controlled interruption independent of tray")
            if failure:
                with self.assertRaises(RuntimeError):
                    stop(owned, 42, profile, "config", "token", b"request")
            else:
                stop(owned, 42, profile, "config", "token", b"request")
        owned.tray.assert_not_called()
        return events

    def test_mcp_without_tray(self):
        events = []
        token, read_token = "a" * 64, "b" * 64
        read_id, write_id, operation_id, undo_id = (str(uuid4()) for _ in range(4))
        target = str(uuid4())
        profile = Mock()
        exp = SimpleNamespace(profile=profile, folder=str(uuid4()), closed_folder=str(uuid4()),
                              private_note=str(uuid4()), new_note=str(uuid4()))
        disabled = (False, None, False)
        evidence = Mock(
            access=Mock(side_effect=[disabled, (True, read_id, False), (True, write_id, True),
                                     (True, write_id, True), disabled]),
            operations=Mock(side_effect=[[], [], [(operation_id, "agent"), (undo_id, "user_undo")]]),
            note=Mock(return_value=[]), content_matches=Mock(return_value=True), day="same day",
            journal_units=Mock(return_value=[("note", target, undo_id)]),
            group=[("note", target, None, "content", "original", "updated")],
            affected=frozenset({target}), defaults=frozenset(),
        )
        exp.sync_mode = lambda *_: contextlib.nullcontext(Mock())
        bridge = Mock()
        bridge.process.poll.return_value = None
        bridge.process.stdin.closed = False
        bridge.wait_for_installer_exit.side_effect = lambda *, disconnected: events.append(("disconnect", disconnected))
        request = None

        def guarded_write(_db, _helper, _setup, _call, name, body):
            nonlocal request
            self.assertEqual(name, "apply_changes")
            if body["label"] == "QA denied closed subfolder":
                return {"isError": True, "structuredContent": {"code": "forbidden", "message": "closed"}}
            replayed = request is not None
            if replayed:
                self.assertEqual(body, request)
                events.append("receipt replay")
            request = body
            return {"isError": False, "structuredContent": {
                "replayed": replayed, "operation_id": operation_id,
                "records": [{"target": {"kind": "note", "uuid": target}, "revision": "new"}],
            }}

        profile.guarded_write.side_effect = guarded_write

        @contextlib.contextmanager
        def app(_pw, _exe, _tmp, session, *, expose_process):
            self.assertTrue(expose_process)
            events.append(session)
            yield Mock(), TestProcess()

        def controller(proc, *_):
            owned = OwnedWindows.__new__(OwnedWindows)
            owned.proc = proc
            owned.alive = Mock()
            owned.hide_main = Mock(return_value=42)
            owned.main_visible = Mock(return_value=False)
            owned.tray = Mock(side_effect=AssertionError("Explorer unavailable"))

            def terminate(handle, status):
                events.append(("terminate", handle, status))
                proc.status = status
                return True

            owned.terminate_process = terminate
            return owned

        def codex(_tmp, _setup, _server, presented_token):
            def call(tool, args):
                if tool == "list_note_folders":
                    return {"structuredContent": {"items": [{"uuid": exp.folder}]}}
                if args["uuid"] != target:
                    return {"isError": True, "structuredContent": {"code": "forbidden", "message": "closed"}}
                return {"isError": False, "structuredContent": {"target": args, "revision": "old"}}

            inventory = write.READ_TOOLS if presented_token == read_token else write.READ_TOOLS | {"apply_changes"}
            return contextlib.nullcontext((call, lambda: inventory))

        with contextlib.ExitStack() as stack:
            for name in ("scope", "rights", "review_write", "single", "open_folder", "text", "reject_stale_save", "refusal",
                         "delivery", "validate_partial", "validate_dependency", "validate_conflict_and_revoke"):
                stack.enter_context(patch.object(write, name))
            for name, result in {"prepare_experiment": exp, "Evidence": evidence, "today": evidence.day,
                                 "dirty_editor": (Mock(), "selection"), "open_settings": Mock(),
                                 "open_standalone": Mock(), "windows_roots": None, "_Bridge": bridge}.items():
                stack.enter_context(patch.object(write, name, return_value=result))
            stack.enter_context(patch.object(write, "key_and_setup", side_effect=[(read_token, "config"), (token, "config")]))
            stack.enter_context(patch.object(write, "OwnedWindows", side_effect=controller))
            stack.enter_context(patch.object(write, "codex_client", side_effect=codex))
            stack.enter_context(patch.object(write, "_assert_released", side_effect=lambda *_: events.append("released")))
            stack.enter_context(patch.object(write, "_no_existing_processes", side_effect=lambda: events.append("no processes")))
            stack.enter_context(patch.object(write, "deny_replay", side_effect=lambda *a, **k: events.append(("replay", k["endpoint_present"]))))
            stack.enter_context(patch.object(write, "undo", side_effect=lambda *_: events.append("undo")))
            self.assertIs(write.run_installed_write(
                pw=None, installed_app=Mock(), installed_bridge=profile.helper, db=profile.db,
                tmp=Mock(), fixture=gui.Fixture(), app=app, page_named=Mock(), staged_hash=b"hash"), True)

        self.assertEqual(events, [
            "mcp-write-first", "receipt replay", ("replay", True), ("terminate", 918273, 0x4B48),
            ("disconnect", True), "released", ("replay", False), "no processes",
            "mcp-write-restart", "receipt replay", "undo",
            ("terminate", 918273, 0x4B48), ("replay", False), "no processes", "released",
        ])

    def test_failed_mcp_stops_do_not_authorize_restart(self):
        for failure, events in (
            ("owner", []), ("shown", []), ("race", [("terminate", 918273, 0x4B48)]),
            ("wrong exit", [("terminate", 918273, 0x4B48)]),
            ("bridge", [("terminate", 918273, 0x4B48)]),
        ):
            with self.subTest(failure=failure):
                self.assertEqual(self.stop(failure=failure), events)


class InstalledTrayTest(unittest.TestCase):
    def run_lane(self, root, *, failure=None):
        db, fixture = fixture_db(root)
        events = []
        staged = root / "staged.exe"
        staged.write_bytes(b"MZhelper")

        @contextlib.contextmanager
        def app(_pw, _exe, _tmp, session, *, expose_process):
            self.assertTrue(expose_process)
            proc = TestProcess()
            events.append(("launch", bool(grants(db))))
            yield Mock(), proc

        def installer(_installer, destination):
            destination.mkdir()
            (destination / "keyboard-helper.exe").write_bytes(b"MZapp")
            (destination / "keyboard-helper-mcp.exe").write_bytes(staged.read_bytes())

        def owned_window(proc, *_):
            owned = OwnedWindows.__new__(OwnedWindows)
            owned.proc = proc
            visible, current = True, 42
            owned.find = lambda *_: current
            owned.thread = lambda hwnd: 54321 if hwnd == current else 0
            owned.title = Mock()
            owned.visible = lambda hwnd: visible if hwnd == current else self.fail("wrong main HWND")

            def close_window(hwnd, _getter, title, action):
                nonlocal visible
                self.assertEqual((hwnd, title, action), (42, "Keyboard Helper", 0x0010))
                visible = False

            owned.send = close_window

            def tray(action):
                nonlocal visible, current
                events.append(action)
                if failure == "menu":
                    raise RuntimeError("menu unavailable")
                if action == "Открыть":
                    if failure == "target":
                        current = 77
                    visible = True
                elif failure != "unclosed":
                    proc.status = 0

            owned.tray = tray
            owned.terminate_process = Mock(side_effect=AssertionError("tray cannot substitute native termination"))
            return owned

        bridge = Mock()
        bridge.process.poll.return_value = None
        bridge.process.stdin.closed = False
        def read_fixture(note):
            self.assertEqual(note, fixture.note)
            events.append("read")

        bridge.read_fixture.side_effect = read_fixture
        bridge.ping.side_effect = lambda: events.append("ping")
        bridge.wait_for_installer_exit.side_effect = lambda *, disconnected: events.append(("disconnect", disconnected))
        with (patch.object(install, "_guard", return_value=(root / "app.exe", db, root)),
              patch.object(install, "_artifacts", return_value=(staged, staged)),
              patch.object(install, "_run_installer", side_effect=installer),
              patch.object(install, "_ready_bridge", return_value=bridge),
              patch("windows_conflict_smoke.windows_roots", return_value=(root.parent, root, root)),
              patch("windows_mcp_tray.OwnedWindows", side_effect=owned_window),
              patch("windows_mcp_tray.assert_executable_released", side_effect=lambda *_: events.append("released")),
              patch.object(install, "_assert_endpoint_unavailable", create=True,
                           side_effect=lambda *_: events.append("endpoint unavailable")),
              patch.object(install, "_no_existing_processes", side_effect=lambda: events.append("no processes")),
              patch("windows_mcp_settings_smoke.run_settings_acceptance",
                    side_effect=AssertionError("tray cannot enter Settings/trusted writes"))):
            args = dict(pw=None, source_exe=root / "app.exe", db=db, tmp=root, fixture=fixture,
                        app=app, page_named=Mock(), suite="tray")
            if failure:
                with self.assertRaisesRegex(RuntimeError, r"fixture I\d{3}$"):
                    install.run_install_acceptance(**args)
            else:
                self.assertIs(install.run_install_acceptance(**args), True)
        self.assertEqual(grants(db), [])
        return events

    def test_tray_without_write(self):
        with tempfile.TemporaryDirectory() as raw:
            root = owned_root(raw) / "keyboard-helper"
            root.mkdir()
            self.assertEqual(self.run_lane(root), [
                ("launch", True), "read", "ping", "Открыть", "read", "ping", "Выход", ("disconnect", True),
                "released", "endpoint unavailable", "no processes",
                ("launch", False), "endpoint unavailable", "Выход",
                "released", "endpoint unavailable", "no processes",
            ])

    def test_failed_menu_target_or_exit_never_invokes_fallback_or_reports_success(self):
        for failure, actions in (("menu", ["Открыть"]), ("target", ["Открыть"]),
                                 ("unclosed", ["Открыть", "Выход"])):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as raw:
                root = owned_root(raw) / "keyboard-helper"
                root.mkdir()
                prefix = [("launch", True), "read", "ping"]
                if failure == "unclosed":
                    actions = ["Открыть", "read", "ping", "Выход"]
                self.assertEqual(self.run_lane(root, failure=failure), prefix + actions)


if __name__ == "__main__":
    unittest.main()
