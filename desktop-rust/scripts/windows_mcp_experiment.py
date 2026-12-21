"""Deterministic shape, random identities, and local-only seed for 6.3a/6.3."""

from contextlib import closing
from dataclasses import dataclass
from datetime import datetime
import sqlite3
import uuid

from windows_conflict_smoke import BEFORE, STAMP, windows_roots
from windows_mcp_sync_peer import mcp_sync_mode
from windows_mcp_write_profile import WriteProfile, checked_db, require, uuid4


BASELINE = "До правки 🌱"
PRIVATE = "Закрытая синтетическая запись 🔒"
DEFAULTS = {
    "task_categories": ("name,color,sort_order", (("Work", "#388bfd", 0), ("Home", "#3fb950", 1))),
    "task_statuses": ("name,color,sort_order", (("Open", "#8b949e", 0), ("In progress", "#d29922", 1),
                                              ("Blocked", "#f85149", 2), ("Done", "#3fb950", 3))),
    "finance_plans": ("name,currency,kind,sort_order", (("Regular payments", "RUB", "monthly", 0),)),
}


def capture_startup_defaults(conn):
    """Record only the exact pending defaults of a freshly initialized profile."""
    permitted = {}
    identifiers = set()
    for table, (columns, expected) in DEFAULTS.items():
        rows = conn.execute(f"""SELECT {columns},id,created_at,updated_at,uuid,sync_status,user_id
            FROM {table} ORDER BY sort_order""").fetchall()
        require(tuple(row[:-6] for row in rows) == expected, "startup defaults")
        permitted[table] = {}
        for row in rows:
            identifier, created, updated, key, status, owner = row[-6:]
            require(type(identifier) is int and identifier > 0 and uuid4(key) and key not in identifiers
                    and status == "pending" and owner == "" and created == updated
                    and datetime.fromisoformat(created).tzinfo is None, "startup identity")
            identifiers.add(key)
            # sync/schema.rs does not put SQLite's local integer id on the wire.
            permitted[table][key] = {**dict(zip(columns.split(","), row[:-6])),
                                     "created_at": created, "updated_at": updated}
    return permitted


@dataclass(frozen=True, repr=False)
class Experiment:
    profile: WriteProfile
    note: str
    shortcut: str
    closed_folder: str
    private_note: str
    task: str
    checkbox: str
    child_checkbox: str
    link: str
    spare_note: str
    new_note: str
    dependent: str
    rows: dict
    permitted: dict

    @property
    def folder(self):
        return self.profile.folder

    def sync_mode(self, tmp, fixture):
        require(tmp == self.profile.tmp and fixture.profile == self.profile.profile
                and fixture.database_id == self.profile.db_id
                and fixture.tls_identity == (self.profile.url, self.profile.ca, self.profile.ca_sha256),
                "active experiment")
        return mcp_sync_mode(tmp, fixture, {
            "account": self.profile.account, "key": self.profile.sync_key,
            "rows": self.rows, "note": self.note, "shortcut": self.shortcut, "private_text": PRIVATE,
        }, self.permitted)


def seed_rows(conn, profile):
    ids = [str(uuid.uuid4()) for _ in range(11)]
    note, shortcut, closed, private, task, checkbox, child, link, spare, new_note, dependent = ids
    rows = {}

    def insert(table, *, relations=None, **fields):
        fields["updated_at"] = STAMP
        values = {**fields, "user_id": profile.account, "sync_status": "synced"}
        columns = ",".join(values)
        placeholders = ",".join("?" for _ in values)
        identifier = conn.execute(f"INSERT INTO {table}({columns}) VALUES({placeholders})",
                                  tuple(values.values())).lastrowid
        rows.setdefault(table, []).append({"id": identifier, **fields, **(relations or {})})
        return identifier

    folder_id = insert("note_folders", uuid=profile.folder, name="MCP QA permitted")
    closed_id = insert("note_folders", uuid=closed, name="MCP QA closed child", parent_id=folder_id)
    for identifier, folder, fid, title, text in (
            (profile.marker, profile.folder, folder_id, profile.marker_text, profile.marker_text),
            (note, profile.folder, folder_id, "MCP QA public note", BASELINE),
            (spare, profile.folder, folder_id, "MCP QA second note", BASELINE),
            (private, closed, closed_id, "MCP QA private note", PRIVATE)):
        insert("notes", relations={"folder_uuid": folder}, uuid=identifier,
               folder_id=fid, title=title, content=text, created_at=STAMP)
    insert("shortcuts", uuid=shortcut, name="mcp_qa_shortcut", value=BASELINE)
    task_row = insert("tasks", uuid=task, title="MCP QA task", notes_md=BASELINE, created_at=STAMP)
    check_row = insert("task_checkboxes", relations={"task_uuid": task},
                       uuid=checkbox, task_id=task_row, text="MCP QA checkbox", created_at=STAMP)
    insert("task_checkboxes", relations={"task_uuid": task, "parent_uuid": checkbox}, uuid=child,
           task_id=task_row, parent_id=check_row, text="MCP QA child", created_at=STAMP)
    insert("task_links", relations={"task_uuid": task}, uuid=link, task_id=task_row,
           url="https://127.0.0.1/qa-placeholder", label="MCP QA link", created_at=STAMP)
    return ids, rows


def prepare_experiment(db, tmp, installed_bridge, staged_hash, fixture):
    """Seed once, only inside the guarded installed profile with the app stopped."""
    try:
        roaming, _, runner_temp = windows_roots()
        require(fixture.mcp_sync is None and fixture.database_id is not None, "inactive experiment")
        url, ca, digest = fixture.tls_identity
        marker, folder = (str(uuid.uuid4()) for _ in range(2))
        profile = WriteProfile(runner_temp, roaming, tmp, db, fixture.database_id, installed_bridge,
                               staged_hash, fixture.profile, fixture.account, fixture.key,
                               url, ca, digest, fixture.nonce, marker, folder)
        profile.check_paths(db, installed_bridge)
        profile.check_tls()
        require(fixture.startup_defaults is not None, "fresh startup defaults")
        require(checked_db(db, profile.db) == profile.db_id, "database changed during preflight")
        with closing(sqlite3.connect(db.as_uri() + "?mode=rw", uri=True, timeout=5)) as conn, conn:
            require(checked_db(db, profile.db) == profile.db_id, "opened database")
            conn.execute("BEGIN IMMEDIATE")
            profile.check_db(conn, seeded=False)
            require(conn.execute("SELECT enabled,secret_hash IS NULL FROM agent_mcp_access").fetchall()
                    == [(0, 1)], "prior grant revoked")
            require(conn.execute("""SELECT n.uuid,n.content,n.sync_status,n.user_id,f.uuid
                FROM notes n JOIN note_folders f ON n.folder_id=f.id""").fetchall()
                == [(fixture.note, BEFORE, "pending", fixture.account, fixture.folder)]
                and conn.execute("SELECT count(*) FROM shortcuts").fetchone() == (0,)
                and conn.execute("SELECT count(*) FROM tasks").fetchone() == (0,), "isolated legacy fixture")
            require(conn.execute("""SELECT c.record_uuid FROM sync_comparison_holds h
                JOIN sync_comparisons c ON h.comparison_id=c.id""").fetchall() == [(fixture.note,)],
                    "held original")
            ids, rows = seed_rows(conn, profile)
            profile.check_db(conn, seeded=True)
        note, shortcut, closed, private, task, checkbox, child, link, spare, new_note, dependent = ids
        folder_id = next(r["id"] for r in rows["note_folders"] if r["uuid"] == folder)
        note_fields = {"folder_uuid": folder, "folder_id": folder_id}
        permitted = {**fixture.startup_defaults,
                     "notes": {note: note_fields, spare: note_fields,
                               new_note: {**note_fields, "allow_delete": True}},
                     "shortcuts": {shortcut: {}}, "tasks": {task: {"category_uuid": None, "status_uuid": None}},
                     "task_checkboxes": {checkbox: {"task_uuid": task, "parent_uuid": None},
                                         child: {"task_uuid": task, "parent_uuid": checkbox},
                                         dependent: {"task_uuid": task, "parent_uuid": checkbox, "allow_delete": True}},
                     "task_links": {link: {"task_uuid": task}}}
        return Experiment(profile, note, shortcut, closed, private, task, checkbox, child, link,
                          spare, new_note, dependent, rows, permitted)
    except Exception:
        raise RuntimeError("Installed write fixture preparation failed") from None
