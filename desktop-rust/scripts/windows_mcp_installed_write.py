"""Installed trusted-write acceptance, called only after the guarded NSIS/read QA."""

import json
import os
import re
import subprocess
import uuid

from windows_conflict_smoke import windows_roots
from windows_mcp_experiment import prepare_experiment
from windows_mcp_install_smoke import _Bridge, _bridge_launch, _no_existing_processes, bridge_denied_before_dispatch
from windows_mcp_installed_evidence import Evidence, today
from windows_mcp_installed_ui import (MANUAL, card, control, dirty_editor, enabled, journal, key_and_setup,
                                      manual_note, open_folder, open_settings, open_standalone, reject_stale_save,
                                      request_sync, review_write, rights, scope, stale_review, text, undo, unit)
from windows_mcp_settings_smoke import READ_TOOLS, codex_client
from windows_mcp_tray import OwnedWindows, assert_executable_released, wait_for
from windows_mcp_write_profile import require, uuid4


def read_record(call, kind, key):
    target = {"kind": kind, "uuid": key}
    reply = call("get_record", target)
    data = reply.get("structuredContent", {})
    require(reply.get("isError") is False and data.get("target") == target
            and isinstance(data.get("revision"), str) and data["revision"], "current MCP revision")
    return data


def update(call, kind, key, fields):
    record = read_record(call, kind, key)
    return {"target": record["target"], "expected_revision": record["revision"], "create": False, "fields": fields}


def create(kind, key, fields):
    return {"target": {"kind": kind, "uuid": key}, "expected_revision": None, "create": True, "fields": fields}


def group(label, mutations):
    # Keep one immutable UTF-8 request across multiple clients and app lifetimes.
    return json.dumps({"request_id": str(uuid.uuid4()), "label": label, "mutations": mutations},
                      ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def apply(profile, setup, call, request):
    return profile.guarded_write(profile.db, profile.helper, setup, call, "apply_changes", json.loads(request))


def receipt(reply, request, *, replayed=False):
    data = reply.get("structuredContent", {})
    require(reply.get("isError") is False and set(data) == {"replayed", "operation_id", "records"}
            and data["replayed"] is replayed and uuid4(data["operation_id"]), "trusted receipt")
    records = data["records"]
    targets = {(m["target"]["kind"], m["target"]["uuid"]) for m in json.loads(request)["mutations"]}
    require(len(records) == len(targets) and all(set(r) == {"target", "revision"}
            and isinstance(r["revision"], str) and r["revision"] for r in records)
            and {(r["target"]["kind"], r["target"]["uuid"]) for r in records} == targets, "receipt targets")
    return data


def forbidden(reply):
    require(reply.get("isError") is True and set(reply.get("structuredContent", {})) == {"code", "message"}
            and reply["structuredContent"]["code"] == "forbidden", "closed folder denied without result")


def deny_replay(profile, setup, token, request, *, endpoint_present):
    # This is deliberately a *negative* bridge ingress probe: send exactly the
    # saved tool frame to stdin. It must fail before reading stdin/dispatching
    # it. The authenticator's outcome is distinct from a tool error or an
    # uncertain reply. Live positive paths still require the authenticated nonce.
    profile.validate(profile.db, profile.helper, setup)
    argv, env = _bridge_launch(profile.helper, profile.endpoint, token, os.environ)
    frames = [_Bridge.initialize_frame(), {"jsonrpc": "2.0", "method": "notifications/initialized"},
              _Bridge.tool_frame("apply_changes", json.loads(request))]
    wire = b"".join(json.dumps(frame, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n"
                    for frame in frames)
    require(token.encode("ascii") not in wire and len(wire) < 4096, "negative probe frame")
    process = subprocess.run(argv, cwd=profile.tmp, env=env, input=wire, capture_output=True, timeout=12)
    require(bridge_denied_before_dispatch(process.returncode, process.stdout, process.stderr,
                                          endpoint_present=endpoint_present), "pre-dispatch replay denial")


def refusal(mode, checkpoint, batch):
    def rejected():
        after = mode.events()
        require(after[:len(checkpoint)] == checkpoint, "prior peer events retained")
        return ("push", 409, batch, frozenset()) in after[len(checkpoint):]

    wait_for(rejected, "fresh TLS push refusal", seconds=30)


def delivery(mode, evidence, main, batch, *, edited):
    require(evidence.content_matches("pending", edited=edited), "native edit pending before accepting")
    previous_cursor = evidence.cursor()
    checkpoint = mode.events()
    mode.set_accepting(True)
    request_sync(main)

    def persisted():
        watermarks = mode.delivery_watermarks(checkpoint, batch, affected=evidence.affected)
        cursor = evidence.cursor()
        return cursor is not None and cursor != previous_cursor and cursor in watermarks and evidence.content_matches("synced", edited=edited)

    wait_for(persisted, "fresh exact ACK, native applied pull and all affected native rows synced", seconds=30)


def single(evidence, operation, request, snapshot=None):
    require(evidence.operations() == [(operation, "agent", json.loads(request)["request_id"], 6)]
            and set(evidence.journal_units(operation)) == {("note", evidence.exp.note, None),
                                                          ("snippet", evidence.exp.shortcut, None),
                                                          ("task", evidence.exp.task, None)}, "one operation, three recovery units")
    if snapshot is not None:
        rows, backup = snapshot
        require(evidence.rows() == rows and evidence.backup() == backup, "no replay edit or backup")


def paired(call, exp, label, value):
    return group(label, [update(call, "note", exp.note, {"content": value}),
                         update(call, "note", exp.spare_note, {"content": value})])


def validate_partial(browser, main, page_named, evidence, call, setup):
    exp, profile = evidence.exp, evidence.profile
    body = paired(call, exp, "QA partial undo", "Первый откат 🪁")
    op = receipt(apply(profile, setup, call, body), body)["operation_id"]
    page = open_settings(browser, main, page_named)
    journal(page, op)
    enabled(control(page, "history-undo-operation"))
    undo(page, row=unit(page, "note", exp.spare_note))
    enabled(control(page, "history-undo-operation"), False)
    enabled(control(unit(page, "note", exp.note), "history-undo-record"))
    partial = re.compile("Group undo is unavailable after an individual undo|После одиночной отмены нельзя отменить всю операцию")
    text(page.get_by_text(partial), partial)
    changed = evidence.journal_units(op)
    require(len(changed) == 2 and sum(bool(r[2]) for r in changed) == 1
            and evidence.note(exp.note)[0][0] == "Первый откат 🪁" and evidence.note(exp.spare_note)[0][0] == evidence.group[0][4],
            "one partial recovery unit changed")
    control(page, "history-settings").click()


def validate_dependency(browser, main, page_named, evidence, call, setup):
    exp, profile = evidence.exp, evidence.profile
    body = group("QA task before new dependency", [update(call, "task", exp.task, {"notes_md": "Основа зависимости 🧩"})])
    op = receipt(apply(profile, setup, call, body), body)["operation_id"]
    page = open_settings(browser, main, page_named)
    journal(page, op)
    enabled(control(page, "history-undo-operation"))
    control(page, "history-undo-operation").click()
    later = group("QA new dependency", [create("checkbox", exp.dependent, {
        "task_uuid": exp.task, "parent_uuid": exp.checkbox, "text": "Новая зависимость 🪢"})])
    receipt(apply(profile, setup, call, later), later)
    before_attempt = evidence.operations()
    control(page, "confirm").click()
    text(control(page, "history-error").get_by_role("alert"), re.compile("conflict: Later changes prevent automatic undo"))
    task = unit(page, "task", exp.task)
    text(task.locator(".mcp-undo-state"), re.compile("^(Conflict|Конфликт)"))
    text(task.locator(".mcp-current pre").filter(has_text=re.compile(r"^Новая зависимость 🪢$")), "Новая зависимость 🪢")
    enabled(control(page, "history-undo-operation"), False)
    require(evidence.operations() == before_attempt and evidence.journal_units(op) == [("task", exp.task, None)],
            "dependency blocks whole undo")
    control(page, "history-settings").click()


def validate_conflict_and_revoke(browser, main, page_named, evidence, call, setup, token):
    exp, profile = evidence.exp, evidence.profile
    previous_note = evidence.note(exp.note)[0][0]
    body = paired(call, exp, "QA manual edit conflict", "После MCP 🌸")
    op = receipt(apply(profile, setup, call, body), body)["operation_id"]
    page = open_settings(browser, main, page_named)
    journal(page, op)
    enabled(control(page, "history-undo-operation"))
    control(page, "history-undo-operation").click()
    before_attempt = evidence.operations()
    manual_note(main)
    page.bring_to_front()
    control(page, "confirm").click()
    text(control(page, "history-error").get_by_role("alert"), re.compile("conflict: Later changes prevent automatic undo"))
    revision = unit(page, "note", exp.note)
    for column, value in (("before", previous_note), ("after", "После MCP 🌸"), ("current", MANUAL)):
        text(revision.locator(f".mcp-{column} pre").filter(has_text=re.compile(f"^{re.escape(value)}$")), value)
    enabled(control(page, "history-undo-operation"), False)
    require(evidence.operations() == before_attempt and evidence.note(exp.note)[0][0] == MANUAL
            and evidence.note(exp.spare_note)[0][0] == "После MCP 🌸", "stale group undo affected neither member")
    control(page, "history-settings").click()
    stale_review(page, main, exp, evidence)
    profile.attest(profile.db, profile.helper, setup, call)
    control(page, "disable").click()
    control(page, "confirm").click()
    control(page, "enable").wait_for()
    rights(page, "disabled")
    require(evidence.access() == (False, None, False), "fully disabled credential")
    deny_replay(profile, setup, token, body, endpoint_present=False)
    require(evidence.operations() == before_attempt and evidence.note(exp.note)[0][0] == MANUAL
            and evidence.note(exp.spare_note)[0][0] == "После MCP 🌸", "disabled replay revealed no receipt or mutation")
    journal(page, op)
    undo(page, row=unit(page, "note", exp.spare_note))
    require(evidence.note(exp.spare_note)[0][0] == evidence.group[0][4]
            and evidence.note(exp.note)[0][0] == MANUAL
            and len(evidence.operations()) == len(before_attempt) + 1 and evidence.operations()[-1][1] == "user_undo",
            "user recovery worked with MCP disabled")


def _assert_released(profile):
    roaming, _, runner = windows_roots()
    require(roaming == profile.roaming and runner == profile.runner_temp, "released helper provenance")
    profile.check_paths(profile.db, profile.helper)
    assert_executable_released(profile.helper)


def _interrupt_for_restart(owned, hidden_main, profile, setup, token, request):
    bridge = _Bridge(profile.helper, profile.endpoint, token)
    try:
        bridge.initialize()
        profile.attest(profile.db, profile.helper, setup, bridge.call)
        bridge.ping()
        require(not owned.main_visible(hidden_main), "original main still hidden")
        require(not bridge.process.stdin.closed and bridge.process.poll() is None,
                "live idle helper before interruption")
        owned.interrupt()
        bridge.wait_for_installer_exit(disconnected=True)
    finally:
        bridge.close()
    _assert_released(profile)
    deny_replay(profile, setup, token, request, endpoint_present=False)
    _no_existing_processes()


def run_installed_write(*, pw, installed_app, installed_bridge, db, tmp, fixture, app, page_named, staged_hash):
    stage = "I601"
    try:
        windows_roots()  # No standalone invocation or alternative profile.
        exp = prepare_experiment(db, tmp, installed_bridge, staged_hash, fixture)
        profile, evidence = exp.profile, Evidence(exp, fixture)
        with exp.sync_mode(tmp, fixture) as mode:
            evidence.server(mode, edited=False)
            stage = "I602"
            evidence.public(mode, edited=False)
            stage = "I616"
            evidence.unchanged_original()
            require(evidence.access() == (False, None, False) and not evidence.operations(), "fresh disabled experiment")
            with app(pw, installed_app, tmp, "mcp-write-first", expose_process=True) as (browser, proc):
                owned = OwnedWindows(proc, installed_app, tmp)
                main = page_named(browser, "index.html")
                page = open_settings(browser, main, page_named)
                scope(page, exp, fixture)
                control(page, "issue").click()
                rights(page, "read")
                read_token, setup = key_and_setup(page, profile)
                profile.validate(db, installed_bridge, setup)
                read_access = evidence.access()
                require(read_access[0] and uuid4(read_access[1]) and not read_access[2], "read-only grant")
                stage = "I603"
                with codex_client(tmp, setup, "keyboard_helper", read_token) as (call, inventory):
                    require(inventory() == READ_TOOLS, "read-only exact inventory")
                    profile.attest(db, installed_bridge, setup, call)
                    folders = call("list_note_folders", {}).get("structuredContent", {}).get("items", [])
                    require([r["uuid"] for r in folders] == [exp.folder], "only chosen Notes folder")
                    forbidden(call("get_record", {"kind": "note", "uuid": exp.private_note}))
                    forbidden(call("get_record", {"kind": "note", "uuid": fixture.note}))
                review_write(page, exp.folder).click()
                rights(page, "write")
                token, write_setup = key_and_setup(page, profile)
                require(setup == write_setup and token != read_token and evidence.access()[2]
                        and evidence.access()[1] != read_access[1], "distinct reviewed write credential")
                profile.validate(db, installed_bridge, setup)

                stage = "I604"
                main.bring_to_front()
                open_folder(main)
                text(card(main).locator(".note-card-preview"), evidence.group[0][4])
                standalone = open_standalone(browser, main, page_named)
                editor, selection_before = dirty_editor(standalone, evidence.group[0][4])
                hidden_main = owned.hide_main()
                with codex_client(tmp, setup, "keyboard_helper", token) as (call, inventory):
                    require(inventory() == READ_TOOLS | {"apply_changes"}, "only write tool added")
                    outside = group("QA denied closed subfolder", [create("note", exp.new_note, {
                        "folder_uuid": exp.closed_folder, "title": "Не разрешено", "content": "Закрыто 🔒"})])
                    forbidden(apply(profile, setup, call, outside))
                    require(not evidence.operations() and not evidence.note(exp.new_note), "denial left no records")
                    request = group("QA trusted edit 🌱", [update(call, kind, key, {column: after})
                                    for kind, key, _, column, _, after in evidence.group])
                    checkpoint = mode.events()
                    initial = receipt(apply(profile, setup, call, request), request)
                    operation = initial["operation_id"]
                    batch = evidence.affected | evidence.defaults
                    refusal(mode, checkpoint, batch)
                    require(not owned.main_visible(hidden_main) and evidence.content_matches("pending", edited=True),
                            "locally committed while the main window was hidden and push refused")
                    snapshot = evidence.rows(), evidence.backup()
                    same = receipt(apply(profile, setup, call, request), request, replayed=True)
                    require(same == {**initial, "replayed": True}, "same-process receipt replay")
                    single(evidence, operation, request, snapshot)
                    deny_replay(profile, setup, read_token, request, endpoint_present=True)
                    profile.attest(db, installed_bridge, setup, call)
                    single(evidence, operation, request, snapshot)
                stage = "I605"
                reject_stale_save(standalone, editor, selection_before)
                single(evidence, operation, request, snapshot)
                require(not owned.main_visible(hidden_main), "original main still hidden")
                text(card(main).locator(".note-card-preview"), evidence.group[0][5])
                text(main.get_by_test_id("mcp-activity"), "MCP · 1")

                stage = "I606"
                _interrupt_for_restart(owned, hidden_main, profile, setup, token, request)

            stage = "I607"
            require(today() == evidence.day, "restart crossed UTC day")
            profile.validate(db, installed_bridge, setup)
            with app(pw, installed_app, tmp, "mcp-write-restart", expose_process=True) as (browser, proc):
                owned = OwnedWindows(proc, installed_app, tmp)
                main = page_named(browser, "index.html")
                text(main.get_by_test_id("mcp-activity"), "MCP · 1")
                with codex_client(tmp, setup, "keyboard_helper", token) as (call, inventory):
                    require(inventory() == READ_TOOLS | {"apply_changes"}, "trusted inventory after restart")
                    replay = receipt(apply(profile, setup, call, request), request, replayed=True)
                    require(replay == {**initial, "replayed": True}, "durable receipt across restart")
                    single(evidence, operation, request, snapshot)

                    stage = "I608"
                    delivery(mode, evidence, main, batch, edited=True)
                    evidence.server(mode, edited=True)
                    stage = "I609"  # Real public JSON + HTML using the original in-memory tokens.
                    evidence.public(mode, edited=True)
                    evidence.unchanged_original()

                    stage = "I610"
                    mode.set_accepting(False)
                    checkpoint = mode.events()
                    page = open_settings(browser, main, page_named)
                    journal(page, operation)
                    undo(page)
                    refusal(mode, checkpoint, evidence.affected)
                    operation_rows = evidence.operations()
                    require(len(operation_rows) == 2 and operation_rows[1][1] == "user_undo"
                            and {row[2] for row in evidence.journal_units(operation)} == {operation_rows[1][0]},
                            "whole operation undone in one new entry")
                    delivery(mode, evidence, main, evidence.affected, edited=False)
                    evidence.server(mode, edited=False)
                    stage = "I611"
                    evidence.public(mode, edited=False)

                    stage = "I612"
                    mode.set_accepting(False)
                    control(page, "history-settings").click()
                    validate_partial(browser, main, page_named, evidence, call, setup)
                    stage = "I613"
                    validate_dependency(browser, main, page_named, evidence, call, setup)
                    stage = "I614"
                    validate_conflict_and_revoke(browser, main, page_named, evidence, call, setup, token)

                stage = "I615"
                owned.interrupt()
                deny_replay(profile, setup, token, request, endpoint_present=False)
                _no_existing_processes()
                _assert_released(profile)
                evidence.unchanged_original()
                require(evidence.backup() == snapshot[1] and evidence.access() == (False, None, False), "final isolated state")
        return True
    except Exception:
        raise RuntimeError("Windows installer acceptance failed at fixture " + stage) from None
