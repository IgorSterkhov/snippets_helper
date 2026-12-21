#!/usr/bin/env python3
"""Run the two authenticated Windows MCP QA artifacts from WSL2, without an app install."""

from __future__ import annotations

import argparse
from collections.abc import Callable
from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
import hmac
import json
import os
from pathlib import Path
import queue
import re
import secrets
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
from typing import BinaryIO
import zipfile

from mcp_codex_smoke import run_codex_checks, wsl_fixture_edits
from wsl_mcp_temp import PAIR_FILES, StagedPair, Workspace, WorkspaceError, write_workspace


HELPER, RUNTIME = PAIR_FILES
FIXTURE_TEST = "agent::ipc_tests::mcp_wsl_disposable_fixture"
WRITE_TEST = "agent::ipc_tests::mcp_wsl_disposable_write_fixture"
PIPE_PREFIX = r"\\.\pipe\keyboard-helper-mcp-"
UUID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
READY = b"KH_WSL_FIXTURE "
WRITE_READY = b"KH_WSL_WRITE_FIXTURE "
WRITE_VERIFIED = b"KH_WSL_WRITE_VERIFIED"
WRITE_BLOCKED = b"KH_WSL_WRITE_BLOCKED_ISOLATION"
EXTRA_REJECTED = b"KH_WSL_WRITE_REJECTED_EXTRA_INPUT"
WRITE_PREFIX = f"test {WRITE_TEST} ... ".encode("ascii")
PASSED = re.compile(rb"test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; "
                    rb"\d+ filtered out; finished in \d+(?:\.\d+)?s")
FAILED = re.compile(rb"test result: FAILED\. 0 passed; 1 failed; 0 ignored; 0 measured; "
                    rb"\d+ filtered out; finished in \d+(?:\.\d+)?s")
MAX_ARCHIVE_BYTES = 128 * 1024 * 1024
MAX_EXTRACTED_BYTES = 256 * 1024 * 1024
MAX_FIXTURE_OUTPUT = 64 * 1024
MAX_FIXTURE_LINE = 4096
CHUNK = 64 * 1024
LOCAL_ZIP_HEADER = struct.Struct("<4s5H3I2H")
# ZIP64 and timestamp-only fields. Never interpret link or alternate path metadata.
ALLOWED_ZIP_EXTRA = {0x0001, 0x000A, 0x5455}


class SmokeError(RuntimeError):
    """Messages safe to show without subprocess output or credential material."""


def validated_temp_root(value: str) -> Path:
    root = Path(value)
    if not root.is_absolute() or root == Path("/"):
        raise SmokeError("temporary parent must be an absolute, non-root directory")
    try:
        canonical = root.resolve(strict=True)
    except (OSError, RuntimeError) as exc:
        raise SmokeError("temporary parent must be an existing directory without aliases") from exc
    if canonical != root or not root.is_dir():
        raise SmokeError("temporary parent must be an existing directory without aliases")
    return root


def check_zip_extra(extra: bytes) -> None:
    while extra:
        if len(extra) < 4:
            raise SmokeError("malformed ZIP metadata")
        kind, size = struct.unpack_from("<HH", extra)
        if kind not in ALLOWED_ZIP_EXTRA or size > len(extra) - 4:
            raise SmokeError("unrecognized ZIP entry metadata")
        extra = extra[size + 4:]


def check_entries(entries: list[zipfile.ZipInfo], snapshot: BinaryIO) -> None:
    if len(entries) != 2 or {item.orig_filename for item in entries} != {HELPER, RUNTIME}:
        raise SmokeError("archive must contain exactly the two expected root-level executable names")
    if not 0 < sum(item.file_size for item in entries) <= MAX_EXTRACTED_BYTES:
        raise SmokeError("extracted size exceeds its bound or is empty")
    if min(item.header_offset for item in entries) != 0:
        raise SmokeError("unexpected prefix before archive entries")

    for item in entries:
        unix_type = stat.S_IFMT(item.external_attr >> 16)
        if (item.filename != item.orig_filename or unix_type not in {0, stat.S_IFREG}
                or item.external_attr & 0x0418  # reparse point, DOS directory or volume label
                or item.compress_type not in {zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED}
                or item.file_size <= 0 or item.flag_bits & 1):
            raise SmokeError("archive entries must be unencrypted ordinary Windows executable files")
        check_zip_extra(item.extra)
        snapshot.seek(item.header_offset)
        signature, _, flags, method, *_, name_len, extra_len = LOCAL_ZIP_HEADER.unpack(
            snapshot.read(LOCAL_ZIP_HEADER.size)
        )
        local_name = snapshot.read(name_len)
        local_extra = snapshot.read(extra_len)
        if (signature != b"PK\x03\x04" or flags != item.flag_bits or method != item.compress_type
                or local_name != item.filename.encode("ascii") or len(local_extra) != extra_len):
            raise SmokeError("archive entry headers do not agree")
        check_zip_extra(local_extra)


def check_windows_exe(file: BinaryIO) -> None:
    file.seek(0)
    dos = file.read(64)
    if len(dos) == 64 and dos[:2] == b"MZ":
        pe_offset, = struct.unpack_from("<I", dos, 60)
        if 64 <= pe_offset <= 1024 * 1024:
            file.seek(pe_offset)
            header = file.read(26)
            if len(header) == 26 and header[:6] == b"PE\0\0\x64\x86":
                optional_size, flags, pe_kind = struct.unpack_from("<HHH", header, 20)
                if optional_size >= 2 and flags & 2 and not flags & 0x2000 and pe_kind == 0x20B:
                    return
    raise SmokeError("archive entry is not an x64 Windows executable")


@contextmanager
def verified_archive(archive: Path, expected: str):
    if not re.fullmatch(r"[0-9a-fA-F]{64}", expected):
        raise SmokeError("expected archive SHA-256 must be exactly 64 hexadecimal characters")
    try:
        fd = os.open(archive, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        # Hash a private snapshot so pathname replacement or in-place changes
        # to the input cannot swap bytes between verification and extraction.
        # This non-executable snapshot stays on Linux. Only verified members
        # are copied onto the separately verified Windows staging volume.
        with os.fdopen(fd, "rb") as source, tempfile.TemporaryFile(dir="/tmp") as snapshot:
            meta = os.fstat(source.fileno())
            if not stat.S_ISREG(meta.st_mode):
                raise SmokeError("archive must be a local regular file, not a link or special file")
            if not 0 < meta.st_size <= MAX_ARCHIVE_BYTES:
                raise SmokeError("archive size exceeds its bound or is empty")
            digest = hashlib.sha256()
            length = 0
            while chunk := source.read(CHUNK):
                length += len(chunk)
                if length > MAX_ARCHIVE_BYTES:
                    raise SmokeError("archive size exceeds its bound")
                snapshot.write(chunk)
                digest.update(chunk)
            if not hmac.compare_digest(digest.hexdigest(), expected.lower()):
                raise SmokeError("archive SHA-256 does not match the supplied digest")
            snapshot.seek(0)
            with zipfile.ZipFile(snapshot) as bundle:
                check_entries(bundle.infolist(), snapshot)
                yield bundle
    except (OSError, EOFError, ValueError, struct.error, zipfile.BadZipFile, NotImplementedError) as exc:
        raise SmokeError("could not read or stage the local QA archive") from exc


def stage_archive(bundle: zipfile.ZipFile, root: Path) -> tuple[Path, Path]:
    helper, runtime = root / HELPER, root / RUNTIME
    total = 0
    for path in (helper, runtime):
        item = bundle.getinfo(path.name)
        length = 0
        # Write only to fixed, exclusive names, never via extractall.
        with bundle.open(item) as member, path.open("x+b") as dest:
            while chunk := member.read(CHUNK):
                total += len(chunk)
                length += len(chunk)
                if total > MAX_EXTRACTED_BYTES or length > item.file_size:
                    raise SmokeError("extracted size exceeds its bound")
                dest.write(chunk)
            if length != item.file_size:
                raise SmokeError("archive member length does not match its header")
            check_windows_exe(dest)
        path.chmod(0o700)
    return helper, runtime


def extract_verified_archive(archive: Path, expected: str, root: Path) -> tuple[Path, Path]:
    with verified_archive(archive, expected) as bundle:
        return stage_archive(bundle, root)


@dataclass(frozen=True)
class Fixture:
    endpoint: str
    shown: str
    hidden: str
    nonce: str | None = None


def unique_json_fields(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise SmokeError("fixture readiness has duplicate fields")
        result[key] = value
    return result


def parse_fixture_line(raw: bytes) -> Fixture | None:
    marker = next((marker for marker in (READY, WRITE_READY) if marker in raw), None)
    if marker is None:
        return None
    test = WRITE_TEST if marker == WRITE_READY else FIXTURE_TEST
    raw = raw.removeprefix(f"test {test} ... ".encode("ascii"))
    if not raw.startswith(marker):
        raise SmokeError("unexpected fixture readiness prefix")
    try:
        record = json.loads(raw[len(marker):].decode("ascii"), object_pairs_hook=unique_json_fields)
    except (ValueError, RecursionError) as exc:
        raise SmokeError("fixture readiness is not valid JSON") from exc
    fields = {"endpoint", "shown", "hidden"}
    if marker == WRITE_READY:
        fields.add("nonce")
    if not isinstance(record, dict) or set(record) != fields:
        raise SmokeError("fixture readiness has unexpected fields")
    endpoint, shown, hidden = record["endpoint"], record["shown"], record["hidden"]
    if not (isinstance(endpoint, str) and endpoint.startswith(PIPE_PREFIX)
            and UUID.fullmatch(endpoint[len(PIPE_PREFIX):])
            and isinstance(shown, str) and UUID.fullmatch(shown)
            and isinstance(hidden, str) and UUID.fullmatch(hidden) and hidden != shown):
        raise SmokeError("fixture readiness did not contain the required named pipe and distinct UUIDs")
    nonce = record.get("nonce")
    if marker == WRITE_READY and not (isinstance(nonce, str) and UUID.fullmatch(nonce)):
        raise SmokeError("write fixture readiness requires a canonical nonce")
    return Fixture(endpoint, shown, hidden, nonce)


class FixtureOutput:
    def __init__(self, stream: BinaryIO):
        self.lines: queue.Queue[bytes | None | SmokeError] = queue.Queue()
        threading.Thread(target=self.read, args=(stream,), daemon=True).start()

    def read(self, stream: BinaryIO) -> None:
        total = 0
        try:
            while raw := stream.readline(MAX_FIXTURE_LINE + 3):
                total += len(raw)
                line = raw.removesuffix(b"\n").removesuffix(b"\r")
                if total > MAX_FIXTURE_OUTPUT or len(line) > MAX_FIXTURE_LINE:
                    raise SmokeError("Windows fixture exceeded its stdout output limit")
                if not raw.endswith(b"\n"):
                    raise SmokeError("Windows fixture emitted a partial stdout line")
                self.lines.put(line)
        except OSError:
            self.lines.put(SmokeError("could not read fixture stdout"))
        except SmokeError as error:
            self.lines.put(error)
        finally:
            self.lines.put(None)

    def line(self, deadline: float) -> bytes | None:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise SmokeError("Windows fixture timed out")
        try:
            line = self.lines.get(timeout=remaining)
        except queue.Empty as exc:
            raise SmokeError("Windows fixture timed out") from exc
        if isinstance(line, SmokeError):
            raise line
        return line


def fixture_environment(temp: Path, *, wsl: bool, workspace: Workspace | None) -> dict[str, str]:
    names = ("WSL_INTEROP", "WSL_DISTRO_NAME") if wsl else ("SYSTEMROOT", "WINDIR")
    env = {key: os.environ[key] for key in names if key in os.environ}
    env.update(TEMP=str(temp), TMP=str(temp))
    if wsl:
        env["WSLENV"] = "TEMP/wp:TMP/wp"
    if workspace is not None:
        env.update(workspace.fixture_environment(wsl=wsl))
    return env


def fixture_command(runtime: Path, *, trusted_writes: bool) -> list[str]:
    return [str(runtime), "--exact", WRITE_TEST if trusted_writes else FIXTURE_TEST,
            "--ignored", "--nocapture", "--test-threads=1"]


def run_fixture(command: list[str], root: Path, checks: Callable[[Fixture, str], None] | None, *,
                ready_timeout: float = 20, stop_timeout: float = 8, wsl: bool = True,
                workspace: Workspace | None = None, probe: str | None = None,
                staged: StagedPair | None = None) -> None:
    # Private probes are used only before runner upload; they must never be
    # mistaken for a successful controller-driven write.
    if probe not in {None, "empty", "ready-only", "extra"} or (checks is None) != (probe is not None):
        raise SmokeError("invalid fixture caller")
    if probe in {"ready-only", "extra"} and workspace is None:
        raise SmokeError("write probes require a private workspace")
    token = secrets.token_hex(32)
    digest = hashlib.sha256(token.encode("ascii")).digest()
    if staged is not None:
        staged.require_identity()
    if workspace is None:
        with tempfile.TemporaryDirectory(prefix="windows-temp-", dir=root) as raw:
            _exchange_fixture(command, root, fixture_environment(Path(raw), wsl=wsl, workspace=None),
                              token, digest, checks, ready_timeout, stop_timeout, False, probe)
    else:
        workspace.require_identity()
        _exchange_fixture(command, root, fixture_environment(workspace.path, wsl=wsl, workspace=workspace),
                          token, digest, checks, ready_timeout, stop_timeout, True, probe)


def _exchange_fixture(command, root, env, token, digest, checks, ready_timeout, stop_timeout,
                      trusted_writes, probe):
    try:
        process = subprocess.Popen(command, cwd=root, env=env, bufsize=0,
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL)
    except OSError as exc:
        raise SmokeError("could not launch Windows fixture via WSL interop") from exc
    try:
        output = FixtureOutput(process.stdout)
        deadline = time.monotonic() + ready_timeout
        blocked = False
        if probe == "empty":
            process.stdin.close()
        else:
            payload = digest + (b"!" if probe == "extra" else b"")
            if process.stdin.write(payload) != len(payload):
                raise SmokeError("incomplete fixture digest write")
            while (raw := output.line(deadline)) is not None:
                if WRITE_BLOCKED in raw:
                    if not trusted_writes or raw.removeprefix(WRITE_PREFIX) != WRITE_BLOCKED:
                        raise SmokeError("unexpected isolation marker")
                    blocked = True
                    break
                if WRITE_VERIFIED in raw or EXTRA_REJECTED in raw or b"test result: " in raw:
                    raise SmokeError("Windows fixture reported a result before readiness")
                info = parse_fixture_line(raw)
                if info is not None:
                    if (info.nonce is not None) != trusted_writes:
                        raise SmokeError("unexpected fixture readiness mode")
                    break
            else:
                raise SmokeError("Windows fixture exited before readiness")
            if checks is not None and not blocked:
                checks(info, token)
            process.stdin.close()  # EOF is the only stop signal the test accepts.
            deadline = time.monotonic() + stop_timeout
        summary = verified = rejected_extra = False
        expect_failure = probe is not None or blocked
        while (raw := output.line(deadline)) is not None:
            if parse_fixture_line(raw) is not None:
                raise SmokeError("Windows fixture emitted unexpected or duplicate readiness")
            if WRITE_VERIFIED in raw:
                if not trusted_writes or verified or summary or expect_failure or raw != WRITE_VERIFIED:
                    raise SmokeError("Windows fixture emitted unexpected write verification")
                verified = True
            if WRITE_BLOCKED in raw:
                raise SmokeError("Windows fixture repeated or misplaced isolation marker")
            if EXTRA_REJECTED in raw:
                if blocked or probe != "extra" or rejected_extra or summary or raw != EXTRA_REJECTED:
                    raise SmokeError("Windows fixture emitted unexpected extra input rejection")
                rejected_extra = True
            if b"test result: " in raw:
                if summary or not (FAILED if expect_failure else PASSED).fullmatch(raw):
                    raise SmokeError("Windows fixture did not report exactly one expected test result")
                summary = True
        status = process.wait(timeout=max(0, deadline - time.monotonic()))
        if (status != (101 if expect_failure else 0) or not summary
                or (trusted_writes and not expect_failure and not verified)
                or (probe == "extra" and not blocked and not rejected_extra)):
            raise SmokeError("Windows fixture did not complete the required checks")
        if blocked:
            raise WorkspaceError("the Windows fixture could not establish isolated profile placement")
    except subprocess.TimeoutExpired as exc:
        raise SmokeError("Windows fixture timed out") from exc
    except OSError as exc:
        raise SmokeError("could not exchange private stdio with the Windows fixture") from exc
    finally:
        try:
            process.stdin.close()
        except BrokenPipeError:
            pass
        try:
            # On errors, prefer EOF and the fixture's normal shutdown. Only
            # ever signal our own interop process; the fixture has its own deadline.
            process.wait(timeout=1)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)
        finally:
            process.stdout.close()


def linux_codex(value: str) -> Path:
    path = Path(value)
    try:
        if path.is_absolute():
            path = path.resolve(strict=True)
            if path.is_file() and os.access(path, os.X_OK):
                with path.open("rb") as file:
                    if file.read(4) == b"\x7fELF":
                        return path
    except OSError:
        pass
    raise SmokeError("--codex must name an absolute executable Linux Codex ELF binary")


def check_codex_fixture(codex: Path, helper: Path, fixture: Fixture, token: str, *,
                        wsl: bool, temp_parent: Path | None = None) -> None:
    try:
        edits = wsl_fixture_edits(fixture.hidden) if fixture.nonce is not None else None
        run_codex_checks(codex, helper, fixture.endpoint, fixture.shown, fixture.hidden, token,
                         wsl=wsl, _fixture_edits=edits, _fixture_nonce=fixture.nonce,
                         _temp_parent=temp_parent)
    except Exception as exc:
        # Do not let subprocess diagnostics, content, or auth material escape.
        raise SmokeError("isolated Codex MCP fixture checks failed") from exc


def accept_archive(bundle: zipfile.ZipFile, codex: Path, root: Path, workspace: Workspace | None = None) -> None:
    if workspace is not None:
        workspace.require_identity()
    helper, runtime = stage_archive(bundle, root)
    staged = StagedPair(workspace) if workspace is not None else None

    def checks(fixture: Fixture, token: str) -> None:
        if staged is not None:
            staged.require_identity()
        check_codex_fixture(codex, helper, fixture, token, wsl=True)

    run_fixture(fixture_command(runtime, trusted_writes=workspace is not None), root,
                checks, workspace=workspace, staged=staged)
    if staged is not None:
        staged.require_identity()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True, help="local GitHub QA ZIP (never downloaded)")
    parser.add_argument("--sha256", required=True, help="trusted SHA-256 of the entire artifact ZIP")
    parser.add_argument("--codex", required=True, help="absolute path to the native Linux Codex ELF binary")
    parser.add_argument("--temp-root", help="approved scratch parent (read default: /tmp); required on local NTFS for trusted writes")
    parser.add_argument("--trusted-writes", action="store_true", help="require the separate disposable write and recovery fixture")
    args = parser.parse_args()
    try:
        if sys.platform != "linux" or not any(
            marker in os.uname().release.lower() for marker in ("wsl2", "microsoft-standard")
        ):
            raise SmokeError("this acceptance must run in WSL2 with Windows executable interop")
        codex = linux_codex(args.codex)
        if args.trusted_writes:
            if not args.temp_root:
                raise WorkspaceError("--trusted-writes requires an explicit --temp-root on local NTFS")
            try:
                parent = validated_temp_root(args.temp_root)
            except SmokeError as exc:
                raise WorkspaceError(str(exc)) from exc
            with verified_archive(args.archive, args.sha256) as bundle, write_workspace(parent, wsl=True) as workspace:
                accept_archive(bundle, codex, workspace.path, workspace)
        else:
            parent = validated_temp_root(args.temp_root or "/tmp")
            with (verified_archive(args.archive, args.sha256) as bundle,
                  tempfile.TemporaryDirectory(prefix="keyboard-helper-wsl-qa-", dir=parent) as directory):
                root = Path(directory)
                if root.resolve(strict=True) != root or root.parent != parent:
                    raise SmokeError("temporary directory is outside the approved scratch parent")
                accept_archive(bundle, codex, root)
    except WorkspaceError as exc:
        print(f"WSL MCP ARTIFACT QA: BLOCKED: {exc}", file=sys.stderr)
        return 1
    except SmokeError as exc:
        print(f"WSL MCP ARTIFACT QA: FAIL: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("WSL MCP ARTIFACT QA: interrupted", file=sys.stderr)
        return 130
    except Exception:
        print("WSL MCP ARTIFACT QA: FAIL: could not complete disposable check", file=sys.stderr)
        return 1

    if args.trusted_writes:
        print("WSL MCP ARTIFACT QA: PASS (trusted write, replay, denial and rollback; no model turn)")
    else:
        print("WSL MCP ARTIFACT QA: PASS (permitted read, denied out-of-scope; no model turn)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
