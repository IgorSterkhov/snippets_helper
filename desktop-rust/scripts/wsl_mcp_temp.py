"""Disposable Windows directory provisioner shared by both QA controllers."""

from __future__ import annotations

import base64
from contextlib import contextmanager
from dataclasses import dataclass, field
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess


class WorkspaceError(RuntimeError):
    pass


class DirectoryError(WorkspaceError):
    def __init__(self, detail: str):
        super().__init__("could not verify a private directory on fixed local NTFS")
        self.detail = detail


DIRECTORY_FAILURES = {
    b"KH_WSL_DIRECTORY_PREFLIGHT": "directory-preflight",
    b"KH_WSL_DIRECTORY_PATH": "directory-path",
    b"KH_WSL_DIRECTORY_VOLUME": "directory-volume",
    b"KH_WSL_DIRECTORY_CIM": "directory-cim",
    b"KH_WSL_DIRECTORY_ATTRIBUTES": "directory-attributes",
    b"KH_WSL_DIRECTORY_ACL_READ": "directory-acl-read",
    b"KH_WSL_DIRECTORY_OWNER": "directory-owner",
    b"KH_WSL_DIRECTORY_DACL_ACE": "directory-dacl-ace",
    b"KH_WSL_DIRECTORY_UNSAFE_GRANT": "directory-unsafe-grant",
    b"KH_WSL_DIRECTORY_CREATE": "directory-create",
    b"KH_WSL_DIRECTORY_VERIFY": "directory-verify",
    b"KH_WSL_DIRECTORY_PROOF": "directory-proof",
}


ROOT_PROOF = ".kh-wsl-qa-root"
PAIR_DIR = "wsl2-fixture-pair"
PAIR_FILES = ("keyboard-helper-mcp.exe", "mcp-runtime-test.exe")
WINDOWS_POWERSHELL = r"System32\WindowsPowerShell\v1.0\powershell.exe"


def wsl_path(flag: str, value: str) -> str:
    output = subprocess.run(["/usr/bin/wslpath", flag, value], cwd="/tmp",
                            env={}, capture_output=True, timeout=5, check=False)
    if output.returncode != 0:
        raise WorkspaceError("could not translate the Windows QA path")
    return output.stdout.decode("utf-8").removesuffix("\n")


def plain_directory(path: Path) -> bool:
    attrs = path.lstat()
    return (path.resolve(strict=True) == path and stat.S_ISDIR(attrs.st_mode)
            and not getattr(attrs, "st_file_attributes", 0) & 0x400)


def windows_directory(parent: Path, name: str, challenge: str, *, wsl: bool) -> Path:
    if not parent.is_absolute():
        raise DirectoryError("directory-path")
    try:
        if not plain_directory(parent):
            raise DirectoryError("directory-attributes")
    except OSError:
        raise DirectoryError("directory-attributes") from None
    if (name, challenge) != (PAIR_DIR, "") and not (
        re.fullmatch(r"[a-f0-9]{32}", challenge) and name == f"kh-wsl-qa-{challenge}"
    ):
        raise WorkspaceError("unexpected QA directory identity")
    path = parent / name
    if os.path.lexists(path):
        raise WorkspaceError("refusing an existing QA directory")
    env = {"KH_WSL_QA_PARENT": str(parent), "KH_WSL_QA_DIRNAME": name, "KH_WSL_QA_ROOT_ID": challenge}
    if wsl:
        translated = wsl_path("-w", str(parent))
        if (not re.fullmatch(r"[A-Za-z]:\\[^\r\n]+", translated)
                or wsl_path("-u", translated) != str(parent)):
            raise WorkspaceError("QA parent is not a round-trip local Windows drive path")
        # Use the system binary, never a Windows program in PATH or the archive.
        executable = Path(wsl_path("-u", "C:\\Windows\\" + WINDOWS_POWERSHELL))
        for key in ("WSL_INTEROP", "WSL_DISTRO_NAME"):
            if key in os.environ:
                env[key] = os.environ[key]
        env["WSLENV"] = "KH_WSL_QA_PARENT/wp:KH_WSL_QA_DIRNAME/w:KH_WSL_QA_ROOT_ID/w"
    else:
        system = Path(os.environ["SystemRoot"])
        executable = system / WINDOWS_POWERSHELL
        env.update(SystemRoot=str(system), WINDIR=str(system))
    if not executable.is_absolute() or executable.resolve(strict=True) != executable or not executable.is_file():
        raise WorkspaceError("the trusted Windows PowerShell executable is not available")
    script = Path(__file__).with_suffix(".ps1").read_text(encoding="utf-8")
    encoded = base64.b64encode(script.encode("utf-16le")).decode("ascii")
    # Do not let PowerShell search an untrusted cwd or load profile scripts.
    result = subprocess.run([str(executable), "-NoLogo", "-NoProfile", "-NonInteractive",
                             "-EncodedCommand", encoded], cwd="/tmp" if wsl else executable.parent,
                            env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=20,
                            check=False)
    if result.returncode != 0 and result.stdout.endswith(b"\n"):
        # A failed child can supply only a complete exact fixed record, never
        # its output, and only from stdout.
        marker = result.stdout[:-1].removesuffix(b"\r")
        if marker in DIRECTORY_FAILURES:
            raise DirectoryError(DIRECTORY_FAILURES[marker])
    if (result.returncode != 0 or result.stdout.strip() != b"KH_WSL_PRIVATE_DIRECTORY_READY"
            or not plain_directory(path)):
        raise WorkspaceError("could not verify a private directory on fixed local NTFS")
    return path


@dataclass(frozen=True)
class Workspace:
    path: Path
    challenge: str
    _identity: os.stat_result = field(init=False, repr=False)

    def __post_init__(self) -> None:
        object.__setattr__(self, "_identity", self.path.lstat())
        self.require_identity()

    def require_identity(self) -> None:
        # The Windows namespace policy prevents other principals replacing
        # the name. Also reject accidental loss/change of the checked root
        # before staging or launching, not just at cleanup.
        try:
            if plain_directory(self.path) and os.path.samestat(self._identity, self.path.lstat()):
                return
        except (OSError, RuntimeError) as exc:
            raise WorkspaceError("QA directory identity could not be rechecked") from exc
        raise WorkspaceError("QA directory identity changed; left it untouched")

    def fixture_environment(self, *, wsl: bool) -> dict[str, str]:
        path = str(self.path)
        result = {"TEMP": path, "TMP": path, "KH_WSL_QA_ROOT": path,
                  "KH_WSL_QA_ROOT_ID": self.challenge}
        if wsl:
            result.update(WSLENV="TEMP/wp:TMP/wp:KH_WSL_QA_ROOT/wp:KH_WSL_QA_ROOT_ID/w")
        return result


@dataclass(frozen=True)
class StagedPair:
    workspace: Workspace
    _images: tuple[os.stat_result, ...] = field(init=False, repr=False)

    def __post_init__(self) -> None:
        object.__setattr__(self, "_images", self._inspect_images())

    def _inspect_images(self) -> tuple[os.stat_result, ...]:
        self.workspace.require_identity()
        try:
            images = tuple((self.workspace.path / name).lstat() for name in PAIR_FILES)
        except OSError as exc:
            raise WorkspaceError("QA executable identity could not be rechecked") from exc
        if any(not (img.st_ino and ordinary_file(img)) for img in images):
            raise WorkspaceError("unexpected QA executable type or identity")
        return images

    def require_identity(self) -> None:
        for expected, current in zip(self._images, self._inspect_images(), strict=True):
            if (not os.path.samestat(expected, current) or current.st_size != expected.st_size
                    or current.st_mtime_ns != expected.st_mtime_ns):
                raise WorkspaceError("staged QA executable identity changed")


@contextmanager
def write_workspace(parent: Path, *, wsl: bool):
    challenge = secrets.token_hex(16)
    try:
        path = windows_directory(parent, f"kh-wsl-qa-{challenge}", challenge, wsl=wsl)
        proof = path / ROOT_PROOF
        meta = proof.lstat()
        if (not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1 or meta.st_size != 32
                or getattr(meta, "st_file_attributes", 0) & 0x400):
            raise WorkspaceError("unexpected QA root proof file")
        with proof.open("rb") as file:
            if file.read(33) != challenge.encode("ascii"):
                raise WorkspaceError("translated QA root did not match Windows directory identity")
        workspace = Workspace(path, challenge)
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        raise WorkspaceError("could not establish a verified Windows QA workspace") from exc
    try:
        yield workspace
    finally:
        workspace.require_identity()
        # Never recurse into an unknown directory or delete unexpected names.
        entries = set(path.iterdir())
        expected = {proof, *(path / name for name in PAIR_FILES)}
        if not entries <= expected or any(not ordinary_file(item.lstat()) for item in entries):
            raise WorkspaceError("QA root has unexpected files; left it untouched")
        for item in entries:
            item.unlink()
        path.rmdir()


def ordinary_file(meta: os.stat_result) -> bool:
    return (stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1
            and not getattr(meta, "st_file_attributes", 0) & 0x400)
