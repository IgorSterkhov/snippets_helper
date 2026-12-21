"""Portable contract checks for running a desktop-generated setup on a QA VM."""

from contextlib import closing
from dataclasses import replace
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import Mock, patch
import uuid

from windows_mcp_write_profile import WriteProfile, file_id


def config_for(helper, endpoint):
    return ("[mcp_servers.keyboard_helper]\n"
            f"command = {json.dumps(str(helper))}\n"
            f"args = {json.dumps(['--endpoint', endpoint])}\n"
            'env_vars = ["KEYBOARD_HELPER_MCP_TOKEN"]\n')


class GeneratedSetupTests(unittest.TestCase):
    def test_only_the_installed_helper_can_be_launched_with_the_issued_endpoint(self):
        import windows_mcp_settings_smoke as smoke

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory).resolve(strict=True)
            helper = directory / "test helper.exe"
            other = directory / "other.exe"
            helper.touch()
            other.touch()
            endpoint = r"\\.\pipe\keyboard-helper-mcp-36f18bb1-2a79-4000-b1f3-a9d7e6865859"
            config = ("[mcp_servers.keyboard_helper]\n"
                      f"command = {json.dumps(str(helper))}\n"
                      f"args = {json.dumps(['--endpoint', endpoint])}\n"
                      'env_vars = ["KEYBOARD_HELPER_MCP_TOKEN"]\n')
            self.assertEqual(smoke.validate_setup(config, helper, endpoint), "keyboard_helper")
            for bad in (config.replace(str(helper.name), str(other.name)),
                        config.replace("--endpoint", "--unknown"),
                        config.replace("KEYBOARD_HELPER_MCP_TOKEN", "PATH"),
                        config + 'env = { EXTRA = "unexpected" }\n',
                        config + '[other]\nvalue = true\n',
                        config.replace(str(helper.name), "absent.exe")):
                with self.subTest(), self.assertRaises(ValueError):
                    smoke.validate_setup(bad, helper, endpoint)


class WriteGuardTests(unittest.TestCase):
    def setUp(self):
        runner_temp = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        tmp = runner_temp / "desktop-qa-fixture"
        tmp.mkdir()
        roaming = runner_temp / "fixture-roaming"
        db = roaming / "keyboard-helper/keyboard_helper.db"
        db.parent.mkdir(parents=True)
        helper = tmp / "nsis-current-user/keyboard-helper-mcp.exe"
        helper.parent.mkdir()
        helper.write_bytes(b"mock executable contents")
        ca = tmp / "ca.pem"
        ca.write_bytes(b"not a CA; only the network boundary is stubbed here")
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.executescript("""
                CREATE TABLE agent_local_profile(singleton,profile_uuid);
                CREATE TABLE app_settings(computer_id,setting_key,setting_value);
                CREATE TABLE note_folders(id,uuid);
                CREATE TABLE notes(folder_id,uuid,title,content,sync_status,user_id);
            """)
            profile, account, marker, folder = (str(uuid.uuid4()) for _ in range(4))
            self.guard = WriteProfile(runner_temp, roaming, tmp, db, file_id(db), helper,
                                      hashlib.sha256(helper.read_bytes()).digest(), profile, account,
                                      "a1" * 24, "https://127.0.0.1:10111", ca,
                                      hashlib.sha256(ca.read_bytes()).digest(), "b2" * 24, marker, folder)
            conn.execute("INSERT INTO agent_local_profile VALUES(1,?)", (profile,))
            conn.executemany("INSERT INTO app_settings VALUES(1,?,?)", [
                ("setup_complete", "1"), ("sync_api_url", self.guard.url),
                ("sync_api_key", self.guard.sync_key), ("sync_ca_cert", str(ca)),
            ])
            conn.execute("INSERT INTO note_folders VALUES(1,?)", (folder,))
            conn.execute("INSERT INTO notes VALUES(1,?,?,?,'synced',?)",
                         (marker, self.guard.marker_text, self.guard.marker_text, account))
        self.setup = config_for(helper, self.guard.endpoint)
        self.reply = {"isError": False, "structuredContent": {
            "target": {"kind": "note", "uuid": marker},
            "fields": {"title": self.guard.marker_text, "content": self.guard.marker_text},
        }}
        self.tool = Mock(return_value=self.reply)
        self.tls = self.enterContext(patch.object(WriteProfile, "check_tls", autospec=True))

    def write(self, guard=None, db=None, helper=None, setup=None):
        guard = self.guard if guard is None else guard
        return guard.guarded_write(db or self.guard.db, helper or self.guard.helper,
                                   self.setup if setup is None else setup,
                                   self.tool, "apply_changes", {"request": "test"})

    def test_write_refuses_mismatched_profile_before_call(self):
        with closing(sqlite3.connect(self.guard.db)) as conn, conn:
            conn.execute("UPDATE agent_local_profile SET profile_uuid=?", (str(uuid.uuid4()),))
        with self.assertRaisesRegex(RuntimeError, "attestation failed"):
            self.write()
        self.tool.assert_not_called()

    def test_alternate_empty_profile_never_inherits_marker_or_writes(self):
        # A distinct synthetic roaming root, file identity, and profile UUID.
        # Copy only table structure, never the active profile's source rows.
        roaming = self.guard.runner_temp / "alternate-roaming"
        db = roaming / "keyboard-helper/keyboard_helper.db"
        db.parent.mkdir(parents=True)
        with closing(sqlite3.connect(self.guard.db)) as original, closing(sqlite3.connect(db)) as alternate:
            for sql, in original.execute("SELECT sql FROM sqlite_master WHERE type='table'"):
                alternate.execute(sql)
            alternate.execute("INSERT INTO agent_local_profile VALUES(1,?)", (str(uuid.uuid4()),))
            alternate.commit()
            guard = replace(self.guard, roaming=roaming, db=db, db_id=file_id(db))
            with self.assertRaisesRegex(RuntimeError, "attestation failed"):
                self.write(guard=guard, db=db)
            self.tool.assert_not_called()
            self.assertEqual(alternate.execute("SELECT * FROM notes").fetchall(), [])
            self.assertEqual(alternate.execute("SELECT * FROM app_settings").fetchall(), [])
            self.assertEqual(original.execute("SELECT uuid FROM notes").fetchall(), [(self.guard.marker,)])

    def test_bad_setup_or_tls_peer_never_opens_sqlite(self):
        with patch("windows_mcp_write_profile.sqlite3.connect", wraps=sqlite3.connect) as connect:
            with self.assertRaises(RuntimeError):
                self.write(setup=self.setup.replace("--endpoint", "--unknown"))
            setup_checked_without_db = not connect.called
            connect.reset_mock()
            self.tls.side_effect = RuntimeError("Wrong fixture TLS identity")
            with self.assertRaises(RuntimeError):
                self.write()
            self.assertTupleEqual((setup_checked_without_db, not connect.called), (True, True))
        self.tool.assert_not_called()

    def test_db_or_sidecar_swapped_during_tls_never_opens_sqlite(self):
        db = self.guard.db
        replacement = db.with_name("replacement.db")
        replacement.write_bytes(db.read_bytes())
        sidecar = db.with_name(db.name + "-wal")
        alias_source = db.with_name("synthetic-sidecar")
        alias_source.touch()

        def link_sidecar(_):
            os.link(alias_source, sidecar)

        def swap_db(_):
            db.rename(db.with_name("original-disposable.db"))
            replacement.rename(db)

        for mutation in (link_sidecar, swap_db):
            with self.subTest(mutation=mutation.__name__):
                self.tls.reset_mock()
                self.tls.side_effect = mutation
                with patch("windows_mcp_write_profile.sqlite3.connect",
                           side_effect=RuntimeError("Never open a swapped test database")) as connect:
                    with self.assertRaises(RuntimeError):
                        self.write()
                    connect.assert_not_called()
                self.tls.assert_called_once()
                self.tool.assert_not_called()
            if mutation == link_sidecar:
                # Leave the linked copy only under the disposable directory,
                # with a name not used by SQLite, for the next subcase.
                sidecar.rename(db.with_name("detached-sidecar"))

    def test_preflight_rejects_replaced_db_sidecar_helper_setup_and_off_loopback(self):
        replacement = self.guard.db.with_name("other.db")
        replacement.write_bytes(self.guard.db.read_bytes())
        for kwargs in ({"db": replacement},
                       {"helper": self.guard.tmp / "other-helper.exe"},
                       {"setup": self.setup.replace(self.guard.profile, str(uuid.uuid4()))},
                       {"guard": replace(self.guard, profile="no-uuid")},
                       {"guard": replace(self.guard, url="https://qa.invalid:10111")},
                       {"guard": replace(self.guard, db_id=(0, 0))},
                       {"guard": replace(self.guard, helper_sha256=bytes(32))},
                       {"guard": replace(self.guard, ca_sha256=bytes(32))}):
            with self.subTest(keys=tuple(kwargs)), self.assertRaises(RuntimeError):
                self.write(**kwargs)
        sidecar = Path(str(self.guard.db) + "-wal")
        os.link(replacement, sidecar)
        with self.assertRaises(RuntimeError):
            self.write()
        self.tool.assert_not_called()
        self.tls.assert_not_called()

    def test_each_call_rechecks_authenticated_marker_and_does_not_repeat_after_failure(self):
        self.write()
        self.assertEqual([args[0] for args, _ in self.tool.call_args_list], ["get_record", "apply_changes"])
        self.tool.reset_mock()
        self.reply["structuredContent"]["fields"]["content"] = "different session"
        with self.assertRaises(RuntimeError):
            self.write()
        self.tool.assert_called_once_with("get_record", {"kind": "note", "uuid": self.guard.marker})


if __name__ == "__main__":
    unittest.main()
