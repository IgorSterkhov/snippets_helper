"""Stage and prove the two QA binaries on the disposable hosted Windows runner."""

from contextlib import suppress
import hashlib
import os
from pathlib import Path
import shutil
import stat
import sys

from wsl_mcp_artifact_smoke import check_codex_fixture, fixture_command, run_fixture
from wsl_mcp_temp import (
    PAIR_DIR, PAIR_FILES, DirectoryError, StagedPair, Workspace, WorkspaceError,
    windows_directory, write_workspace,
)

# @openai/codex@0.172.0-win32-x64, installed by windows-desktop-qa.yml.
# When updating the package, verify its codex.exe and update both pins together.
CODEX_SIZE = 416_707_888
CODEX_SHA256 = "3f42b12274b353ecb3ec555e6c8d0a43f6c6cb29c3a546179bc12dee4855deb6"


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


def checked_codex(parent: Path) -> Path:
    path = (parent / "desktop-qa-codex/node_modules/@openai/codex/vendor/"
            "x86_64-pc-windows-msvc/bin/codex.exe")
    if checked_regular_file(path).st_size != CODEX_SIZE:
        raise FileCheckError("file-size")
    with path.open("rb") as source:
        if hashlib.file_digest(source, "sha256").hexdigest() != CODEX_SHA256:
            raise RuntimeError("Unexpected QA Codex executable digest")
    return path


def report_failure(phase: str, error: Exception) -> None:
    # A broken diagnostic sink must not mask a probe or prevent cleanup.
    # Only local checkpoints and details from our own typed checks are used.
    with suppress(Exception):
        print(f"KH_WSL_PAIR_PHASE {phase}", file=sys.stderr)
        if type(error) in (FileCheckError, DirectoryError):
            detail = error.detail
            if type(detail) is str and detail in (
                "file-path-type", "file-link-count", "file-size", "directory-preflight",
                "directory-ancestors", "directory-create", "directory-verify", "directory-proof",
            ):
                print(f"KH_WSL_PAIR_DETAIL {detail}", file=sys.stderr)


def main() -> int:
    phase = "runner"
    probe_failure = None
    try:
        if os.name != "nt" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted" or len(sys.argv) != 3:
            raise RuntimeError("Expected disposable Windows runner and two prepared binaries")
        parent = Path(os.environ["RUNNER_TEMP"])
        phase = "source-bridge"
        bridge = checked_executable(Path(sys.argv[1]))
        phase = "source-test"
        test = checked_executable(Path(sys.argv[2]))
        phase = "source-codex"
        codex = checked_codex(parent)
        phase = "pair-protect"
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
            try:
                root = workspace.path

                def checks(info, token):
                    staged.require_identity()
                    workspace.require_identity()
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
