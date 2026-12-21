"""Portable TLS + real route contract. Never starts the desktop or Codex."""

from contextlib import closing
from dataclasses import replace
from datetime import datetime, timezone
import hashlib
import http.client
from io import BytesIO
import json
import os
from pathlib import Path
from queue import Empty
import sqlite3
import ssl
import tempfile
import unittest
from unittest.mock import Mock, patch
import uuid

from windows_conflict_smoke import Fixture, SERVER, STAMP, tls_peer
from windows_mcp_experiment import BASELINE, PRIVATE, capture_startup_defaults, prepare_experiment
from windows_mcp_installed_evidence import Evidence
from windows_mcp_sync_peer import RouteWorker, mcp_sync_mode
from windows_mcp_write_profile import WriteProfile, file_id, loopback_port
from test_mcp_settings_setup import config_for


class RouteTest(unittest.TestCase):
    def test_seed_uses_original_db_and_only_the_write_experiment_reaches_real_routes(self):
        runner_temp = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        tmp = runner_temp / "desktop-qa-seeding"
        tmp.mkdir()
        roaming = runner_temp / "roaming"
        db = roaming / "keyboard-helper/keyboard_helper.db"
        db.parent.mkdir(parents=True)
        helper = tmp / "nsis-current-user/keyboard-helper-mcp.exe"
        helper.parent.mkdir()
        helper.write_bytes(b"not an executable; we check bytes and never launch a process here")
        helper_hash = hashlib.sha256(helper.read_bytes()).digest()
        fixture = Fixture()
        fixture.startup_defaults = {}
        fixture.database_id = None
        url, ca = self.enterContext(tls_peer(tmp, fixture))
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.executescript("""
                CREATE TABLE app_settings(computer_id,setting_key,setting_value);
                CREATE TABLE agent_local_profile(singleton,profile_uuid);
                CREATE TABLE agent_mcp_access(enabled,secret_hash);
                CREATE TABLE sync_session_generation(singleton,generation);
                CREATE TABLE sync_comparison_identity(computer_id,generation,profile,endpoint,ca_hash,account,epoch);
                CREATE TABLE sync_comparisons(id INTEGER PRIMARY KEY,scope,kind,record_uuid,label,local_at,local_status,local_json);
                CREATE TABLE sync_comparison_holds(comparison_id);
                CREATE TABLE sync_resolution_archives(comparison_id);
                CREATE TABLE note_folders(id INTEGER PRIMARY KEY,uuid,name,parent_id,updated_at,sync_status,user_id);
                CREATE TABLE notes(id INTEGER PRIMARY KEY,uuid,title,content,folder_id,created_at,updated_at,sync_status,user_id);
                CREATE TABLE shortcuts(id INTEGER PRIMARY KEY,uuid,name,value,updated_at,sync_status,user_id);
                CREATE TABLE tasks(id INTEGER PRIMARY KEY,uuid,title,notes_md,created_at,updated_at,sync_status,user_id);
                CREATE TABLE task_checkboxes(id INTEGER PRIMARY KEY,uuid,task_id,parent_id,text,
                                             created_at,updated_at,sync_status,user_id);
                CREATE TABLE task_links(id INTEGER PRIMARY KEY,uuid,task_id,url,label,created_at,updated_at,sync_status,user_id);
                INSERT INTO app_settings VALUES(1,'setup_complete','1');
                INSERT INTO sync_session_generation VALUES(1,1);
                INSERT INTO agent_mcp_access VALUES(0,NULL);
            """)
            conn.execute("INSERT INTO agent_local_profile VALUES(1,?)", (str(uuid.uuid4()),))
            fixture.seed(conn, url, ca)
        with patch("windows_mcp_experiment.windows_roots", return_value=(roaming, roaming, runner_temp)):
            with self.assertRaises(RuntimeError):
                prepare_experiment(db, tmp, helper, helper_hash, fixture)
            fixture.database_id = file_id(db)
            sidecar = db.with_name(db.name + "-wal")
            peer_file = tmp / "synthetic-linked-sidecar"
            peer_file.touch()
            verify_tls = WriteProfile.check_tls

            def link_during_tls(profile):
                verify_tls(profile)
                os.link(peer_file, sidecar)

            with (patch.object(WriteProfile, "check_tls", autospec=True, side_effect=link_during_tls) as probe,
                  patch("windows_mcp_experiment.sqlite3.connect",
                        side_effect=RuntimeError("Never open a swapped seed database")) as connect):
                with self.assertRaises(RuntimeError):
                    prepare_experiment(db, tmp, helper, helper_hash, fixture)
                probe.assert_called_once()
                connect.assert_not_called()
            sidecar.rename(tmp / "detached-linked-sidecar")
            experiment = prepare_experiment(db, tmp, helper, helper_hash, fixture)
            with self.assertRaises(RuntimeError):
                prepare_experiment(db, tmp, helper, helper_hash, fixture)
        with closing(sqlite3.connect(db)) as conn:
            experiment.profile.check_db(conn, seeded=True)
            self.assertEqual(conn.execute("SELECT sync_status FROM notes WHERE uuid=?", (fixture.note,)).fetchall(),
                             [("pending",)])
        guard = replace(experiment.profile, nonce="00" * 24)
        # A copied DB marker with that nonce must not satisfy the unmodified
        # live TLS peer. No MCP tool call may receive the proposed mutation.
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.execute("UPDATE notes SET title=?,content=? WHERE uuid=?",
                         (guard.marker_text, guard.marker_text, guard.marker))
        tool = Mock()
        with self.assertRaises(RuntimeError):
            guard.guarded_write(db, helper, config_for(helper, guard.endpoint), tool,
                                "apply_changes", {"request": "test"})
        tool.assert_not_called()
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.execute("UPDATE notes SET title=?,content=? WHERE uuid=?",
                         (experiment.profile.marker_text, experiment.profile.marker_text, guard.marker))
            conn.execute("UPDATE notes SET updated_at='2026-01-02 12:00:00' WHERE uuid=?", (fixture.note,))
        evidence = Evidence(experiment, fixture)
        evidence.unchanged_original()  # Native startup/sync normalize the exact held instant.
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.execute("UPDATE notes SET updated_at='2026-01-02 12:00:01' WHERE uuid=?", (fixture.note,))
        with self.assertRaisesRegex(RuntimeError, "held original"):
            evidence.unchanged_original()
        with experiment.sync_mode(tmp, fixture) as mode:
            mode.assert_public(BASELINE, BASELINE)
            records = mode.snapshot()
            self.assertEqual({row["uuid"] for row in records["notes"]}, {
                experiment.note, experiment.profile.marker, experiment.private_note, experiment.spare_note,
            })
            self.assertEqual({row["uuid"] for row in records["task_checkboxes"]}, {
                experiment.checkbox, experiment.child_checkbox,
            })
        self.assertFalse(fixture.sent_original)

    def test_exact_batch_ack_and_same_token_public_content_across_edit_and_reverse(self):
        fixture = Fixture()
        note, shortcut, private, folder, task, checkbox, child, link, default = (str(uuid.uuid4()) for _ in range(9))
        tmp = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        url, ca = self.enterContext(tls_peer(tmp, fixture))
        seed = {"account": fixture.account, "key": fixture.key, "note": note, "shortcut": shortcut,
                "private_text": PRIVATE, "rows": {
                    "notes": [{"uuid": note, "title": "QA", "content": BASELINE,
                               "updated_at": STAMP, "folder_uuid": folder},
                              {"uuid": private, "title": "Closed", "content": PRIVATE, "updated_at": STAMP}],
                    "shortcuts": [{"uuid": shortcut, "name": "shortcut", "value": BASELINE, "updated_at": STAMP}],
                }}
        permitted = {"notes": {note: {"folder_uuid": folder}}, "shortcuts": {shortcut: {}},
                     "tasks": {task: {}}, "task_checkboxes": {checkbox: {"task_uuid": task, "parent_uuid": None},
                                             child: {"task_uuid": task, "parent_uuid": checkbox}},
                     "task_links": {link: {"task_uuid": task}},
                     "finance_plans": {default: {"name": "Regular payments", "kind": "monthly", "currency": "RUB"}}}

        def request(path, data=None, key=fixture.key):
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            context.load_verify_locations(cafile=ca)
            with closing(http.client.HTTPSConnection("127.0.0.1", loopback_port(url),
                                                     context=context, timeout=5)) as peer:
                headers = {"Authorization": "Bearer " + key}
                peer.request("GET" if data is None else "POST", path,
                             body=None if data is None else json.dumps(data), headers=headers)
                response = peer.getresponse()
                return response.status, json.loads(response.read(1024 * 1024))

        def push(changes):
            return request("/v1/sync/push", {"changes": changes})

        def edit(value):
            timestamp = datetime.now(timezone.utc).isoformat()
            return {"notes": [{"uuid": note, "folder_uuid": folder, "title": "QA", "content": value,
                               "updated_at": timestamp}],
                    "shortcuts": [{"uuid": shortcut, "name": "shortcut", "value": value, "updated_at": timestamp}],
                    "tasks": [{"uuid": task, "title": value, "updated_at": timestamp}],
                    "task_checkboxes": [{"uuid": checkbox, "task_uuid": task, "text": value, "updated_at": timestamp},
                                        {"uuid": child, "parent_uuid": checkbox, "task_uuid": task,
                                         "text": value, "updated_at": timestamp}],
                    "task_links": [{"uuid": link, "task_uuid": task, "url": "https://127.0.0.1/qa",
                                    "label": value, "updated_at": timestamp}]}

        self.assertTrue(request("/v1/qa/marker") == (200, {"account": fixture.account, "nonce": fixture.nonce}))
        self.assertEqual(request("/v1/qa/marker", key="wrong"), (404, {}))
        edited = "После правки 🌿"
        self.assertEqual(push(edit(edited)), (409, {}))
        with mcp_sync_mode(tmp, fixture, seed, permitted) as mode:
            mode.assert_public(BASELINE, BASELINE)
            self.assertEqual(push(edit(edited)), (409, {}))
            mode.set_accepting(True)
            for other in (fixture.note, private, str(uuid.uuid4()), note):
                mixed = edit(edited)
                mixed["notes"].append(dict(mixed["notes"][0], uuid=other))
                self.assertEqual(push(mixed), (409, {}))
            self.assertTrue(fixture.sent_original)
            for table, field, value in (("notes", "folder_uuid", str(uuid.uuid4())),
                                         ("shortcuts", "user_id", str(uuid.uuid4())),
                                         ("task_checkboxes", "parent_uuid", str(uuid.uuid4()))):
                mixed = edit(edited)
                mixed[table][0][field] = value
                self.assertEqual(push(mixed), (409, {}))
            self.assertEqual(push({**edit(edited), "unknown": [{"uuid": note}]}), (409, {}))
            self.assertEqual(push({**edit(edited), "finance_plans": [{"uuid": default, "name": "not the default"}]}),
                             (409, {}))
            mode.assert_public(BASELINE, BASELINE)
            before = mode.snapshot()
            self.assertNotIn("tasks", before)
            self.assertNotIn("finance_plans", before)
            self.assertEqual({r["uuid"] for r in before["notes"]}, {note, private})
            stale = dict(edit(edited)["notes"][0], updated_at="2020-01-01T00:00:00")
            current = edit(edited)["shortcuts"]
            # Both rows are allowlisted. The real route flushes the current
            # sibling before inspecting the stale row in the second order.
            for mixed in ({"notes": [stale], "shortcuts": current},
                          {"shortcuts": current, "notes": [stale]}):
                status, _ = push(mixed)
                changed = mode.snapshot() != before
                self.assertTupleEqual((status, changed), (409, False))
                mode.assert_public(BASELINE, BASELINE)
            first = edit(edited)
            first["finance_plans"] = [{"uuid": default, "name": "Regular payments", "kind": "monthly",
                                      "currency": "RUB", "updated_at": STAMP}]
            for value, changes in ((edited, first), (BASELINE, None)):
                changes = changes or edit(value)
                row_ids = {k: [r["uuid"] for r in rows] for k, rows in changes.items()}
                identities = frozenset((table, key) for table, rows in row_ids.items() for key in rows)
                checkpoint = mode.events()
                status, ack = push(changes)
                self.assertEqual(status, 200)
                self.assertEqual(ack, {"status": "ok", "accepted": sum(map(len, row_ids.values())),
                                      "accepted_uuids": row_ids, "rejected_uuids": {}, "conflicts": []})
                mode.assert_public(value, value)
                self.assertTrue(hasattr(mode, "delivery_watermarks"), "installed app needs the actual pull watermark")
                mode.snapshot()  # This is not a request from the TLS client.
                self.assertEqual(mode.delivery_watermarks(checkpoint, identities, affected=identities), ())
                status, pulled = request("/v1/sync/pull", {"last_sync_at": None})
                self.assertEqual(status, 200)
                self.assertEqual(mode.delivery_watermarks(checkpoint, identities, affected=identities),
                                 (pulled["server_time"],))
                self.assertTrue(pulled["changes"] == mode.snapshot())
                self.assertTrue(next(r for r in pulled["changes"]["notes"] if r["uuid"] == note)["content"] == value)
                self.assertTrue(next(r for r in pulled["changes"]["notes"] if r["uuid"] == private)["content"] == PRIVATE)
                self.assertEqual(next(r for r in pulled["changes"]["task_checkboxes"] if r["uuid"] == child)["parent_uuid"],
                                 checkbox)
            self.assertEqual(sum(event[0:2] == ("push", 200) for event in mode.events()), 2)
            self.assertTrue(any(event[0:2] == ("pull", 200) and ("notes", note) in event[3] for event in mode.events()))
        self.assertIsNone(fixture.mcp_sync)
        self.assertEqual(push(edit(edited)), (409, {}))
        _, legacy_pull = request("/v1/sync/pull", {"last_sync_at": None})
        self.assertEqual(legacy_pull["changes"]["notes"][0]["content"], SERVER)

    def test_desktop_peer_does_not_count_local_telegraph_metadata_as_publication(self):
        fixture = Fixture()
        tmp = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        url, ca = self.enterContext(tls_peer(tmp, fixture))
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=ca)
        with closing(http.client.HTTPSConnection("127.0.0.1", loopback_port(url), context=context, timeout=5)) as peer:
            peer.request("GET", "/v1/share-links/telegraph?item=fixture", headers={"Authorization": "Bearer " + fixture.key})
            self.assertEqual(peer.getresponse().status, 404)  # Fixture has no metadata endpoint.
        fixture.no_publication_attempts()

    def test_desktop_peer_records_forbidden_publication_even_before_auth_or_body(self):
        fixture = Fixture()
        tmp = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        url, ca = self.enterContext(tls_peer(tmp, fixture))
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=ca)
        with closing(http.client.HTTPSConnection("127.0.0.1", loopback_port(url), context=context, timeout=5)) as peer:
            peer.request("GET", "/v1/share-links", headers={"Authorization": "Bearer " + fixture.key})
            self.assertEqual(peer.getresponse().status, 404)  # Ordinary link lookup is not publication.
        self.assertTrue(hasattr(fixture, "peer_publication"), "peer is missing a publication witness")
        self.assertFalse(fixture.peer_publication.is_set())
        with closing(http.client.HTTPSConnection("127.0.0.1", loopback_port(url), context=context, timeout=5)) as peer:
            peer.request("POST", "/v1/share-links/telegraph/prepare?item=x", body=b"not JSON")
            self.assertEqual(peer.getresponse().status, 403)
        self.assertTrue(fixture.peer_publication.is_set())
        with self.assertRaisesRegex(RuntimeError, "Unexpected desktop publication attempt"):
            fixture.no_publication_attempts()


class WorkerProtocolTest(unittest.TestCase):
    def test_late_valid_ack_cannot_satisfy_another_exchange_after_timeout(self):
        process = Mock(stdin=BytesIO(), stdout=BytesIO())
        worker = RouteWorker(process)
        worker.reader.join(timeout=2)
        self.assertEqual(worker.lines.get_nowait(), b"")  # Stubbed initial stdout EOF.
        identifier = str(uuid.uuid4())
        first = ["push", {"changes": {"notes": [{"uuid": identifier, "content": "Edit"}]}}]
        second = ["push", {"changes": {"notes": [{"uuid": identifier, "content": "Undo"}]}}]
        with patch.object(worker.lines, "get", side_effect=Empty), self.assertRaises(RuntimeError):
            worker.exchange(first)
        worker.lines.put_nowait(json.dumps([200, {"status": "ok", "accepted": 1,
            "accepted_uuids": {"notes": [identifier]}, "rejected_uuids": {}, "conflicts": []}]).encode() + b"\n")
        with self.assertRaises(RuntimeError):
            worker.exchange(second)
        self.assertEqual(process.stdin.getvalue().count(b"\n"), 1)


class StartupDefaultsTest(unittest.TestCase):
    def test_only_exact_fresh_defaults_can_enter_allowlist(self):
        ident = [str(uuid.uuid4()) for _ in range(7)]
        with closing(sqlite3.connect(":memory:")) as conn:
            conn.executescript("""
                CREATE TABLE task_categories(name,color,sort_order,id,created_at,updated_at,uuid,sync_status,user_id);
                CREATE TABLE task_statuses AS SELECT * FROM task_categories WHERE 0;
                CREATE TABLE finance_plans(name,currency,kind,sort_order,id,created_at,updated_at,uuid,sync_status,user_id);
            """)
            for table, rows in (("task_categories", [("Work", "#388bfd"), ("Home", "#3fb950")]),
                                ("task_statuses", [("Open", "#8b949e"), ("In progress", "#d29922"),
                                                   ("Blocked", "#f85149"), ("Done", "#3fb950")])):
                for position, row in enumerate(rows):
                    conn.execute(f"INSERT INTO {table} VALUES(?,?,?,?,?,?,?,?,?)",
                                 (*row, position, position + 1, STAMP, STAMP, ident.pop(), "pending", ""))
            conn.execute("INSERT INTO finance_plans VALUES(?,?,?,?,?,?,?,?,?,?)",
                         ("Regular payments", "RUB", "monthly", 0, 1, STAMP, STAMP, ident.pop(), "pending", ""))
            expected = {"task_categories": 2, "task_statuses": 4, "finance_plans": 1}
            captured = capture_startup_defaults(conn)
            self.assertEqual({k: len(v) for k, v in captured.items()}, expected)
            self.assertTrue(all("id" not in row for group in captured.values() for row in group.values()))
            conn.execute("UPDATE task_statuses SET sync_status='synced' WHERE name='Done'")
            with self.assertRaises(RuntimeError):
                capture_startup_defaults(conn)


if __name__ == "__main__":
    unittest.main()
