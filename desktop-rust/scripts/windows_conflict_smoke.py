"""Destructive scenarios are confined to a fresh GitHub-hosted Windows QA VM.

Launch the application with WebView2 and a loopback TLS peer. Packaged runs
also check the disposable NSIS install. No real accounts or user profiles.
"""
import contextlib
import ctypes
from functools import partial
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import unquote, urlsplit
import uuid


BRANCH = "refs/heads/qa/windows-desktop-smoke"
TITLE = "QA — план встречи"
BEFORE, EDIT, SERVER = "В среду 🌱", "В четверг 🌿", "В пятницу 🌳"
STAMP = "2026-01-02T12:00:00"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def windows_roots():
    from windows_mcp_write_profile import exact_path

    require(sys.platform == "win32" and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
            and os.environ.get("GITHUB_REF") == BRANCH, "Refusing to open a desktop profile outside the disposable Windows QA job")
    def known_folder(code):
        buf = ctypes.create_unicode_buffer(32768)
        require(ctypes.windll.shell32.SHGetFolderPathW(None, code, None, 0, buf) == 0, "Unknown Windows application data directory")
        return Path(buf.value)
    roaming, local = (exact_path(known_folder(code), directory=True) for code in (26, 28))
    runner_temp = exact_path(Path(os.environ["RUNNER_TEMP"]), directory=True)
    require(roaming == Path(os.environ["APPDATA"]) and local == Path(os.environ["LOCALAPPDATA"])
            and runner_temp not in (roaming, local) and runner_temp != Path(runner_temp.anchor),
            "Unexpected Windows QA roots")
    return roaming, local, runner_temp


def windows_paths():
    roaming, local, _ = windows_roots()
    for parent in (roaming, local):
        for name in ("keyboard-helper", "com.keyboard-helper.app"):
            require(not os.path.lexists(parent / name), "Existing application data; refusing to start or modify it")
    exe = Path(__file__).resolve().parents[1] / "src-tauri/target/debug/keyboard-helper.exe"
    require(exe.is_file(), "Missing QA executable")
    return exe, roaming / "keyboard-helper/keyboard_helper.db"


class Fixture:
    def __init__(self):
        self.account, self.folder, self.note = (str(uuid.uuid4()) for _ in range(3))
        self.key = secrets.token_hex(24)
        self.nonce = secrets.token_hex(24)
        self.profile = None
        self.database_id = None
        self.startup_defaults = None
        self.tls_identity = None
        self.mcp_sync = None
        self.sent_original = False
        self.peer_publication = threading.Event()
        self.proxy_publication = threading.Event()

    def no_publication_attempts(self):
        require(not self.peer_publication.is_set() and not self.proxy_publication.is_set(),
                "Unexpected desktop publication attempt")

    def page(self):
        return {"server_time": STAMP, "changes": {
            "note_folders": [{"id": 100, "uuid": self.folder, "name": "QA", "parent_id": None,
                              "updated_at": STAMP, "sort_order": 0, "is_deleted": False}],
            "notes": [{"uuid": self.note, "title": TITLE, "content": SERVER,
                       "folder_uuid": self.folder, "created_at": STAMP, "updated_at": STAMP,
                       "is_pinned": 0, "pinned_sort_order": 0, "is_deleted": False}]}}

    def seed(self, c, url, ca):
        # The fresh app created its schema and wrote this computer_id on Skip.
        [(computer,)] = c.execute("SELECT computer_id FROM app_settings WHERE setting_key='setup_complete' AND setting_value='1'").fetchall()
        require(not c.execute("SELECT 1 FROM app_settings WHERE setting_key IN ('sync_api_url','sync_api_key','sync_ca_cert')").fetchone(), "Unexpected sync credentials")
        [(self.profile,)] = c.execute("SELECT profile_uuid FROM agent_local_profile").fetchall()
        for key, value in (("sync_api_url", url), ("sync_api_key", self.key), ("sync_ca_cert", str(ca))):
            c.execute("INSERT INTO app_settings VALUES(?,?,?)", (computer, key, value))
        scope = json.dumps([self.profile, url, self.account], separators=(",", ":"))
        c.execute("""INSERT INTO sync_comparison_identity(computer_id,generation,profile,endpoint,ca_hash,account,epoch)
            SELECT ?,generation,?,?,?,?,? FROM sync_session_generation WHERE singleton=1""",
                  (computer, self.profile, url, hashlib.sha256(ca.read_bytes()).hexdigest(), self.account, str(uuid.uuid4())))
        fid = c.execute("""INSERT INTO note_folders(name,uuid,updated_at,sync_status,user_id)
                        VALUES('QA',?,?,'synced',?)""", (self.folder, STAMP, self.account)).lastrowid
        c.execute("""INSERT INTO notes(folder_id,title,content,created_at,updated_at,uuid,sync_status,user_id)
                  VALUES(?,?,?,?,?,?,'pending',?)""", (fid, TITLE, BEFORE, STAMP, STAMP, self.note, self.account))
        cid = c.execute("""INSERT INTO sync_comparisons(scope,kind,record_uuid,label,local_at,local_status,local_json)
                        VALUES(?,'notes',?,?,?,'saved',?)""", (scope, self.note, TITLE, STAMP, json.dumps({"content": BEFORE}))).lastrowid
        c.execute("INSERT INTO sync_comparison_holds(comparison_id) VALUES(?)", (cid,))

    def verify_profile(self, c):
        require(c.execute("SELECT profile_uuid FROM agent_local_profile").fetchall() == [(self.profile,)], "Wrong test database")

    def verify_stale_rejection(self, c):
        self.verify_profile(c)
        require(c.execute("SELECT content FROM notes WHERE uuid=?", (self.note,)).fetchall() == [(EDIT,)],
                "Stale acceptance changed the local text")
        require(c.execute("""SELECT count(*) FROM sync_comparison_holds h JOIN sync_comparisons p
                             ON p.id=h.comparison_id WHERE p.record_uuid=?""", (self.note,)).fetchone() == (1,),
                "Stale acceptance released the hold")
        require(c.execute("SELECT count(*) FROM sync_resolution_archives").fetchone() == (0,),
                "Stale acceptance created a recovery archive")


class QuietServer(http.server.ThreadingHTTPServer):
    # On context exit, join in-flight handlers before checking their flags.
    daemon_threads = False

    def handle_error(self, *_):
        pass  # Never include paths, payloads, headers or targets in diagnostics.

    def finish_request(self, request, address):
        request.settimeout(8)
        super().finish_request(request, address)


@contextlib.contextmanager
def serve_loopback(server):
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server.server_port
    finally:
        server.shutdown()
        thread.join(3)
        require(not thread.is_alive(), "Loopback listener did not stop")


@contextlib.contextmanager
def denied_egress(fixture):
    def telegraph(target, *, authority=False):
        try:
            name = urlsplit("//" + target if authority else target).hostname
        except ValueError:
            return False
        host = (name or "").rstrip(".").lower()
        return host == "telegra.ph" or host.endswith(".telegra.ph")

    class Deny(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def parse_request(self):
            if not super().parse_request():
                return False
            if (telegraph(self.path, authority=self.command == "CONNECT")
                    or telegraph(self.headers.get("Host", ""), authority=True)):
                fixture.proxy_publication.set()
            # No tunneling, DNS, redirect, body consumption or remote request.
            self.close_connection = True
            self.send_response(403)
            self.send_header("Content-Length", "0")
            self.send_header("Connection", "close")
            self.end_headers()
            return False

    with QuietServer(("127.0.0.1", 0), Deny) as server, serve_loopback(server) as port:
        yield port


def publication_route(method, target):
    try:
        url = urlsplit(target)
        path = unquote(url.path).lower().rstrip("/")
    except ValueError:
        return False
    # The desktop asks its sync peer for existing Telegra.ph metadata when
    # showing a snippet. This exact local route does not publish anything.
    if (method == "GET" and url.path == "/v1/share-links/telegraph"
            and not (url.scheme or url.netloc or url.fragment)):
        return False
    if path == "/v1/share-links/telegraph" or path.startswith("/v1/share-links/telegraph/"):
        return True
    return method not in ("GET", "HEAD") and any(
        path == prefix or path.startswith(prefix + "/") for prefix in ("/v1/share-links", "/v1/public/share", "/share"))


@contextlib.contextmanager
def tls_peer(tmp, fixture):
    from windows_mcp_write_profile import exact_path

    exact_path(tmp, directory=True)
    for name in ("ca.key", "ca.pem", "ca.srl", "peer.key", "peer.csr", "peer.ext", "peer.pem"):
        require(not os.path.lexists(tmp / name), "Refusing existing TLS fixture files")
    openssl = Path(os.environ.get("ProgramFiles", "/nonexistent")) / "Git/usr/bin/openssl.exe"
    if not openssl.is_file():
        openssl = "openssl"
    def cert(*args):
        subprocess.run([openssl, *args], cwd=tmp, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)
    cert("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem",
         "-subj", "/CN=Disposable desktop QA CA", "-days", "2", "-addext", "basicConstraints=critical,CA:TRUE")
    cert("req", "-newkey", "rsa:2048", "-nodes", "-keyout", "peer.key", "-out", "peer.csr",
         "-subj", "/CN=127.0.0.1")
    with (tmp / "peer.ext").open("x", encoding="ascii") as out:
        out.write("basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1\n")
    cert("x509", "-req", "-in", "peer.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
         "-out", "peer.pem", "-days", "2", "-extfile", "peer.ext")

    class Peer(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass
        def respond(self, status, data):
            payload = json.dumps(data).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        def parse_request(self):
            if not super().parse_request():
                return False
            if publication_route(self.command, self.path):
                fixture.peer_publication.set()
                self.respond(403, {})
                self.close_connection = True
                return False
            return True
        def do_GET(self):
            if self.headers.get("Authorization") == "Bearer " + fixture.key:
                if self.path == "/v1/auth/me":
                    self.respond(200, {"user_id": fixture.account}); return
                if self.path == "/v1/qa/marker":
                    self.respond(200, {"account": fixture.account, "nonce": fixture.nonce}); return
            self.respond(404, {})
        def do_POST(self):
            if self.headers.get("Authorization") != "Bearer " + fixture.key:
                self.respond(403, {}); return
            try:
                n = int(self.headers.get("Content-Length", "0"))
                if not 0 < n <= 1024 * 1024:
                    raise ValueError()
                request = json.loads(self.rfile.read(n))
                if not isinstance(request, dict):
                    raise ValueError()
            except (UnicodeError, ValueError):
                self.respond(400, {}); return
            mode = fixture.mcp_sync
            if self.path == "/v1/sync/push":
                changes = request.get("changes")
                # Keep the original sentinel even for rejected or malformed
                # pushes, including a UUID submitted under the wrong table.
                if isinstance(changes, dict) and any(
                        isinstance(row, dict) and row.get("uuid") == fixture.note
                        for rows in changes.values() if isinstance(rows, list) for row in rows):
                    fixture.sent_original = True
            if mode is not None and self.path in ("/v1/sync/pull", "/v1/sync/push"):
                self.respond(*mode.request(self.path.rsplit("/", 1)[1], request)); return
            if self.path == "/v1/sync/pull" and "last_sync_at" in request:
                self.respond(200, fixture.page()); return
            self.respond(409, {})  # Original scenario always rejects pushes.

    with QuietServer(("127.0.0.1", 0), Peer) as httpd:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(tmp / "peer.pem", tmp / "peer.key")
        httpd.socket = tls.wrap_socket(httpd.socket, server_side=True)
        with serve_loopback(httpd) as port:
            url, ca = f"https://127.0.0.1:{port}", tmp / "ca.pem"
            fixture.tls_identity = (url, ca, hashlib.sha256(ca.read_bytes()).digest())
            try:
                yield url, ca
            finally:
                fixture.tls_identity = None


@contextlib.contextmanager
def app(pw, exe, tmp, session, *, expose_process=False, egress_port=9):
    webdata = tmp / session
    webdata.mkdir()
    # Use the ephemeral port reported in this run's own new WebView2 folder;
    # never attach to another browser or to a well-known debug port.
    env = {k: v for k, v in os.environ.items() if k.upper() in {
        "APPDATA","LOCALAPPDATA","USERPROFILE","SYSTEMROOT","WINDIR","PATH","TEMP","TMP",
        "PROGRAMFILES","PROGRAMFILES(X86)","PROGRAMDATA","COMPUTERNAME","USERNAME","COMSPEC"}}
    require(type(egress_port) is int and 0 < egress_port < 65536, "Invalid QA egress observer")
    proxy = f"http://127.0.0.1:{egress_port}"
    env.update(KH_FORCE_SHOW="1", WEBVIEW2_USER_DATA_FOLDER=str(webdata),
               WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=("--remote-debugging-address=127.0.0.1 --remote-debugging-port=0 "
                                                        f"--disable-background-networking --proxy-server={proxy}"),
               HTTPS_PROXY=proxy, HTTP_PROXY=proxy, ALL_PROXY=proxy, NO_PROXY="127.0.0.1,localhost")
    proc = subprocess.Popen([str(exe)], cwd=tmp, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        end = time.monotonic() + 50
        while time.monotonic() < end:
            require(proc.poll() is None, "Desktop exited before WebView2 opened")
            files = list(webdata.rglob("DevToolsActivePort"))
            if len(files) == 1:
                lines = files[0].read_text(encoding="ascii").splitlines()
                if len(lines) == 2 and re.fullmatch(r"/devtools/browser/[\w-]+", lines[1]):
                    port = int(lines[0])
                    require(0 < port < 65536, "Invalid test port")
                    browser = pw.chromium.connect_over_cdp(f"ws://127.0.0.1:{port}{lines[1]}", timeout=12000)
                    yield (browser, proc) if expose_process else browser
                    return
            time.sleep(.25)
        raise RuntimeError("QA WebView2 did not report its own debugging endpoint")
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=15)


def page_named(browser, name):
    host = "khmcp.localhost" if name == "mcp-settings.html" else "khapp.localhost"
    end = time.monotonic() + 30
    loop = browser.new_browser_cdp_session()
    try:
        while time.monotonic() < end:
            loop.send("Browser.getVersion")  # pump sync Playwright's event queue
            for context in browser.contexts:
                for page in context.pages:
                    if page.url == f"http://{host}/{name}":
                        return page
            time.sleep(.15)
    finally:
        loop.detach()
    raise RuntimeError("Missing packaged WebView2 page: " + name)


def open_inspector(browser):
    main = page_named(browser, "index.html")
    main.locator('.tab-btn[title="Settings"]').click()
    main.locator(".settings-tab-btn").filter(has_text=re.compile("^Sync$")).click()
    main.locator("[data-open-sync-comparison]").click()
    view = page_named(browser, "sync-comparison.html")
    view.bring_to_front()
    view.locator("[data-conflict-id]").filter(has_text=TITLE).click()
    return view


def main(require_installer=False, installed_suite=None):
    installer_env = ("WINDOWS_MCP_NSIS_INSTALLER", "WINDOWS_MCP_STAGED_BRIDGE")
    require((require_installer and installed_suite in ("mcp", "tray")
             and all(os.environ.get(key) for key in installer_env))
            or (not require_installer and installed_suite is None
                and not any(key in os.environ for key in installer_env)),
            "Windows installer acceptance failed at fixture I100")
    exe, db = windows_paths()  # Before imports, starting a process, or opening any DB.
    if installed_suite is not None:
        from windows_mcp_install_smoke import _artifacts, run_install_acceptance
        _artifacts()  # Missing or invalid artifacts must not launch even the setup app.
    from windows_mcp_experiment import capture_startup_defaults
    from windows_mcp_write_profile import checked_db

    roaming, _, runner_temp = windows_roots()
    from playwright.sync_api import sync_playwright
    fixture = Fixture()
    # The hosted VM is discarded after this job; WebView2 children can briefly
    # retain file locks. Never clean or reset an existing desktop data folder.
    tmp = Path(tempfile.mkdtemp(prefix="desktop-qa-", dir=runner_temp))
    def connection():
        require(checked_db(db, roaming / "keyboard-helper/keyboard_helper.db") == fixture.database_id,
                "Unexpected database instance")
        return sqlite3.connect(db.as_uri()+"?mode=rw", uri=True, timeout=5)
    with denied_egress(fixture) as proxy_port, sync_playwright() as pw, tls_peer(tmp, fixture) as (url, ca):
        launch = partial(app, egress_port=proxy_port)
        with launch(pw, exe, tmp, "initial-webview") as browser:
            main_page = page_named(browser, "index.html")
            skip = main_page.get_by_role("button", name="Skip", exact=True)
            skip.click()
            skip.wait_for(state="hidden")  # Native setup_complete was awaited before removal.
            main_page.locator('.tab-btn[title="Settings"]').wait_for()
        fixture.database_id = checked_db(db, roaming / "keyboard-helper/keyboard_helper.db")
        with contextlib.closing(connection()) as c, c:
            fixture.startup_defaults = capture_startup_defaults(c)
            fixture.seed(c, url, ca)
            fixture.verify_profile(c)
        if installed_suite is not None:
            require(run_install_acceptance(pw=pw, source_exe=exe, db=db, tmp=tmp,
                                           fixture=fixture, app=launch, page_named=page_named,
                                           suite=installed_suite) is True,
                    "Windows installer acceptance failed at fixture I498")
        if installed_suite != "tray":
            _run_webview_recovery(pw, exe, tmp, fixture, launch, connection)
    require(not fixture.sent_original, "A local edit of the original was offered for upload")
    fixture.no_publication_attempts()  # Both listeners and all app processes have stopped.
    if installed_suite == "tray":
        print("PASS: installed tray opened the main window and exited gracefully with and without access.")
        return
    if installed_suite == "mcp":
        print("PASS: disposable current-user NSIS install replaced its live helper and the reinstalled helper read the isolated fixture.")
        print("PASS: installed Settings granted a folder, generated a working Codex config, then revoked access.")
    print("PASS: native Windows WebView2 rejected a stale choice, accepted a fresh version, and restored once after restart.")
    if installed_suite == "mcp":
        print("PASS: installed MCP trusted writes and recovery")


def _run_webview_recovery(pw, exe, tmp, fixture, launch, connection):
    require(fixture.mcp_sync is None, "MCP sync mode must be closed before conflict QA")
    with launch(pw, exe, tmp, "accept-webview") as browser:
        view = open_inspector(browser)
        view.locator("[data-fetch-live]").click()
        view.get_by_text(SERVER, exact=True).wait_for()
        with contextlib.closing(connection()) as c, c:
            fixture.verify_profile(c)
            require(c.execute("UPDATE notes SET content=? WHERE uuid=? AND content=?", (EDIT, fixture.note, BEFORE)).rowcount == 1, "Missing QA note")
        view.locator("[data-accept]").click()
        view.locator("[data-confirm]").click()
        view.get_by_text("The versions changed.", exact=False).wait_for()
        with contextlib.closing(connection()) as c:
            fixture.verify_stale_rejection(c)
        view.locator("[data-fetch-live]").click()
        view.get_by_text(EDIT, exact=True).wait_for()
        view.locator("[data-accept]").click()
        view.locator("[data-confirm]").click()
        view.locator("[data-restore]").wait_for()
    with contextlib.closing(connection()) as c:
        fixture.verify_profile(c)
    with launch(pw, exe, tmp, "restore-webview") as browser:
        view = open_inspector(browser)
        view.locator("[data-restore]").click()
        view.locator("[data-confirm]").click()
        view.get_by_text("Separate copy created.", exact=False).wait_for()
        require(view.locator("[data-restore]").count() == 0, "Restore is still offered after success")
    with contextlib.closing(connection()) as c:
        fixture.verify_profile(c)
        require(c.execute("SELECT content FROM notes WHERE uuid=?", (fixture.note,)).fetchall() == [(SERVER,)], "Original changed")
        rows = c.execute("""SELECT n.uuid,n.content FROM notes n JOIN sync_resolution_archives a ON a.restored_uuid=n.uuid
                           JOIN sync_comparisons h ON h.id=a.comparison_id WHERE h.record_uuid=?""", (fixture.note,)).fetchall()
        require(len(rows) == 1 and rows[0][0] != fixture.note and rows[0][1] == EDIT, "Recovery copy mismatch")
        require(c.execute("SELECT count(*) FROM notes WHERE content=?", (EDIT,)).fetchone() == (1,), "Duplicate recovery copy")


def failure_locations(exc):
    # Match exact checkout filenames, without resolving an untrusted name or
    # asking traceback/linecache to load source. Keep the CI filter in sync.
    root = os.path.dirname(os.path.abspath(__file__))
    sources = {os.path.join(root, filename): alias for filename, alias in (
        ("windows_conflict_smoke.py", "gui"),
        ("windows_mcp_install_smoke.py", "install"),
        ("windows_mcp_installed_write.py", "write"),
        ("windows_mcp_installed_ui.py", "ui"),
        ("windows_mcp_tray.py", "tray"),
    )}
    frames, seen_frames, seen_errors = [], set(), set()
    for _ in range(8):  # Bounded even when every linked error has no approved frames.
        if exc is None or id(exc) in seen_errors:
            break
        seen_errors.add(id(exc))
        # Exception subclasses can override these attributes. Read the actual
        # BaseException slots, without calling subclass code during reporting.
        tb = BaseException.__traceback__.__get__(exc)
        for _ in range(32):  # Count all frames, not just ones we can report.
            if tb is None:
                break
            filename = tb.tb_frame.f_code.co_filename
            alias = sources.get(filename) if type(filename) is str else None
            line = tb.tb_lineno
            if alias is not None and type(line) is int and 0 < line <= 9_999_999_999:
                frame = (alias, line)
                if frame not in seen_frames:
                    seen_frames.add(frame)
                    frames.append(f"{alias}:{line}")
                    if len(frames) == 24:
                        return frames
            tb = tb.tb_next
        # `from None` hides the context from normal formatting but retains it.
        cause = BaseException.__cause__.__get__(exc)
        exc = cause if cause is not None else BaseException.__context__.__get__(exc)
    return frames


def cli(argv=None):
    import argparse

    class Parser(argparse.ArgumentParser):
        def error(self, _message):
            # argparse's default error may echo arbitrary command-line text.
            raise RuntimeError("Windows installer acceptance failed at fixture I100")

    parser = Parser(allow_abbrev=False)
    parser.add_argument("--require-installer", action="store_true")
    parser.add_argument("--installed-suite", action="append", choices=("mcp", "tray"), metavar="mcp|tray")
    try:
        args = parser.parse_args() if argv is None else parser.parse_args(argv)
        require(args.installed_suite is None or len(args.installed_suite) == 1,
                "Windows installer acceptance failed at fixture I100")
        main(args.require_installer, installed_suite=args.installed_suite[0] if args.installed_suite else None)
    except Exception as exc:
        # Public check annotation: only source line numbers, never exception
        # text, process arguments, test note bodies or session credentials.
        if os.environ.get("GITHUB_ACTIONS") == "true":
            try:
                frames = failure_locations(exc)
            except Exception:
                # Optional location diagnostics must not hide the fixed failure
                # marker or turn a redacted failure into a raw traceback.
                frames = []
            if frames:
                print("::error::Windows fixture failed at " + " -> ".join(frames), flush=True)
            # The fixture emits these markers as plain RuntimeErrors. Never
            # call an arbitrary exception formatter or print its arguments.
            if type(exc) is RuntimeError and len(exc.args) == 1 and type(exc.args[0]) is str:
                message = exc.args[0]
                installed = re.fullmatch(r"Windows installer acceptance failed at fixture (I[0-9]{3})", message)
                if installed:
                    code = installed[1]
                    print("::error::Windows installer acceptance failed at fixture " + code, flush=True)
                    if code in {"I602", "I609", "I611"}:
                        print("::error::BLOCKED: same-token public link evidence not established", flush=True)
                elif message == "Unexpected desktop publication attempt":
                    print("::error::Unexpected desktop publication attempt", flush=True)
        raise SystemExit(1) from None


if __name__ == "__main__":
    cli()
