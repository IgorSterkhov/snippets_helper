"""Build the standalone, native MCP sidecar that Tauri will bundle."""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
APP = ROOT / "src-tauri"
NAME = "keyboard-helper-mcp"


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--target", help="Rust target triple; default: rustc host")
    p.add_argument("--release", action="store_true")
    p.add_argument("--test", action="store_true", help="also run the bridge tests (native host)")
    args = p.parse_args()
    target = args.target
    if target is None:
        version = subprocess.check_output(["rustc", "-vV"], text=True)
        target = next(line[6:] for line in version.splitlines() if line.startswith("host: "))
    if not re.fullmatch(r"[a-zA-Z0-9_]+(?:-[a-zA-Z0-9_]+){2,4}", target):
        p.error("expected a Rust target triple")
    # Tauri stages an external binary named keyboard-helper-mcp in its build
    # tree. Cargo's own per-package directory must not occupy that same path.
    cache = Path(os.environ.get("CARGO_TARGET_DIR") or APP / "target").resolve() / "mcp-bridge-target"
    profile = "release" if args.release else "debug"
    suffix = ".exe" if "-windows-" in target else ""
    flags = ["--locked", "--manifest-path", str(ROOT / "mcp-bridge/Cargo.toml"),
             "--target", target, "--target-dir", str(cache), *(["--release"] if args.release else [])]
    if args.test:
        subprocess.run(["cargo", "test", *flags], check=True)
    subprocess.run(["cargo", "build", "--bin", NAME, *flags], check=True)
    binary = cache / target / profile / (NAME + suffix)
    if not binary.is_file() or not binary.stat().st_size:
        raise SystemExit("Cargo did not produce the MCP executable for the requested target")
    out = APP / "binaries"
    out.mkdir(exist_ok=True)
    if out.is_symlink() or out.resolve() != out:
        raise SystemExit("Refusing a redirected sidecar directory")
    dest = out / (NAME + "-" + target + suffix)
    if dest.is_symlink() or (dest.exists() and not dest.is_file()):
        raise SystemExit("Refusing a non-regular sidecar destination")
    # Stage a complete executable, never a half-copied sidecar or cached voice stub.
    with tempfile.NamedTemporaryFile(dir=out, delete=False) as f:
        tmp = Path(f.name)
    try:
        shutil.copy2(binary, tmp)
        os.replace(tmp, dest)
    finally:
        tmp.unlink(missing_ok=True)
    print(f"Staged {dest.name} ({dest.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
