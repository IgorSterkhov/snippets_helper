"""Fail-closed provenance check for the installed Windows write fixture."""

import contextlib
from dataclasses import dataclass
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import sqlite3
import ssl
import stat
from urllib.parse import urlsplit
import uuid


def require(condition, stage):
    if not condition:
        raise RuntimeError(f"Windows write fixture guard: {stage}")


def uuid4(value):
    try:
        parsed = uuid.UUID(value)
        return parsed.version == 4 and str(parsed) == value
    except (ValueError, TypeError, AttributeError):
        return False


def exact_path(raw, *, directory=False, missing=False):
    """Inspect components before following any link, including Windows junctions."""
    path = Path(raw)
    require(path.is_absolute() and ".." not in path.parts, "path")
    if os.name == "nt":
        require(re.fullmatch(r"[A-Za-z]:\\", path.anchor) is not None
                and all(":" not in p for p in path.parts[1:]), "drive")
    for component in (*reversed(path.parents), path):
        try:
            attributes = component.lstat()
        except FileNotFoundError:
            require(missing and component == path, "missing path")
            return path
        require(not stat.S_ISLNK(attributes.st_mode)
                and not (getattr(attributes, "st_file_attributes", 0)
                         & stat.FILE_ATTRIBUTE_REPARSE_POINT), "linked path")
        if component != path or directory:
            require(stat.S_ISDIR(attributes.st_mode), "directory")
        else:
            require(stat.S_ISREG(attributes.st_mode) and attributes.st_nlink == 1, "file")
    require(path.resolve(strict=True) == path, "path alias")
    return path


def file_id(path):
    attributes = path.stat()
    require(attributes.st_ino > 0, "file identity")
    return attributes.st_dev, attributes.st_ino


def checked_db(db, expected):
    require(db == expected, "database path")
    exact_path(db)
    for suffix in ("-wal", "-shm", "-journal"):
        exact_path(db.with_name(db.name + suffix), missing=True)
    return file_id(db)


def loopback_port(url):
    try:
        parsed = urlsplit(url)
        port = parsed.port
    except (ValueError, TypeError):
        raise RuntimeError("Windows write fixture guard: TLS address") from None
    require(port is not None and 0 < port < 65536 and url == f"https://127.0.0.1:{port}",
            "TLS address")
    return port


@dataclass(frozen=True, repr=False)
class WriteProfile:
    runner_temp: Path
    roaming: Path
    tmp: Path
    db: Path
    db_id: tuple
    helper: Path
    helper_sha256: bytes
    profile: str
    account: str
    sync_key: str
    url: str
    ca: Path
    ca_sha256: bytes
    nonce: str
    marker: str
    folder: str

    @property
    def endpoint(self):
        return rf"\\.\pipe\keyboard-helper-mcp-{self.profile}"

    @property
    def marker_text(self):
        return f"Desktop write QA {self.nonce} 🌱"

    def check_paths(self, db, helper):
        require(self.tmp.parent == self.runner_temp and self.tmp.name.startswith("desktop-qa-"),
                "QA directory")
        exact_path(self.tmp, directory=True)
        require(checked_db(db, self.roaming / "keyboard-helper/keyboard_helper.db") == self.db_id
                and db == self.db, "original database")
        require(helper == self.helper == self.tmp / "nsis-current-user/keyboard-helper-mcp.exe",
                "helper path")
        exact_path(helper)
        require(0 < helper.stat().st_size <= 200 * 1024 * 1024, "helper size")
        # The digest was taken from the separately built/staged helper before
        # NSIS was run. Never derive the expected digest from UI setup text.
        with helper.open("rb") as stream:
            require(hashlib.file_digest(stream, "sha256").digest() == self.helper_sha256,
                    "helper digest")
        require(self.ca == self.tmp / "ca.pem", "CA path")
        exact_path(self.ca)
        require(0 < self.ca.stat().st_size <= 32 * 1024, "CA size")
        with self.ca.open("rb") as stream:
            require(hashlib.file_digest(stream, "sha256").digest() == self.ca_sha256, "CA digest")
        require(all(uuid4(v) for v in (self.profile, self.account, self.marker, self.folder))
                and len({self.profile, self.account, self.marker, self.folder}) == 4
                and re.fullmatch(r"[0-9a-f]{48}", self.sync_key)
                and re.fullmatch(r"[0-9a-f]{48}", self.nonce), "fixture identity")
        loopback_port(self.url)

    def check_db(self, conn, *, seeded):
        require(conn.execute("SELECT singleton,profile_uuid FROM agent_local_profile").fetchall()
                == [(1, self.profile)], "profile UUID")
        settings = conn.execute("""SELECT computer_id,setting_key,setting_value FROM app_settings
            WHERE setting_key IN ('setup_complete','sync_api_url','sync_api_key','sync_ca_cert')""").fetchall()
        require(len(settings) == 4 and len({r[0] for r in settings}) == 1
                and {k: v for _, k, v in settings} == {
                    "setup_complete": "1", "sync_api_url": self.url,
                    "sync_api_key": self.sync_key, "sync_ca_cert": str(self.ca),
                }, "sync settings")
        if seeded:
            rows = conn.execute("""SELECT n.title,n.content,n.sync_status,n.user_id,f.uuid
                FROM notes n JOIN note_folders f ON n.folder_id=f.id WHERE n.uuid=?""",
                                (self.marker,)).fetchall()
            require(rows == [(self.marker_text, self.marker_text, "synced", self.account, self.folder)],
                    "database marker")

    def check_tls(self):
        # HTTPConnection does not use proxies or redirects. Only this literal
        # loopback address, with the original fixture CA and key, is permitted.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=self.ca)
        peer = http.client.HTTPSConnection("127.0.0.1", loopback_port(self.url),
                                           context=context, timeout=5)
        with contextlib.closing(peer):
            peer.request("GET", "/v1/qa/marker", headers={"Authorization": "Bearer " + self.sync_key})
            response = peer.getresponse()
            require(response.status == 200 and json.loads(response.read(1025)) == {
                "account": self.account, "nonce": self.nonce,
            }, "TLS marker")

    def validate(self, db, helper, setup):
        """Run also before launching a setup-backed client, and after restart."""
        from windows_mcp_settings_smoke import validate_setup

        self.check_paths(db, helper)
        validate_setup(setup, helper, self.endpoint)
        self.check_tls()
        # Paths checked before the blocking TLS read are not proof for this open.
        require(checked_db(db, self.db) == self.db_id, "database changed during preflight")
        with contextlib.closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=5)) as conn:
            require(checked_db(db, self.db) == self.db_id, "opened database")
            self.check_db(conn, seeded=True)

    def attest(self, db, helper, setup, read_tool):
        """Verify expected paths, local TLS and a nonce through a live MCP read."""
        try:
            self.validate(db, helper, setup)
            result = read_tool("get_record", {"kind": "note", "uuid": self.marker})
            row = result.get("structuredContent", {})
            require(result.get("isError") is False
                    and row.get("target") == {"kind": "note", "uuid": self.marker}
                    and row.get("fields", {}).get("content") == self.marker_text
                    and row.get("fields", {}).get("title") == self.marker_text, "MCP marker")
        except Exception:
            raise RuntimeError("Windows write fixture attestation failed") from None

    def guarded_write(self, db, helper, setup, tool, name, arguments):
        """``tool(name, arguments)`` is a direct authenticated MCP tool call."""
        require(name == "apply_changes", "write operation")
        self.attest(db, helper, setup, tool)
        return tool(name, arguments)
