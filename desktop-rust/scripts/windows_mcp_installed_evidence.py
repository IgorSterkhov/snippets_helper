"""Read-only witnesses for the installed MCP QA scenario."""

from contextlib import closing, contextmanager
from datetime import datetime, timezone
import hashlib
from pathlib import Path
import re
import sqlite3

from windows_conflict_smoke import BEFORE, STAMP, TITLE
from windows_mcp_experiment import BASELINE, PRIVATE
from windows_mcp_write_profile import checked_db, exact_path, require, uuid4


def today():
    return datetime.now(timezone.utc).date().isoformat()


class Evidence:
    def __init__(self, experiment, fixture):
        self.exp, self.profile, self.fixture = experiment, experiment.profile, fixture
        self.day = today()
        self.group = (
            ("note", experiment.note, "notes", "content", BASELINE, "Новая версия 🌿"),
            ("snippet", experiment.shortcut, "shortcuts", "value", BASELINE, "Новый сниппет 🐾"),
            ("task", experiment.task, "tasks", "notes_md", BASELINE, "Новая задача 🚀"),
            ("checkbox", experiment.checkbox, "task_checkboxes", "text", "MCP QA checkbox", "Выполнить ☕"),
            ("checkbox", experiment.child_checkbox, "task_checkboxes", "text", "MCP QA child", "Вложенный ✨"),
            ("task_link", experiment.link, "task_links", "label", "MCP QA link", "Ссылка 🌐"),
        )
        self.affected = frozenset((table, key) for _, key, table, *_ in self.group)
        self.defaults = frozenset((table, key) for table, rows in fixture.startup_defaults.items() for key in rows)

    @contextmanager
    def connect(self):
        db = self.profile.db
        require(checked_db(db, self.profile.roaming / "keyboard-helper/keyboard_helper.db") == self.profile.db_id,
                "observed database identity")
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=5)) as conn:
            require(checked_db(db, self.profile.db) == self.profile.db_id, "opened witness database")
            conn.execute("BEGIN")
            self.profile.check_db(conn, seeded=True)
            yield conn

    def operations(self):
        with self.connect() as conn:
            return conn.execute("SELECT operation_id,source,request_id,mutation_count FROM agent_operations ORDER BY sequence").fetchall()

    def journal_units(self, operation):
        with self.connect() as conn:
            return conn.execute("SELECT record_kind,record_uuid,undone_by FROM agent_revisions WHERE operation_id=?",
                                (operation,)).fetchall()

    def access(self):
        # Witness credential identity without fetching the key/hash.
        with self.connect() as conn:
            rows = conn.execute("SELECT enabled,credential_id,secret_hash IS NULL FROM agent_mcp_access").fetchall()
            require(len(rows) == 1, "one access row")
            (enabled, identity, revoked), = rows
            grant = conn.execute("SELECT profile_uuid,credential_id FROM agent_mcp_write_grant").fetchall()
            require(grant in ([], [(self.profile.profile, identity)]) and ((identity is None) == bool(revoked)),
                    "matching access grant")
            return bool(enabled), identity, bool(grant)

    def rows(self):
        values = []
        with self.connect() as conn:
            for _, key, table, col, *_ in self.group:
                rows = conn.execute(f"SELECT {col},sync_status,user_id,updated_at FROM {table} WHERE uuid=?", (key,)).fetchall()
                require(len(rows) == 1 and rows[0][2] == self.profile.account, "owned experiment row")
                values.append(rows[0])
        return tuple(values)

    def content_matches(self, state, *, edited):
        return tuple((value, status) for value, status, *_ in self.rows()) == tuple(
            (spec[5 if edited else 4], state) for spec in self.group)

    def note(self, identifier):
        require(identifier in (self.exp.note, self.exp.spare_note, self.exp.private_note, self.exp.new_note),
                "observer note")
        with self.connect() as conn:
            return conn.execute("SELECT content,sync_status,updated_at FROM notes WHERE uuid=?", (identifier,)).fetchall()

    def cursor(self):
        with self.connect() as conn:
            rows = conn.execute("""SELECT setting_value FROM app_settings WHERE setting_key='last_sync_at'
                AND computer_id=(SELECT computer_id FROM app_settings WHERE setting_key='setup_complete')""").fetchall()
            require(len(rows) <= 1, "one native cursor")
            return rows[0][0] if rows else None

    def unchanged_original(self):
        with self.connect() as conn:
            held = conn.execute("SELECT title,content,sync_status,updated_at FROM notes WHERE uuid=?",
                                (self.fixture.note,)).fetchall()
            # Native startup/sync normalize the separator, not the instant.
            require(len(held) == 1 and held[0][:3] == (TITLE, BEFORE, "pending")
                    and held[0][3] in (STAMP, STAMP.replace("T", " ", 1))
                    and conn.execute("""SELECT c.record_uuid FROM sync_comparison_holds h
                    JOIN sync_comparisons c ON h.comparison_id=c.id""").fetchall() == [(self.fixture.note,)]
                    and conn.execute("SELECT count(*) FROM sync_resolution_archives").fetchone() == (0,)
                    and conn.execute("SELECT content,sync_status FROM notes WHERE uuid=?", (self.exp.private_note,)).fetchall()
                    == [(PRIVATE, "synced")] and not self.fixture.sent_original, "held original and private note")

    def backup(self):
        require(today() == self.day, "UTC day changed")
        with self.connect() as conn:
            entries = conn.execute("SELECT day,profile_uuid,directory,filename,sha256,size_bytes FROM agent_backups").fetchall()
        require(len(entries) == 1, "one daily backup")
        [(day, profile, directory, name, digest, size)] = entries
        prefix = f"backup-{self.profile.profile}-{self.day}-"
        root = self.profile.db.parent / "agent-backups"
        require(day == self.day and profile == self.profile.profile and Path(directory) == root
                and name.startswith(prefix) and name.endswith(".sqlite3") and uuid4(name[len(prefix):-len(".sqlite3")])
                and re.fullmatch(r"[0-9a-f]{64}", digest) is not None, "backup registry identity")
        exact_path(root, directory=True)
        require([entry.name for entry in root.iterdir()] == [name], "sole backup file")
        file = exact_path(root / name)
        require(0 < size == file.stat().st_size <= 200 * 1024 * 1024, "backup file size")
        with file.open("rb") as stream:
            require(hashlib.file_digest(stream, "sha256").hexdigest() == digest, "backup digest")
        with closing(sqlite3.connect(file.as_uri() + "?mode=ro&immutable=1", uri=True, timeout=5)) as copy:
            self.profile.check_db(copy, seeded=True)
            require(copy.execute("PRAGMA quick_check").fetchall() == [("ok",)]
                    and copy.execute("SELECT count(*) FROM agent_operations").fetchone() == (0,), "pre-edit backup integrity")
            for _, key, table, col, baseline, _ in self.group:
                require(copy.execute(f"SELECT {col} FROM {table} WHERE uuid=?", (key,)).fetchall() == [(baseline,)],
                        "pre-edit backup content")
        return entries[0]

    def server(self, mode, *, edited):
        state = mode.snapshot()
        for _, key, table, col, before, after in self.group:
            require([row.get(col) for row in state.get(table, []) if row["uuid"] == key] == [after if edited else before],
                    "independent synchronized content")
        require(not any(row["uuid"] == self.fixture.note for rows in state.values() for row in rows), "original absent remotely")

    def public(self, mode, *, edited):
        mode.assert_public(self.group[0][5 if edited else 4], self.group[1][5 if edited else 4])
