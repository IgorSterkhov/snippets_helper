"""Prove the two staged QA binaries run on Windows before uploading them."""

import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import uuid


def main():
    if os.name != "nt" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        raise RuntimeError("Expected disposable Windows runner")
    stage = Path(sys.argv[1]).resolve(strict=True)
    if stage != Path(os.environ["RUNNER_TEMP"]).resolve(strict=True) / "wsl2-fixture-pair":
        raise RuntimeError("Unexpected fixture directory")
    runtime = stage / "mcp-runtime-test.exe"
    helper = stage / "keyboard-helper-mcp.exe"
    if set(stage.iterdir()) != {runtime, helper}:
        raise RuntimeError("Unexpected fixture layout")
    cmd = [str(runtime), "--exact", "agent::ipc_tests::mcp_wsl_disposable_fixture",
           "--ignored", "--nocapture", "--test-threads=1"]
    def run(payload):
        return subprocess.run(cmd, cwd=stage, input=payload, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, timeout=25, check=False)
    rejected = run(b"")
    assert rejected.returncode != 0 and b"KH_WSL_FIXTURE " not in rejected.stdout
    ok = run(secrets.token_bytes(32))  # Fake per-run derived key; held only in memory.
    marker = re.findall(rb'KH_WSL_FIXTURE (\{[^\r\n]+\})', ok.stdout)
    assert ok.returncode == 0 and b"test result: ok. 1 passed; 0 failed;" in ok.stdout
    assert len(marker) == 1
    info = json.loads(marker[0])
    assert set(info) == {"endpoint", "shown", "hidden"} and info["shown"] != info["hidden"]
    pipe_prefix = "\\\\.\\pipe\\keyboard-helper-mcp-"
    assert info["endpoint"].startswith(pipe_prefix)
    for value in (info["shown"], info["hidden"], info["endpoint"][len(pipe_prefix):]):
        assert str(uuid.UUID(value)) == value
    print("PASS: staged test refuses empty input and serves a fresh disposable Windows pipe.")


if __name__ == "__main__":
    main()
