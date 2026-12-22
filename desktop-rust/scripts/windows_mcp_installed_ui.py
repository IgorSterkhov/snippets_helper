"""Visible controls in the actual installed app; no direct renderer invokes."""

import re

from windows_mcp_settings_smoke import validate_setup
from windows_mcp_write_profile import require


FOLDER = "MCP QA permitted"
PUBLIC_NOTE = "MCP QA public note"
DRAFT = "Локальный черновик 📝"
MANUAL = "Ручная правка 📌"
STANDALONE = "index.html?standalone=1&module=notes"
NOTES_TAB = '.tab-btn[data-tab-id="notes"]'


def text(locator, expected):
    from playwright.sync_api import expect

    expect(locator).to_have_text(expected, timeout=10000)


def enabled(locator, value=True):
    from playwright.sync_api import expect

    (expect(locator).to_be_enabled if value else expect(locator).to_be_disabled)(timeout=10000)


def control(page, name):
    return page.get_by_test_id("mcp-" + name)


def rights(page, access):
    labels = {
        "disabled": r"^(NO ACTIVE ACCESS|НЕТ АКТИВНОГО ДОСТУПА)$",
        "read": r"^(READ ONLY|ТОЛЬКО ЧТЕНИЕ)$",
        "write": r"^(READ \+ WRITE|ЧТЕНИЕ И ЗАПИСЬ)$",
    }
    text(control(page, "rights"), re.compile(labels[access]))


def open_settings(browser, main, page_named):
    main.bring_to_front()
    main.locator('.tab-btn[title="Settings"]').click()
    main.locator('.settings-tab-btn[data-tab-id="mcp"]').click()
    main.get_by_test_id("open-mcp-settings").click()
    page = page_named(browser, "mcp-settings.html")
    # Opening the separate protected window does not dismiss main Settings.
    main.bring_to_front()
    overlay = main.locator(".settings-overlay")
    overlay.locator(".settings-close-btn").click()
    overlay.wait_for(state="hidden")
    page.bring_to_front()
    control(page, "rights").wait_for()
    return page


def scope(page, exp, fixture):
    rights(page, "disabled")
    enable = control(page, "enable")
    enable.wait_for()
    for module in ("notes", "tasks", "snippets"):
        control(page, "module-" + module).check()
    page.locator(f'[data-testid="mcp-folder"][value="{fixture.folder}"]').uncheck()
    page.locator(f'[data-testid="mcp-folder"][value="{exp.folder}"]').check()
    require(not page.locator(f'[data-testid="mcp-folder"][value="{exp.closed_folder}"]').is_checked(),
            "closed folder not selected")
    enable.click()


def key_and_setup(page, profile):
    control(page, "token-reveal").click()
    token = control(page, "token").input_value()
    require(re.fullmatch(r"[a-f0-9]{64}", token) is not None, "one-time key")
    config = control(page, "setup").input_value()
    require(token not in config and validate_setup(config, profile.helper, profile.endpoint) == "keyboard_helper",
            "private installed setup")
    control(page, "token-hide").click()
    return token, config


def review_write(page, folder):
    control(page, "issue-write").click()
    review = page.locator("dialog[open] .mcp-review-scope")
    review.wait_for()
    modules = set(review.locator("p").inner_text().split(" · "))
    require(review.locator("ul li").count() == 1 and review.locator("ul li small").inner_text() == folder
            and modules in ({"Notes", "Tasks", "Snippets"}, {"Заметки", "Задачи", "Сниппеты"}),
            "review exact scope")
    return control(page, "confirm")


def open_standalone(browser, main, page_named):
    main.locator(NOTES_TAB).click(button="right")
    main.locator('button[data-action="open-module-window"]').click()
    return page_named(browser, STANDALONE)


def card(page, value=PUBLIC_NOTE):
    return page.locator(".note-card").filter(has=page.get_by_text(value, exact=True))


def open_folder(page, *, standalone=False):
    if not standalone:
        page.locator(NOTES_TAB).click()
    page.get_by_text(FOLDER, exact=True).and_(page.locator(".folder-name")).click()
    card(page).locator(".note-card-preview").wait_for()


def selection(editor):
    return editor.evaluate("el => [el.value,el.selectionStart,el.selectionEnd,el.selectionDirection,document.activeElement===el]")


def dirty_editor(page, baseline):
    page.bring_to_front()
    open_folder(page, standalone=True)
    card(page).locator(".note-card-title-text").click()
    page.locator(".note-toolbar").get_by_role("button", name="Edit", exact=True).click()
    editor = page.locator(".note-content-input")
    require(editor.input_value() == baseline, "dirty editor started at baseline")
    editor.fill(DRAFT)
    editor.press("Home")
    editor.press("Shift+ArrowRight")
    evidence = selection(editor)
    require(evidence[0] == DRAFT and evidence[1:3] == [0, 1] and evidence[-1], "selection before change")
    return editor, evidence


def reject_stale_save(page, editor, before):
    text(page.locator(".note-editor-conflict"), re.compile("changed elsewhere"))
    require(selection(editor) == before, "draft and cursor unchanged by agent notification")
    page.get_by_role("button", name="Save", exact=True).click()
    dialog = page.locator(".error-dialog-overlay")
    text(dialog.locator(".error-dialog-message"), "Failed to save note: Record changed since this editor opened")
    dialog.locator(".error-dialog-ok").click()
    dialog.wait_for(state="hidden")
    require(editor.input_value() == DRAFT, "draft still exists after rejected save")
    # Discard only the synthetic draft after proving preservation and refusal.
    page.locator(".note-actions").get_by_role("button", name="Cancel", exact=True).click()
    page.locator(".modal").filter(has_text="Discard unsaved note changes?").get_by_role(
        "button", name="Discard", exact=True).click()
    card(page).wait_for()


def manual_note(main):
    main.bring_to_front()
    open_folder(main)
    card(main).locator(".note-card-title-text").click()
    main.locator(".note-toolbar").get_by_role("button", name="Edit", exact=True).click()
    main.locator(".note-content-input").fill(MANUAL)
    main.get_by_role("button", name="Save", exact=True).click()
    text(card(main).locator(".note-card-preview"), MANUAL)


def stale_review(page, main, exp, evidence):
    from playwright.sync_api import TimeoutError as PlaywrightTimeout

    current = evidence.access()
    had_reveal = control(page, "token-reveal").is_visible()
    confirm = review_write(page, exp.folder)
    # Rename via a different native window while the actual protected modal
    # is open. The old ticket no longer describes the reviewed folder.
    main.bring_to_front()
    main.locator(NOTES_TAB).click()
    folder = main.get_by_text(FOLDER, exact=True).and_(main.locator(".folder-name"))
    folder.click(button="right")
    main.locator(".notes-folder-context-menu").get_by_role("button", name="Rename", exact=True).click()
    renamed = FOLDER + " (renamed)"
    modal = main.locator(".modal").filter(has=main.get_by_text("Edit Folder", exact=True))
    modal.locator(".modal-body input").fill(renamed)
    modal.get_by_role("button", name="Confirm", exact=True).click()
    main.get_by_text(renamed, exact=True).and_(main.locator(".folder-name")).wait_for()
    # Focus can retire the modal before its actual button can be clicked.
    # Either the protected UI denies the click with review_changed, or the
    # stale modal disappears in favor of a live view of the renamed folder.
    page.bring_to_front()
    if confirm.is_visible():
        try:
            confirm.click(timeout=2000)
        except PlaywrightTimeout:
            require(not confirm.is_visible(), "old review still actionable")
    confirm.wait_for(state="hidden")
    rights(page, "write")
    page.locator(".mcp-folders").get_by_text(renamed, exact=True).wait_for()
    error = control(page, "error")
    if error.is_visible():
        text(error, re.compile(r"saved scope or credential changed|Сохранённые разрешения или ключ изменились"))
    require(evidence.access() == current and not control(page, "token").is_visible()
            and (had_reveal or not control(page, "token-reveal").is_visible()), "stale review did not issue")
    review_write(page, exp.folder)
    text(page.locator("dialog[open] .mcp-review-scope li"), re.compile(re.escape(renamed)))
    control(page, "cancel").click()


def journal(page, operation):
    control(page, "history").click()
    page.locator(f'[data-testid="mcp-history-entry"][data-operation-id="{operation}"]').click()
    control(page, "history-revision").first.wait_for()


def unit(page, kind, uuid):
    return page.locator(f'[data-testid="mcp-history-revision"][data-target="{kind}:{uuid}"]')


def undo(page, *, row=None):
    action = control(page, "history-undo-operation") if row is None else control(row, "history-undo-record")
    enabled(action)
    action.click()
    control(page, "confirm").click()
    restored = re.compile(r"^Undo saved locally\.|^Отмена сохранена локально")
    text(page.get_by_role("status").filter(has_text=restored), restored)


def request_sync(main):
    main.bring_to_front()
    if main.locator(".sb-popup").is_visible():
        main.locator("#status-bar .sb-sync").click()
    main.wait_for_function("!document.querySelector('#status-bar .sb-dot-syncing')")
    main.locator("#status-bar .sb-sync").click()
    main.locator(".sb-popup").wait_for()
    main.locator("#status-bar .sb-sync").click()
    main.locator(".sb-popup").wait_for(state="hidden")
