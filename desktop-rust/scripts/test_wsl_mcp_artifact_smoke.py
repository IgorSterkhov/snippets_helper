"""Linux contract tests without Windows processes, a desktop install, or a Codex account."""

from contextlib import nullcontext, redirect_stderr, redirect_stdout
import hashlib
import io
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import sys
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import zipfile

import check_wsl_fixture_pair as pair
import mcp_codex_smoke
import wsl_mcp_artifact_smoke as driver
import wsl_mcp_temp
from wsl_mcp_temp import Workspace


HELPER = "keyboard-helper-mcp.exe"
RUNTIME = "mcp-runtime-test.exe"
TEST = "agent::ipc_tests::mcp_wsl_disposable_fixture"
PIPE = r"\\.\pipe\keyboard-helper-mcp-14d9610e-5ee5-4999-b8c4-f1ab81577cef"
SHOWN = "5da57841-0ca2-4fea-bbf0-8929dd9b1318"
HIDDEN = "7f74ddfa-e27a-4c37-aad4-d6a16390bae7"
NONCE = "f7445259-1a44-41a6-a0bc-2690937395bd"
RECORD = {"endpoint": PIPE, "shown": SHOWN, "hidden": HIDDEN}
SUMMARY = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.28s"


def exe(marker):
    header = bytearray(90)
    header[:2] = b"MZ"
    struct.pack_into("<I4x", header, 0x3C, 64)
    struct.pack_into("<4sHHIIIHHH", header, 64, b"PE\0\0", 0x8664, 1, 0, 0, 0, 2, 2, 0x020B)
    return bytes(header) + marker


def member(name, mode=stat.S_IFREG | 0o644, dos=0, extra=b""):
    entry = zipfile.ZipInfo(name)
    entry.create_system = 3
    entry.external_attr = (mode << 16) | dos
    entry.extra = extra
    entry.compress_type = zipfile.ZIP_DEFLATED
    return entry


@unittest.skipUnless(sys.platform == "linux", "the WSL acceptance controller uses Linux pipes")
class DriverTests(unittest.TestCase):
    def setUp(self):
        self.driver = driver
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.output = self.root / "output"
        self.output.mkdir()

    def write_archive(self, members=None):
        path = self.root / "test.zip"
        if members is None:
            members = [(member(HELPER), exe(b"helper")), (member(RUNTIME), exe(b"runtime"))]
        with zipfile.ZipFile(path, "w") as z:
            for entry, data in members:
                z.writestr(entry, data)
        return path, hashlib.sha256(path.read_bytes()).hexdigest()

    def test_extracts_only_the_two_authenticated_regular_executables(self):
        helper, runtime = self.driver.extract_verified_archive(*self.write_archive(), self.output)
        self.assertEqual((helper.name, runtime.name), (HELPER, RUNTIME))
        self.assertEqual(helper.read_bytes(), exe(b"helper"))
        self.assertEqual(runtime.read_bytes(), exe(b"runtime"))
        self.assertTrue(os.access(runtime, os.X_OK))
        self.assertEqual(set(self.output.iterdir()), {helper, runtime})

    def test_wrong_digest_leaves_nothing_extracted(self):
        archive, digest = self.write_archive()
        digest = ("1" if digest[0] == "0" else "0") + digest[1:]
        with self.assertRaisesRegex(self.driver.SmokeError, "SHA-256"):
            self.driver.extract_verified_archive(archive, digest, self.output)
        self.assertEqual(list(self.output.iterdir()), [])

    def test_wrong_name_extra_file_and_link_aliases_are_rejected(self):
        for entry in (
            member("nested/" + HELPER),
            member("..\\" + HELPER),
            member(HELPER.upper()),
            member(HELPER + ":other"),
            member(HELPER, mode=stat.S_IFLNK | 0o777),
            member(HELPER, mode=0, dos=0x400),
            member(HELPER, extra=b"up\x04\x00fake"),
        ):
            with self.subTest(name=entry.filename, metadata=entry.external_attr):
                archive = self.write_archive([(entry, exe(b"helper")), (member(RUNTIME), exe(b"runtime"))])
                with self.assertRaises(self.driver.SmokeError):
                    self.driver.extract_verified_archive(*archive, self.output)
                self.assertEqual(list(self.output.iterdir()), [])
        archive = self.write_archive([(member(HELPER), exe(b"helper")),
                                      (member(RUNTIME), exe(b"runtime")),
                                      (member("third.exe"), exe(b"third"))])
        with self.assertRaises(self.driver.SmokeError):
            self.driver.extract_verified_archive(*archive, self.output)

    def test_bad_trusted_write_archives_never_launch_windows_provisioning(self):
        invalid_digest = (self.write_archive()[0], "0" * 64)
        extra_entry = self.write_archive([(member(HELPER), exe(b"helper")),
                                          (member(RUNTIME), exe(b"runtime")),
                                          (member("third.exe"), exe(b"third"))])
        for archive, digest in (invalid_digest, extra_entry):
            args = ["qa", "--archive", str(archive), "--sha256", digest, "--codex", "/codex",
                    "--trusted-writes", "--temp-root", str(self.output)]
            with (self.subTest(digest=digest), patch.object(sys, "argv", args),
                  patch.object(os, "uname", return_value=SimpleNamespace(release="test-wsl2")),
                  patch.object(self.driver, "linux_codex", return_value=Path("/codex")),
                  patch.object(self.driver, "write_workspace") as windows, patch.object(sys, "stderr")):
                self.assertEqual(self.driver.main(), 1)
                windows.assert_not_called()

    def test_neither_large_archive_nor_large_uncompressed_payload_can_stage(self):
        archive = self.write_archive([(member(HELPER), exe(b"X" * 2000)),
                                      (member(RUNTIME), exe(b"X" * 2000))])
        with patch.object(self.driver, "MAX_ARCHIVE_BYTES", 64):
            with self.assertRaisesRegex(self.driver.SmokeError, "archive size"):
                self.driver.extract_verified_archive(*archive, self.output)
        with patch.object(self.driver, "MAX_EXTRACTED_BYTES", 3000):
            with self.assertRaisesRegex(self.driver.SmokeError, "extracted size"):
                self.driver.extract_verified_archive(*archive, self.output)
        self.assertEqual(list(self.output.iterdir()), [])

    def test_non_windows_payloads_cannot_masquerade_as_an_exe(self):
        archive = self.write_archive([(member(HELPER), b"#!/bin/sh\n"),
                                      (member(RUNTIME), exe(b"runtime"))])
        with self.assertRaisesRegex(self.driver.SmokeError, "Windows executable"):
            self.driver.extract_verified_archive(*archive, self.output)

    def test_temp_root_must_be_explicit_absolute_existing_and_not_an_alias(self):
        alias = self.root / "alias"
        alias.symlink_to(self.output, target_is_directory=True)
        for value in (".", "/", str(alias), str(self.root / "missing")):
            with self.subTest(value=value):
                with self.assertRaises(self.driver.SmokeError):
                    self.driver.validated_temp_root(value)
        self.assertEqual(self.driver.validated_temp_root(str(self.output)), self.output)

    def test_finds_libtest_prefixed_frame_and_checks_endpoint_and_both_record_ids(self):
        prefix = f"test {TEST} ... KH_WSL_FIXTURE "
        result = self.driver.parse_fixture_line((prefix + json.dumps(RECORD)).encode())
        self.assertEqual((result.endpoint, result.shown, result.hidden), (PIPE, SHOWN, HIDDEN))
        for record in (
            dict(RECORD, endpoint=PIPE.replace(r"\\.", r"\\remote")),
            dict(RECORD, endpoint=PIPE.replace("14d", "14D")),
            dict(RECORD, shown="{" + SHOWN + "}"),
            dict(RECORD, hidden=SHOWN),
            dict(RECORD, hidden=None),
            dict(RECORD, token="never display this"),
        ):
            with self.subTest(record=record), self.assertRaises(self.driver.SmokeError):
                self.driver.parse_fixture_line((prefix + json.dumps(record)).encode())
        duplicated = json.dumps(RECORD)[:-1] + ', "shown": "' + SHOWN + '"}'
        with self.assertRaises(self.driver.SmokeError):
            self.driver.parse_fixture_line((prefix + duplicated).encode())

    def run_fixture(self, code, checks, **timeouts):
        with patch.dict(os.environ, {"WSLENV": "USER_AUTH/w", "USER_AUTH": "ambient test"}):
            self.driver.run_fixture([sys.executable, "-c", code], self.output, checks, **timeouts)

    def test_only_binary_digest_is_written_and_eof_waits_for_reads(self):
        script = f"""
import hashlib, json, os, select, sys
assert 'KEYBOARD_HELPER_MCP_TOKEN' not in os.environ
assert 'USER_AUTH' not in os.environ
assert os.environ['WSLENV'] == 'TEMP/wp:TMP/wp'
first = sys.stdin.buffer.read(32).hex()
assert len(first) == 64
assert not select.select([sys.stdin.buffer], [], [], 0.05)[0]
with open('derived', 'x') as f:
    f.write(first)
print('test {TEST} ... KH_WSL_FIXTURE ' + {json.dumps(RECORD)!r}, flush=True)
assert sys.stdin.buffer.read() == b''
assert os.path.isfile('reads-finished')
print('ok')
print({SUMMARY!r})
"""

        def checks(info, token):
            self.assertEqual((info.endpoint, info.hidden), (PIPE, HIDDEN))
            self.assertRegex(token, r"^[a-f0-9]{64}$")
            self.assertEqual((self.output / "derived").read_text(),
                             hashlib.sha256(token.encode("ascii")).hexdigest())
            (self.output / "reads-finished").touch()

        self.run_fixture(script, checks)

    def test_zero_tests_wrong_exit_and_duplicate_readiness_do_not_pass(self):
        frame = "KH_WSL_FIXTURE " + json.dumps(RECORD)
        for end in (f"print({SUMMARY.replace('1 passed', '0 passed')!r})",
                    f"print({SUMMARY!r}); sys.exit(1)",
                    f"print({frame!r}); print({SUMMARY!r})"):
            with self.subTest(end=end), self.assertRaises(self.driver.SmokeError):
                self.run_fixture(f"import sys\nsys.stdin.buffer.read(32)\nprint({frame!r}, flush=True)\n"
                                 f"sys.stdin.buffer.read()\n{end}", lambda *_: None)

    def test_write_fixture_has_a_separate_strict_four_field_frame(self):
        record = dict(RECORD, nonce=NONCE)
        frame = "test agent::ipc_tests::mcp_wsl_disposable_write_fixture ... KH_WSL_WRITE_FIXTURE "
        self.assertEqual(self.driver.parse_fixture_line((frame + json.dumps(record)).encode()).nonce, NONCE)
        for invalid in (RECORD, dict(record, nonce=None), dict(record, nonce=NONCE.upper()),
                        dict(record, profile="unexpected")):
            with self.subTest(invalid=invalid), self.assertRaises(self.driver.SmokeError):
                self.driver.parse_fixture_line((frame + json.dumps(invalid)).encode())
        wrong_name = frame.replace("mcp_wsl_disposable_write_fixture", TEST)
        with self.assertRaises(self.driver.SmokeError):
            self.driver.parse_fixture_line((wrong_name + json.dumps(record)).encode())

    def test_ready_write_fixture_does_not_pass_without_exactly_one_completed_marker(self):
        frame = "KH_WSL_WRITE_FIXTURE " + json.dumps(dict(RECORD, nonce=NONCE))
        proof = "print('KH_WSL_WRITE_VERIFIED')"
        script = f"import sys\nsys.stdin.buffer.read(32)\nprint({frame!r}, flush=True)\nsys.stdin.buffer.read()\n"
        scratch = Workspace(self.output, "f74452591a4441a6a0bc2690937395bd")
        for end in (f"print({SUMMARY!r})", f"{proof}\n{proof}\nprint({SUMMARY!r})",
                    f"{proof}\nprint({SUMMARY.replace('1 passed', '0 passed')!r})"):
            with self.subTest(end=end), self.assertRaises(self.driver.SmokeError):
                self.run_fixture(script + end, lambda *_: None, workspace=scratch)
        seen = []
        self.run_fixture(script + f"{proof}\nprint({SUMMARY!r})", lambda info, _: seen.append(info.nonce),
                         workspace=scratch)
        self.assertEqual(seen, [NONCE])

    def test_write_fixture_receives_only_digest_and_explicit_translated_root(self):
        scratch = Workspace(self.output, NONCE.replace("-", ""))
        frame = "KH_WSL_WRITE_FIXTURE " + json.dumps(dict(RECORD, nonce=NONCE))
        script = f"""
import hashlib, os, sys
expected = {str(self.output)!r}
assert os.environ['TEMP'] == os.environ['TMP'] == os.environ['KH_WSL_QA_ROOT'] == expected
assert os.environ['KH_WSL_QA_ROOT_ID'] == {scratch.challenge!r}
assert os.environ['WSLENV'] == 'TEMP/wp:TMP/wp:KH_WSL_QA_ROOT/wp:KH_WSL_QA_ROOT_ID/w'
assert 'KEYBOARD_HELPER_MCP_TOKEN' not in os.environ and 'USER_AUTH' not in os.environ
with open('digest', 'xb') as f:
    f.write(sys.stdin.buffer.read(32))
print({frame!r}, flush=True)
assert sys.stdin.buffer.read() == b''
print('KH_WSL_WRITE_VERIFIED')
print({SUMMARY!r})
"""

        def verify(fixture, token):
            self.assertEqual(fixture.nonce, NONCE)
            self.assertEqual((self.output / "digest").read_bytes(), hashlib.sha256(token.encode("ascii")).digest())

        self.run_fixture(script, verify, workspace=scratch)

    def test_premature_summary_or_verification_never_reaches_fixture_checks(self):
        frame = "KH_WSL_WRITE_FIXTURE " + json.dumps(dict(RECORD, nonce=NONCE))
        scratch = Workspace(self.output, NONCE.replace("-", ""))
        seen = []
        for premature in (SUMMARY, "KH_WSL_WRITE_VERIFIED",
                          "test agent::ipc_tests::mcp_wsl_disposable_write_fixture ... KH_WSL_WRITE_VERIFIED"):
            script = (f"import sys\nsys.stdin.buffer.read(32)\nprint({premature!r})\n"
                      f"print({frame!r}, flush=True)\nsys.stdin.buffer.read()\n"
                      f"print('KH_WSL_WRITE_VERIFIED')\nprint({SUMMARY!r})")
            with self.subTest(premature=premature), self.assertRaises(self.driver.SmokeError):
                self.run_fixture(script, lambda *_: seen.append("callback"), workspace=scratch)
        self.assertEqual(seen, [])

    def test_changed_workspace_identity_blocks_fixture_before_spawn(self):
        scratch = Workspace(self.output, NONCE.replace("-", ""))
        self.output.rename(self.root / "original")
        self.output.mkdir()
        with patch.object(subprocess, "Popen", side_effect=AssertionError("fixture should not be launched")) as launch:
            with self.assertRaises(wsl_mcp_temp.WorkspaceError):
                self.run_fixture("raise SystemExit(0)", lambda *_: None, workspace=scratch)
            launch.assert_not_called()

    def test_changed_executable_identity_blocks_fixture_before_spawn(self):
        scratch = Workspace(self.output, NONCE.replace("-", ""))
        helper, runtime = self.driver.extract_verified_archive(*self.write_archive(), self.output)
        staged = wsl_mcp_temp.StagedPair(scratch)
        helper.rename(self.root / "original-helper")
        helper.write_bytes(exe(b"helper"))  # equal bytes, but a different on-disk object
        with patch.object(subprocess, "Popen", side_effect=AssertionError("fixture should not be launched")) as launch:
            with self.assertRaises(wsl_mcp_temp.WorkspaceError):
                self.driver.run_fixture([str(runtime)], scratch.path, lambda *_: None,
                                        workspace=scratch, staged=staged)
            launch.assert_not_called()

    def test_extra_input_probe_requires_its_specific_native_rejection(self):
        frame = "KH_WSL_WRITE_FIXTURE " + json.dumps(dict(RECORD, nonce=NONCE))
        failure = SUMMARY.replace("ok. 1 passed; 0 failed", "FAILED. 0 passed; 1 failed")
        scratch = Workspace(self.output, NONCE.replace("-", ""))
        script = (f"import sys\nassert sys.stdin.buffer.read(33).endswith(b'!')\n"
                  f"print({frame!r}, flush=True)\nsys.stdin.buffer.read()\n")
        end = f"print({failure!r})\nsys.exit(101)\n"
        rejection = "print('KH_WSL_WRITE_REJECTED_EXTRA_INPUT')\n"
        for invalid in (script + end, script + rejection + rejection + end,
                        script + end.replace("sys.exit(101)", rejection + "sys.exit(101)")):
            with self.subTest(invalid=invalid), self.assertRaises(self.driver.SmokeError):
                self.run_fixture(invalid, None, workspace=scratch, probe="extra")
        self.run_fixture(script + rejection + end, None, workspace=scratch, probe="extra")

    def test_native_isolation_block_requires_exact_marker_and_single_failed_test(self):
        pipe = "test agent::ipc_tests::mcp_wsl_disposable_write_fixture ... "
        failure = SUMMARY.replace("ok. 1 passed; 0 failed", "FAILED. 0 passed; 1 failed")
        marker = pipe + "KH_WSL_WRITE_BLOCKED_ISOLATION"
        scratch = Workspace(self.output, NONCE.replace("-", ""))
        prefix = "import sys\nsys.stdin.buffer.read(32)\n"
        with self.assertRaises(wsl_mcp_temp.WorkspaceError):
            self.run_fixture(prefix + f"print({marker!r}); print({failure!r}); sys.exit(101)",
                             lambda *_: self.fail("blocked fixture reached checks"), workspace=scratch)
        for records, status in (([marker, SUMMARY], 101), ([marker, failure], 99),
                                ([marker, marker, failure], 101), ([failure], 101),
                                ([marker + " unexpected data", failure], 101)):
            with self.subTest(records=records, status=status), self.assertRaises(self.driver.SmokeError):
                self.run_fixture(prefix + f"print(*{records!r}, sep='\\n'); sys.exit({status})",
                                 lambda *_: self.fail("malformed fixture reached checks"), workspace=scratch)

    def test_timeout_stops_only_the_owned_process(self):
        script = f"""
import os, sys, time
sys.stdin.buffer.read(32)
print('KH_WSL_FIXTURE ' + {json.dumps(RECORD)!r}, flush=True)
with open('child-pid', 'x') as f:
    f.write(str(os.getpid()))
sys.stdin.buffer.read()
time.sleep(20)
"""
        with self.assertRaisesRegex(self.driver.SmokeError, "timed out"):
            self.run_fixture(script, lambda *_: None, stop_timeout=0.15)
        with self.assertRaises(ProcessLookupError):
            os.kill(int((self.output / "child-pid").read_text()), 0)

    def test_oversized_fixture_stdout_is_rejected_without_echoing_content(self):
        with self.assertRaisesRegex(self.driver.SmokeError, "output limit"):
            self.run_fixture("print('untrusted fixture contents' * 10000)", lambda *_: None)


@unittest.skipUnless(sys.platform == "linux", "portable stand-ins use Linux executables")
class CodexEnvironmentTests(unittest.TestCase):
    def test_trusted_writes_rejects_wrong_nonce_before_apply(self):
        # A synthetic app-server returns the right record ID and Unicode body
        # with a different controller's nonce. Count writes at the RPC boundary.
        with tempfile.TemporaryDirectory() as raw:
            path = Path(raw)
            calls = path / "writes"
            codex = path / "stub-codex"
            codex.write_text(f"#!{sys.executable}\n" + f'''
import json, sys
target = {{'kind': 'note', 'uuid': {SHOWN!r}}}
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    result = {{}}
    i = request['id']
    if i == 2:
        result = {{'thread': {{'id': 'test-thread'}}}}
    elif i == 3:
        result = {{'structuredContent': {{'items': [{{'target': target}}]}}}}
    elif i == 4:
        result = {{'structuredContent': {{'target': target, 'fields': {{
            'title': 'Unicode QA note 1589583d-4987-4603-b91b-adc7af65e500',
            'content': 'Разрешённая заметка 🧪'}}}}}}
    elif i == 5:
        result = {{'isError': True, 'structuredContent': {{'code': 'forbidden'}}}}
    if request.get('params', {{}}).get('tool') == 'apply_changes':
        open({str(calls)!r}, 'a').close()
    print(json.dumps({{'id': i, 'result': result}}), flush=True)
''', encoding="utf-8")
            codex.chmod(0o700)

            def edits(tool, _):
                tool(6, "apply_changes", {})

            error = None
            try:
                mcp_codex_smoke.run_codex_checks(codex, Path("/bridge.exe"), PIPE, SHOWN, HIDDEN,
                                                 "synthetic", wsl=True, _fixture_edits=edits,
                                                 _fixture_nonce=NONCE)
            except RuntimeError as exc:
                error = exc
            self.assertFalse(calls.exists(), "wrong nonce reached apply_changes")
            self.assertIsNotNone(error)
            self.assertIn("fixture identity did not match", str(error))

    def test_windows_forwarding_is_local_to_the_mcp_server(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            with patch.dict(os.environ, {"WSLENV": "AMBIENT_KEY/w", "WSL_INTEROP": "/interop", "AMBIENT_KEY": "real"}):
                env = mcp_codex_smoke.clean_environment(root, "synthetic", wsl=True)
            self.assertEqual(env["WSL_INTEROP"], "/interop")
            self.assertEqual(env["KEYBOARD_HELPER_MCP_TOKEN"], "synthetic")
            self.assertNotIn("WSLENV", env)
            self.assertNotIn("AMBIENT_KEY", env)
            self.assertEqual(Path(env["CODEX_HOME"]).parent, root)
            self.assertEqual(Path(env["TMPDIR"]).parent, root)
        command = mcp_codex_smoke.codex_command(Path("/codex"), Path("/bridge.exe"), PIPE, wsl=True)
        self.assertIn('mcp_servers.notesqa.env={WSLENV="KEYBOARD_HELPER_MCP_TOKEN/w"}', command)
        native = mcp_codex_smoke.codex_command(Path("/codex"), Path("/bridge.exe"), PIPE)
        self.assertFalse(any("WSLENV" in item for item in native))
        self.assertFalse(any("synthetic" in item for item in command))

    def test_transport_error_is_not_proof_of_permission_denial(self):
        with tempfile.TemporaryDirectory() as raw:
            codex = Path(raw) / "stub-codex"
            codex.write_text(f"#!{sys.executable}\n" + f'''
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if 'id' not in m:
        continue
    request = m['id']
    result = {{}}
    if request == 2:
        result = {{'thread': {{'id': 'test-thread'}}}}
    elif request == 3:
        result = {{'structuredContent': {{'items': [{{'target': {{'kind': 'note', 'uuid': {SHOWN!r}}}}}]}}}}
    elif request == 4:
        result = {{'structuredContent': {{'fields': {{'content': 'Разрешённая заметка 🧪'}}}}}}
    elif request == 5:
        result = {{'isError': True, 'content': [{{'type': 'text', 'text': 'Transport closed'}}]}}
    print(json.dumps({{'id': request, 'result': result}}), flush=True)
''', encoding="utf-8")
            codex.chmod(0o700)
            with self.assertRaisesRegex(RuntimeError, "permission denial"):
                mcp_codex_smoke.run_codex_checks(codex, Path("/bridge.exe"), PIPE, SHOWN, HIDDEN,
                                                 "synthetic", wsl=True)

    def test_invalid_codex_stdout_never_escapes_as_a_thread_traceback(self):
        escaped = []
        with patch.object(threading, "excepthook", escaped.append):
            with subprocess.Popen([sys.executable, "-c", "import os; os.write(1, b'\\xff\\n')"],
                                  stdout=subprocess.PIPE, stdin=subprocess.PIPE, text=True,
                                  encoding="utf-8") as proc:
                server = mcp_codex_smoke.AppServer(proc)
                server.reader.join(timeout=3)
                self.assertIsNone(server.lines.get(timeout=1))
        self.assertEqual(escaped, [])


class WorkspaceTests(unittest.TestCase):
    def test_unc_or_non_round_trip_root_cannot_launch_powershell(self):
        with tempfile.TemporaryDirectory() as raw:
            for translation in ((r"\\wsl.localhost\Distro\tmp",), (r"C:\temp", "/different")):
                with (self.subTest(translation=translation), patch.object(wsl_mcp_temp, "wsl_path", side_effect=translation),
                      patch.object(subprocess, "run") as launched, self.assertRaises(wsl_mcp_temp.WorkspaceError)):
                    wsl_mcp_temp.windows_directory(Path(raw), wsl_mcp_temp.PAIR_DIR, "", wsl=True)
                launched.assert_not_called()

    def test_wrong_identity_never_yields_directory_to_the_caller(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            path = root / "unrelated"
            path.mkdir()
            (path / wsl_mcp_temp.ROOT_PROOF).write_text("0" * 32)
            with (patch.object(wsl_mcp_temp, "windows_directory", return_value=path),
                  self.assertRaisesRegex(wsl_mcp_temp.WorkspaceError, "identity")):
                with wsl_mcp_temp.write_workspace(root, wsl=True):
                    self.fail("unmatched workspace reached artifact staging")
            self.assertTrue(path.is_dir())

    def test_cleanup_refuses_unknown_directory_without_recursing(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)

            def provision(parent, name, challenge, **_):
                path = parent / name
                path.mkdir()
                (path / wsl_mcp_temp.ROOT_PROOF).write_text(challenge)
                return path

            with (patch.object(wsl_mcp_temp, "windows_directory", side_effect=provision),
                  self.assertRaisesRegex(wsl_mcp_temp.WorkspaceError, "unexpected files")):
                with wsl_mcp_temp.write_workspace(root, wsl=True) as scratch:
                    unknown = scratch.path / "unrecognized-profile"
                    unknown.mkdir()
                    marker = unknown / "keep"
                    marker.touch()
            self.assertTrue(marker.is_file())


@unittest.skipUnless(sys.platform == "linux", "the controller tests use synthetic Windows metadata")
class PairDiagnosticsTests(unittest.TestCase):
    hostile = "private-path\n::error::unapproved diagnostic\nsecret=synthetic"
    fail_marker = "FAIL: could not verify the staged WSL2 read and trusted-write fixtures."
    blocked_marker = "BLOCKED: staged WSL2 fixture isolation could not be established."

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.bridge, self.runtime = [self.root / name for name in (HELPER, RUNTIME)]
        self.codex = (self.root / "desktop-qa-codex/node_modules/@openai/codex/vendor/"
                      "x86_64-pc-windows-msvc/bin/codex.exe")
        self.codex.parent.mkdir(parents=True)
        self.bridge.write_bytes(b"synthetic bridge")
        self.runtime.write_bytes(b"synthetic runtime")
        self.codex.write_bytes(b"abc")
        self.stage = self.root / wsl_mcp_temp.PAIR_DIR
        self.workspace = None

    def provision(self, parent, name, challenge, *, wsl):
        self.assertFalse(wsl)
        path = parent / name
        path.mkdir()
        if challenge:
            self.workspace = path
            (path / wsl_mcp_temp.ROOT_PROOF).write_text(challenge)
        return path

    def run_controller(self, *, probes=None, provision=None, broken_diagnostic=False, stat_overrides=None,
                       published_codex=False):
        fake_os = SimpleNamespace(name="nt", environ={"RUNNER_ENVIRONMENT": "github-hosted",
                                                      "RUNNER_TEMP": str(self.root)})
        lstat = Path.lstat

        def windows_executable_stat(path, *args, **kwargs):
            info = lstat(path, *args, **kwargs)
            if path.suffix != ".exe":
                return info
            fields = {key: getattr(info, key) for key in ("st_mode", "st_nlink", "st_size",
                                                         "st_ino", "st_dev", "st_mtime_ns")}
            fields.update(st_file_attributes=0)
            fields.update((stat_overrides or {}).get(path, {}))
            return SimpleNamespace(**fields)

        out, err = io.StringIO(), io.StringIO()

        def write_line(value, **kwargs):
            if broken_diagnostic and value.startswith("KH_WSL_PAIR_"):
                raise OSError(self.hostile)
            print(value, **kwargs)

        provision = provision or self.provision
        # Ordinary controller tests hash a small file against the known SHA-256 of b"abc".
        codex_pin = nullcontext() if published_codex else patch.multiple(
            pair, CODEX_SIZE=3, CODEX_SHA256="ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        with (patch.object(pair, "os", fake_os),
              codex_pin,
              patch.object(sys, "argv", ["controller", str(self.bridge), str(self.runtime)]),
              patch.object(Path, "lstat", windows_executable_stat),
              patch.object(pair, "windows_directory", side_effect=provision),
              patch.object(wsl_mcp_temp, "windows_directory", side_effect=provision),
              patch.object(pair, "run_fixture", side_effect=probes),
              patch.object(pair, "print", write_line, create=True),
              redirect_stdout(out), redirect_stderr(err)):
            status = pair.main()
        return status, out.getvalue(), err.getvalue().splitlines()

    def test_source_checks_name_the_image_and_reject_wrong_type_links_and_size(self):
        for path, target in ((self.bridge, "source-bridge"), (self.runtime, "source-test"),
                             (self.codex, "source-codex")):
            with self.subTest(target=target):
                path.unlink()
                path.mkdir()
                self.assertEqual(self.run_controller(), (
                    1, "", [f"KH_WSL_PAIR_PHASE {target}", "KH_WSL_PAIR_DETAIL file-path-type", self.fail_marker]))
                path.rmdir()
                path.write_bytes(b"abc" if path == self.codex else b"synthetic executable")

        for path, target, attrs, detail in (
            (self.bridge, "source-bridge", {"st_nlink": 2}, "file-link-count"),
            (self.runtime, "source-test", {"st_file_attributes": 0x400}, "file-path-type"),
            (self.codex, "source-codex", {"st_file_attributes": 0x400}, "file-path-type"),
            (self.codex, "source-codex", {"st_size": 416_707_887}, "file-size"),
            (self.codex, "source-codex", {"st_size": 416_707_889}, "file-size"),
        ):
            with self.subTest(target=target, detail=detail):
                self.assertEqual(self.run_controller(stat_overrides={path: attrs}, published_codex=True), (
                    1, "", [f"KH_WSL_PAIR_PHASE {target}", f"KH_WSL_PAIR_DETAIL {detail}", self.fail_marker]))
        self.bridge.write_bytes(b"")
        self.assertEqual(self.run_controller(), (
            1, "", ["KH_WSL_PAIR_PHASE source-bridge", "KH_WSL_PAIR_DETAIL file-size", self.fail_marker]))
        self.assertFalse(self.stage.exists())

    def test_pinned_codex_is_not_an_upload_candidate(self):
        # Model only the official client's size and hash, not a 397 MiB test file.
        published_digest = "3f42b12274b353ecb3ec555e6c8d0a43f6c6cb29c3a546179bc12dee4855deb6"

        def file_digest(source, algorithm):
            self.assertEqual((Path(source.name), source.mode, algorithm), (self.codex, "rb", "sha256"))
            self.assertFalse(self.stage.exists())
            return SimpleNamespace(hexdigest=lambda: published_digest)

        used_clients = []

        def probe(_command, _root, checks, **_):
            if checks is not None:
                checks(RECORD, "synthetic")

        def check_client(codex, bridge, *_args, **_):
            used_clients.append((codex, bridge))

        with (patch.object(hashlib, "file_digest", side_effect=file_digest) as hashed,
              patch.object(pair, "check_codex_fixture", side_effect=check_client)):
            self.assertEqual(self.run_controller(probes=probe, published_codex=True,
                                                 stat_overrides={self.codex: {"st_size": 416_707_888}}), (
                0, "PASS: staged read and trusted-write fixtures verified before upload.\n", []))
        hashed.assert_called_once()
        self.assertEqual(used_clients, [(self.codex, self.stage / HELPER)] * 2)
        self.assertEqual({child.name for child in self.stage.iterdir()}, {HELPER, RUNTIME})
        self.assertEqual((self.stage / HELPER).read_bytes(), b"synthetic bridge")
        self.assertEqual((self.stage / RUNTIME).read_bytes(), b"synthetic runtime")

    def test_codex_with_the_expected_size_but_wrong_contents_is_rejected(self):
        self.codex.write_bytes(b"abd")
        rejected = (1, "", ["KH_WSL_PAIR_PHASE source-codex", self.fail_marker])
        self.assertEqual(self.run_controller(), rejected)
        self.assertEqual(self.run_controller(published_codex=True,
                                             stat_overrides={self.codex: {"st_size": 416_707_888}}), rejected)
        self.assertFalse(self.stage.exists())

    def test_codex_digest_read_failure_is_reported_without_file_data(self):
        with patch.object(hashlib, "file_digest", side_effect=OSError(self.hostile)):
            self.assertEqual(self.run_controller(), (
                1, "", ["KH_WSL_PAIR_PHASE source-codex", self.fail_marker]))
        self.assertFalse(self.stage.exists())

    def test_codex_symlink_and_hard_link_are_rejected_before_hashing(self):
        alias = self.root / "alias.exe"
        os.link(self.codex, alias)
        with patch.object(hashlib, "file_digest") as hashed:
            self.assertEqual(self.run_controller(), (
                1, "", ["KH_WSL_PAIR_PHASE source-codex", "KH_WSL_PAIR_DETAIL file-link-count", self.fail_marker]))
            self.codex.unlink()
            self.codex.symlink_to(alias)
            self.assertEqual(self.run_controller(), (
                1, "", ["KH_WSL_PAIR_PHASE source-codex", "KH_WSL_PAIR_DETAIL file-path-type", self.fail_marker]))
        hashed.assert_not_called()
        self.assertFalse(self.stage.exists())

    def test_pair_sources_named_codex_exe_still_obey_the_200_mib_limit(self):
        for role, phase in (("bridge", "source-bridge"), ("runtime", "source-test")):
            with self.subTest(role=role):
                original = getattr(self, role)
                renamed = self.root / "codex.exe"
                original.rename(renamed)
                setattr(self, role, renamed)
                for size in (209_715_201, 416_707_888):
                    with self.subTest(size=size):
                        self.assertEqual(self.run_controller(stat_overrides={renamed: {"st_size": size}}), (
                            1, "", [f"KH_WSL_PAIR_PHASE {phase}", "KH_WSL_PAIR_DETAIL file-size", self.fail_marker]))
                self.assertFalse(self.stage.exists())
                self.assertEqual(self.run_controller(stat_overrides={renamed: {"st_size": 209_715_200}}), (
                    0, "PASS: staged read and trusted-write fixtures verified before upload.\n", []))
                self.remove_staged_pair()
                renamed.rename(original)
                setattr(self, role, original)

    def test_both_staged_copies_are_also_size_checked(self):
        for index, name in enumerate((HELPER, RUNTIME)):
            with self.subTest(name=name):
                self.assertEqual(self.run_controller(stat_overrides={self.stage / name: {"st_size": 209_715_201}}), (
                    1, "", ["KH_WSL_PAIR_PHASE pair-stage", "KH_WSL_PAIR_DETAIL file-size", self.fail_marker]))
                self.assertEqual({child.name for child in self.stage.iterdir()}, set((HELPER, RUNTIME)[:index + 1]))
                for child in self.stage.iterdir():
                    child.unlink()
                self.stage.rmdir()

    def test_private_directory_failure_distinguishes_pair_and_database(self):
        real_provision = wsl_mcp_temp.windows_directory
        (self.root / "mock-powershell").touch()
        for setup, target, detail in (
            (b"KH_WSL_DIRECTORY_ANCESTORS\r\n", "pair-protect", "directory-ancestors"),
            (b"KH_WSL_DIRECTORY_CREATE\r\n", "workspace-protect", "directory-create"),
            (b"KH_WSL_DIRECTORY_CREATE\r\nextra", "workspace-protect", None),
            (self.hostile.encode(), "workspace-protect", None),
        ):
            with self.subTest(target=target, recognized=setup.endswith(b"\r\n")):
                def provision(parent, name, challenge, **kwargs):
                    if challenge or target == "pair-protect":
                        return real_provision(parent, name, challenge, **kwargs)
                    return self.provision(parent, name, challenge, **kwargs)

                result = SimpleNamespace(returncode=1, stdout=setup, stderr=self.hostile.encode())
                with (patch.dict(os.environ, {"SystemRoot": str(self.root)}),
                      patch.object(wsl_mcp_temp, "WINDOWS_POWERSHELL", "mock-powershell"),
                      patch.object(subprocess, "run", return_value=result)):
                    details = [f"KH_WSL_PAIR_DETAIL {detail}"] if detail else []
                    self.assertEqual(self.run_controller(provision=provision), (
                        1, "", [f"KH_WSL_PAIR_PHASE {target}", *details, self.blocked_marker]))
                if target == "workspace-protect":
                    self.remove_staged_pair()

    def remove_staged_pair(self):
        for name in (HELPER, RUNTIME):
            (self.stage / name).unlink()
        self.stage.rmdir()

    def test_each_probe_failure_is_identified_without_skipping_workspace_cleanup(self):
        class UnsafeMessage(RuntimeError):
            def __str__(self):
                raise AssertionError("diagnostics must not stringify the exception")

        for index, phase in enumerate(("read-empty", "read-check", "write-empty",
                                       "write-ready-only", "write-extra", "write-check")):
            with self.subTest(phase=phase):
                self.assertEqual(self.run_controller(probes=[None] * index + [UnsafeMessage(self.hostile)]), (
                    1, "", [f"KH_WSL_PAIR_PHASE {phase}", self.fail_marker]))
                self.assertFalse(self.workspace.exists())
                self.remove_staged_pair()

    def test_probe_and_cleanup_failures_both_surface_and_leave_unknown_files_untouched(self):
        def probe(*args, **kwargs):
            (self.workspace / "unrecognized").write_text("keep")
            raise RuntimeError(self.hostile)

        self.assertEqual(self.run_controller(probes=probe), (
            1, "", ["KH_WSL_PAIR_PHASE read-empty", "KH_WSL_PAIR_PHASE workspace-cleanup", self.blocked_marker]))
        self.assertEqual((self.workspace / "unrecognized").read_text(), "keep")

    def test_final_composition_failure_is_distinct_from_workspace_cleanup(self):
        def probe(*args, **kwargs):
            (self.stage / "extra").touch()

        self.assertEqual(self.run_controller(probes=probe), (
            1, "", ["KH_WSL_PAIR_PHASE pair-final", self.fail_marker]))
        self.assertFalse(self.workspace.exists())

    def test_broken_diagnostic_preserves_failure_marker_and_status(self):
        error = RuntimeError(self.hostile)
        self.assertEqual(self.run_controller(probes=[error], broken_diagnostic=True),
                         (1, "", [self.fail_marker]))
        self.assertFalse(self.workspace.exists())

    def test_success_emits_only_the_previous_marker_and_retains_two_files(self):
        order = []

        def probe(command, root, checks, *, probe=None, workspace=None, **_):
            self.assertEqual(command[0], str(self.stage / RUNTIME))
            self.assertEqual(root, self.workspace)
            order.append((workspace is not None, probe, checks is not None))

        self.assertEqual(self.run_controller(probes=probe), (
            0, "PASS: staged read and trusted-write fixtures verified before upload.\n", []))
        self.assertEqual(order, [(False, "empty", False), (False, None, True),
                                 (True, "empty", False), (True, "ready-only", False),
                                 (True, "extra", False), (True, None, True)])
        self.assertFalse(self.workspace.exists())
        self.assertEqual({child.name for child in self.stage.iterdir()}, {HELPER, RUNTIME})


if __name__ == "__main__":
    unittest.main()
