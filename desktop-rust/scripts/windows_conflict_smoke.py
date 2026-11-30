"""Destructive scenarios are confined to a fresh GitHub-hosted Windows QA VM.

Launch the application with WebView2 and a loopback TLS peer. Packaged runs
also check the disposable NSIS install. No real accounts or user profiles.
"""
import contextlib
import ctypes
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
import uuid


BRANCH = "refs/heads/qa/windows-desktop-smoke"
TITLE = "QA — план встречи"
BEFORE, EDIT, SERVER = "В среду 🌱", "В четверг 🌿", "В пятницу 🌳"
STAMP = "2026-01-02T12:00:00"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def windows_paths():
    require(sys.platform == "win32" and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
            and os.environ.get("GITHUB_REF") == BRANCH, "Refusing to open a desktop profile outside the disposable Windows QA job")
    def known_folder(code):
        buf = ctypes.create_unicode_buffer(32768)
        require(ctypes.windll.shell32.SHGetFolderPathW(None, code, None, 0, buf) == 0, "Unknown Windows application data directory")
        return Path(buf.value)
    roaming, local = known_folder(26), known_folder(28)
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
        self.profile = None
        self.sent_original = False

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


@contextlib.contextmanager
def tls_peer(tmp, fixture):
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
        def do_GET(self):
            if self.path == "/v1/auth/me" and self.headers.get("Authorization") == "Bearer " + fixture.key:
                self.respond(200, {"user_id": fixture.account})
            else:
                self.respond(404, {})
        def do_POST(self):
            if self.headers.get("Authorization") != "Bearer " + fixture.key:
                self.respond(403, {}); return
            n = int(self.headers.get("Content-Length", "0"))
            if not 0 < n <= 1024 * 1024:
                self.respond(400, {}); return
            request = json.loads(self.rfile.read(n))
            if self.path == "/v1/sync/pull" and "last_sync_at" in request:
                self.respond(200, fixture.page()); return
            if self.path == "/v1/sync/push":
                rows = request.get("changes", {}).get("notes", [])
                if any(r.get("uuid") == fixture.note for r in rows):
                    fixture.sent_original = True
            self.respond(409, {})  # This peer never accepts any writes.

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Peer) as httpd:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(tmp / "peer.pem", tmp / "peer.key")
        httpd.socket = tls.wrap_socket(httpd.socket, server_side=True)
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"https://127.0.0.1:{httpd.server_port}", tmp / "ca.pem"
        finally:
            httpd.shutdown(); thread.join(3)


@contextlib.contextmanager
def app(pw, exe, tmp, session):
    webdata = tmp / session
    webdata.mkdir()
    # Use the ephemeral port reported in this run's own new WebView2 folder;
    # never attach to another browser or to a well-known debug port.
    env = {k: v for k, v in os.environ.items() if k.upper() in {
        "APPDATA","LOCALAPPDATA","USERPROFILE","SYSTEMROOT","WINDIR","PATH","TEMP","TMP",
        "PROGRAMFILES","PROGRAMFILES(X86)","PROGRAMDATA","COMPUTERNAME","USERNAME","COMSPEC"}}
    env.update(KH_FORCE_SHOW="1", WEBVIEW2_USER_DATA_FOLDER=str(webdata),
               WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-address=127.0.0.1 --remote-debugging-port=0 --disable-background-networking --proxy-server=127.0.0.1:9",
               HTTPS_PROXY="http://127.0.0.1:9", HTTP_PROXY="http://127.0.0.1:9", NO_PROXY="127.0.0.1,localhost")
    proc = subprocess.Popen([str(exe)], cwd=tmp, env=env)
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
                    yield browser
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


def main(require_installer=False):
    exe, db = windows_paths()  # Before imports, starting a process, or opening any DB.
    installer_env = ("WINDOWS_MCP_NSIS_INSTALLER", "WINDOWS_MCP_STAGED_BRIDGE")
    installing = all(os.environ.get(k) for k in installer_env)
    require(not (require_installer or any(os.environ.get(k) for k in installer_env)) or installing,
            "Missing required installer or staged helper")
    from playwright.sync_api import sync_playwright
    fixture = Fixture()
    # The hosted VM is discarded after this job; WebView2 children can briefly
    # retain file locks. Never clean or reset an existing desktop data folder.
    tmp = Path(tempfile.mkdtemp(prefix="desktop-qa-", dir=os.environ["RUNNER_TEMP"]))
    def connection():
        return sqlite3.connect(db.as_uri()+"?mode=rw", uri=True, timeout=5)
    with sync_playwright() as pw, tls_peer(tmp, fixture) as (url, ca):
        with app(pw, exe, tmp, "initial-webview") as browser:
            main_page = page_named(browser, "index.html")
            skip = main_page.get_by_role("button", name="Skip", exact=True)
            skip.click()
            skip.wait_for(state="hidden")  # Native setup_complete was awaited before removal.
            main_page.locator('.tab-btn[title="Settings"]').wait_for()
        with contextlib.closing(connection()) as c, c:
            fixture.seed(c, url, ca)
            fixture.verify_profile(c)
        if installing:
            from windows_mcp_install_smoke import run_install_acceptance
            run_install_acceptance(pw=pw, source_exe=exe, db=db, tmp=tmp,
                                   fixture=fixture, app=app, page_named=page_named)
        with app(pw, exe, tmp, "accept-webview") as browser:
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
        with app(pw, exe, tmp, "restore-webview") as browser:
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
        require(not fixture.sent_original, "A local edit of the original was offered for upload")
    print("PASS: native Windows WebView2 rejected a stale choice, accepted a fresh version, and restored once after restart.")


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser()
    parser.add_argument("--require-installer", action="store_true")
    try:
        main(parser.parse_args().require_installer)
    except Exception as exc:
        # Public check annotation: only source line numbers, never exception
        # text, process arguments, test note bodies or session credentials.
        import traceback
        if os.environ.get("GITHUB_ACTIONS") == "true":
            sources = {Path(__file__).resolve(): "gui",
                       Path(__file__).resolve().with_name("windows_mcp_install_smoke.py"): "install"}
            frames = [f"{sources[Path(f.filename).resolve()]}:{f.lineno}"
                      for f in traceback.extract_tb(exc.__traceback__) if Path(f.filename).resolve() in sources]
            print("::error::Windows fixture failed at " + " -> ".join(frames), flush=True)
            if re.fullmatch(r"Windows installer acceptance failed at fixture I[0-9]{3}", str(exc)):
                print("::error::" + str(exc), flush=True)
        raise
