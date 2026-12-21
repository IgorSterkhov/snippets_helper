"""Stage and prove the two QA binaries on the disposable hosted Windows runner."""

import os
from pathlib import Path
import shutil
import stat
import sys

from wsl_mcp_artifact_smoke import check_codex_fixture, fixture_command, run_fixture
from wsl_mcp_temp import PAIR_DIR, PAIR_FILES, StagedPair, Workspace, WorkspaceError, windows_directory, write_workspace


def checked_executable(path: Path) -> Path:
    info = path.lstat()
    if (not path.is_absolute() or path.resolve(strict=True) != path or not stat.S_ISREG(info.st_mode)
            or info.st_nlink != 1 or info.st_file_attributes & 0x400 or not 0 < info.st_size <= 200 * 1024**2):
        raise RuntimeError("Unexpected QA executable")
    return path


def main() -> None:
    if os.name != "nt" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted" or len(sys.argv) != 3:
        raise RuntimeError("Expected disposable Windows runner and two prepared binaries")
    parent = Path(os.environ["RUNNER_TEMP"])
    sources = [checked_executable(Path(value)) for value in sys.argv[1:]]
    codex = checked_executable(parent / "desktop-qa-codex/node_modules/@openai/codex/vendor/"
                                         "x86_64-pc-windows-msvc/bin/codex.exe")
    stage = windows_directory(parent, PAIR_DIR, "", wsl=False)
    staging = Workspace(stage, "")
    helper, runtime = (stage / name for name in PAIR_FILES)
    for source, dest in zip(sources, (helper, runtime), strict=True):
        staging.require_identity()
        with source.open("rb") as incoming, dest.open("xb") as output:
            shutil.copyfileobj(incoming, output, length=64 * 1024)
        checked_executable(dest)
    staged = StagedPair(staging)

    # Keep profiles and scratch files out of the artifact and retain only the
    # two exact names. Do not accept even a clean ready-only write exchange.
    with write_workspace(parent, wsl=False) as workspace:
        root = workspace.path

        def checks(info, token):
            staged.require_identity()
            workspace.require_identity()
            check_codex_fixture(codex, helper, info, token, wsl=False, temp_parent=root)

        read = fixture_command(runtime, trusted_writes=False)
        write = fixture_command(runtime, trusted_writes=True)
        run_fixture(read, root, None, wsl=False, probe="empty", staged=staged)
        run_fixture(read, root, checks, wsl=False, staged=staged)
        run_fixture(write, root, None, wsl=False, workspace=workspace, probe="empty", staged=staged)
        run_fixture(write, root, None, wsl=False, workspace=workspace, probe="ready-only", staged=staged)
        run_fixture(write, root, None, wsl=False, workspace=workspace, probe="extra", staged=staged)
        run_fixture(write, root, checks, wsl=False, workspace=workspace, staged=staged)
    staged.require_identity()
    if set(stage.iterdir()) != {helper, runtime}:
        raise RuntimeError("Unexpected staged fixture layout")
    print("PASS: staged read and trusted-write fixtures verified before upload.")


if __name__ == "__main__":
    try:
        main()
    except WorkspaceError:
        print("BLOCKED: staged WSL2 fixture isolation could not be established.", file=sys.stderr)
        sys.exit(1)
    except Exception:
        # Never publish process stdout, local paths, record contents, or auth.
        print("FAIL: could not verify the staged WSL2 read and trusted-write fixtures.", file=sys.stderr)
        sys.exit(1)
