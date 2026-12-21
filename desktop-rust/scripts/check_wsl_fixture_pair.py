"""Stage and prove the two QA binaries on the disposable hosted Windows runner."""

from contextlib import suppress
import ctypes
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import sys

from wsl_mcp_artifact_smoke import check_codex_fixture, fixture_command, run_fixture
from wsl_mcp_temp import (
    DIRECTORY_FAILURES, PAIR_DIR, PAIR_FILES, DirectoryError, StagedPair, Workspace, WorkspaceError,
    windows_directory, write_workspace,
)
from windows_mcp_write_profile import exact_path

# @openai/codex@0.172.0-win32-x64, installed by windows-desktop-qa.yml.
# When updating the package, verify its codex.exe and update both pins together.
CODEX_SIZE = 416_707_888
CODEX_SHA256 = "3f42b12274b353ecb3ec555e6c8d0a43f6c6cb29c3a546179bc12dee4855deb6"
QA_REF = "refs/heads/qa/windows-desktop-smoke"
CSIDL_LOCAL_APPDATA = 28
CSIDL_PROFILE = 40
DOS_DEVICE = re.compile(r"(?:CON(?:IN\$|OUT\$)?|PRN|AUX|NUL|COM[0-9¹²³]|LPT[0-9¹²³])", re.IGNORECASE)


class FileCheckError(RuntimeError):
    def __init__(self, detail: str):
        super().__init__("Unexpected QA executable")
        self.detail = detail


def checked_regular_file(path: Path) -> os.stat_result:
    try:
        info = path.lstat()
        regular = path.is_absolute() and path.resolve(strict=True) == path and stat.S_ISREG(info.st_mode)
    except (OSError, RuntimeError) as exc:
        raise FileCheckError("file-path-type") from exc
    if not regular:
        raise FileCheckError("file-path-type")
    if info.st_nlink != 1:
        raise FileCheckError("file-link-count")
    if info.st_file_attributes & 0x400:
        raise FileCheckError("file-path-type")
    return info


def checked_executable(path: Path) -> Path:
    info = checked_regular_file(path)
    if not 0 < info.st_size <= 200 * 1024**2:
        raise FileCheckError("file-size")
    return path


def check_codex_stream(source, output=None) -> None:
    digest = hashlib.sha256()
    remaining = CODEX_SIZE
    while remaining:
        chunk = source.read(min(remaining, 64 * 1024))
        if not chunk:
            raise FileCheckError("file-size")
        remaining -= len(chunk)
        digest.update(chunk)
        if output is not None:
            output.write(chunk)
    if source.read(1):
        raise FileCheckError("file-size")
    if digest.hexdigest() != CODEX_SHA256:
        raise RuntimeError("Unexpected QA Codex executable digest")


def same_codex_image(before: os.stat_result, after: os.stat_result) -> bool:
    return (bool(before.st_ino) and os.path.samestat(before, after)
            and before.st_size == after.st_size and before.st_mtime_ns == after.st_mtime_ns)


def check_codex_handle(source, expected: os.stat_result) -> None:
    opened = os.fstat(source.fileno())
    if not stat.S_ISREG(opened.st_mode):
        raise FileCheckError("file-path-type")
    if opened.st_nlink != 1:
        raise FileCheckError("file-link-count")
    if opened.st_size != CODEX_SIZE:
        raise FileCheckError("file-size")
    if not same_codex_image(expected, opened):
        raise RuntimeError("Opened QA Codex image does not match the inspected file")


def checked_codex(parent: Path) -> tuple[Path, os.stat_result]:
    path = (parent / "desktop-qa-codex/node_modules/@openai/codex/vendor/"
            "x86_64-pc-windows-msvc/bin/codex.exe")
    image = checked_regular_file(path)
    if image.st_size != CODEX_SIZE:
        raise FileCheckError("file-size")
    with path.open("rb", buffering=0) as source:
        check_codex_handle(source, image)
        check_codex_stream(source)
    if not same_codex_image(image, checked_regular_file(path)):
        raise RuntimeError("QA Codex source changed during inspection")
    return path, image


def raw_windows_directory(raw: str | None) -> str:
    # pathlib would otherwise erase forward slashes, empty components, and
    # literal "." components before the component-by-component inspection.
    if not raw or not re.match(r"[A-Za-z]:\\", raw):
        raise DirectoryError("directory-path")
    for part in raw[3:].split("\\"):
        if (not re.fullmatch(r'[^<>:"/|?*\x00-\x1f]+', part) or part != part.strip()
                or part.endswith(".") or DOS_DEVICE.fullmatch(part.partition(".")[0].rstrip())):
            raise DirectoryError("directory-path")
    return raw


def existing_windows_directory(raw: str) -> Path:
    try:
        return exact_path(raw, directory=True)
    except (OSError, RuntimeError, ValueError):
        raise DirectoryError("directory-attributes") from None


def known_folder(code: int) -> str:
    # SHGetFolderPathW resolves these Known Folders for the current token;
    # zero flags select the current path, without CSIDL_FLAG_CREATE.
    buf = ctypes.create_unicode_buffer(32768)
    if ctypes.windll.shell32.SHGetFolderPathW(None, code, None, 0, buf) != 0:
        raise DirectoryError("directory-path")
    return buf.value


def profile_temp() -> Path:
    profile = raw_windows_directory(os.environ.get("USERPROFILE"))
    local = raw_windows_directory(os.environ.get("LOCALAPPDATA"))
    try:
        actual_profile = known_folder(CSIDL_PROFILE)
        actual_local = known_folder(CSIDL_LOCAL_APPDATA)
    except (AttributeError, OSError, ValueError):
        raise DirectoryError("directory-path") from None
    if actual_profile != profile or actual_local != local or local != profile + r"\AppData\Local":
        raise DirectoryError("directory-path")
    # The uploader expands ~/AppData/Local/Temp using USERPROFILE on Windows.
    # Look up only that existing canonical directory; never create or fall back.
    return existing_windows_directory(local + r"\Temp")


def report_failure(phase: str, error: Exception) -> None:
    # A broken diagnostic sink must not mask a probe or prevent cleanup.
    # Only local checkpoints and details from our own typed checks are used.
    with suppress(Exception):
        print(f"KH_WSL_PAIR_PHASE {phase}", file=sys.stderr)
        if type(error) in (FileCheckError, DirectoryError):
            detail = error.detail
            if type(detail) is str and (
                detail in ("file-path-type", "file-link-count", "file-size")
                or detail in DIRECTORY_FAILURES.values()
            ):
                print(f"KH_WSL_PAIR_DETAIL {detail}", file=sys.stderr)


def main() -> int:
    phase = "runner"
    probe_failure = None
    try:
        if (os.name != "nt" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted"
                or os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("GITHUB_EVENT_NAME") != "push"
                or os.environ.get("GITHUB_REF") != QA_REF or len(sys.argv) != 3):
            raise RuntimeError("Expected disposable Windows runner and two prepared binaries")
        runner_temp = existing_windows_directory(raw_windows_directory(os.environ.get("RUNNER_TEMP")))
        phase = "source-bridge"
        bridge = checked_executable(Path(sys.argv[1]))
        phase = "source-test"
        test = checked_executable(Path(sys.argv[2]))
        phase = "source-codex"
        codex_source, source_image = checked_codex(runner_temp)
        phase = "pair-protect"
        parent = profile_temp()
        if parent == runner_temp:
            raise DirectoryError("directory-path")
        stage = windows_directory(parent, PAIR_DIR, "", wsl=False)
        staging = Workspace(stage, "")
        phase = "pair-stage"
        helper, runtime = (stage / name for name in PAIR_FILES)
        for source, dest in zip((bridge, test), (helper, runtime), strict=True):
            staging.require_identity()
            with source.open("rb") as incoming, dest.open("xb") as output:
                shutil.copyfileobj(incoming, output, length=64 * 1024)
            checked_executable(dest)
        staged = StagedPair(staging)

        # Keep profiles and scratch files out of the artifact and retain only the
        # two exact names. Do not accept even a clean ready-only write exchange.
        phase = "workspace-protect"
        with write_workspace(parent, wsl=False) as workspace:
            codex = workspace.path / "codex.exe"
            created = delivered = None
            try:
                root = workspace.path
                phase = "source-codex"
                workspace.require_identity()
                if not same_codex_image(source_image, checked_regular_file(codex_source)):
                    raise RuntimeError("QA Codex source changed before delivery")
                # RUNNER_TEMP is not the trusted staging namespace. Exclusively
                # create the client with the workspace ACL and pin both the
                # copied stream and the closed, delivered executable.
                with codex_source.open("rb", buffering=0) as source:
                    check_codex_handle(source, source_image)
                    with codex.open("xb") as output:
                        created = os.fstat(output.fileno())
                        if not created.st_ino:
                            raise WorkspaceError("QA Codex copy identity is unavailable")
                        check_codex_stream(source, output)
                if not same_codex_image(source_image, checked_regular_file(codex_source)):
                    raise RuntimeError("QA Codex source changed during delivery")
                image = checked_regular_file(codex)
                if not os.path.samestat(created, image):
                    raise WorkspaceError("QA Codex copy identity changed")
                with codex.open("rb", buffering=0) as source:
                    check_codex_handle(source, image)
                    check_codex_stream(source)
                if not same_codex_image(image, checked_regular_file(codex)):
                    raise WorkspaceError("QA Codex copy changed during verification")
                delivered = image

                def checks(info, token):
                    staged.require_identity()
                    workspace.require_identity()
                    if not same_codex_image(delivered, checked_regular_file(codex)):
                        raise WorkspaceError("QA Codex copy changed before probe")
                    check_codex_fixture(codex, helper, info, token, wsl=False, temp_parent=root)

                phase = "read-empty"
                read = fixture_command(runtime, trusted_writes=False)
                write = fixture_command(runtime, trusted_writes=True)
                run_fixture(read, root, None, wsl=False, probe="empty", staged=staged)
                phase = "read-check"
                run_fixture(read, root, checks, wsl=False, staged=staged)
                phase = "write-empty"
                run_fixture(write, root, None, wsl=False, workspace=workspace, probe="empty", staged=staged)
                phase = "write-ready-only"
                run_fixture(write, root, None, wsl=False, workspace=workspace, probe="ready-only", staged=staged)
                phase = "write-extra"
                run_fixture(write, root, None, wsl=False, workspace=workspace, probe="extra", staged=staged)
                phase = "write-check"
                run_fixture(write, root, checks, wsl=False, workspace=workspace, staged=staged)
            except Exception as exc:
                probe_failure = exc
                report_failure(phase, exc)
                raise
            finally:
                phase = "workspace-cleanup"
                if created is not None:
                    # Delete only the file this controller created, never an
                    # unknown replacement and never an arbitrary workspace entry.
                    workspace.require_identity()
                    current = checked_regular_file(codex)
                    if (not created.st_ino or not os.path.samestat(created, current)
                            or (delivered is not None and not same_codex_image(delivered, current))):
                        raise WorkspaceError("QA Codex copy changed; left it untouched")
                    codex.unlink()

        phase = "pair-final"
        staged.require_identity()
        if set(stage.iterdir()) != {helper, runtime}:
            raise RuntimeError("Unexpected staged fixture layout")
        print("PASS: staged read and trusted-write fixtures verified before upload.")
        return 0
    except Exception as exc:
        if exc is not probe_failure:
            report_failure(phase, exc)
        with suppress(Exception):
            if issubclass(type(exc), WorkspaceError):
                print("BLOCKED: staged WSL2 fixture isolation could not be established.", file=sys.stderr)
            else:
                print("FAIL: could not verify the staged WSL2 read and trusted-write fixtures.", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
