"""Stage and observe the portable QA pair on a disposable hosted Windows runner.

No input paths, interactive actions, or production profile reads. This is
window/owner evidence, not a notification-area click or graceful shutdown test.
"""

import contextlib
import ctypes
from ctypes import wintypes
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import subprocess
import sys
import time


APP, HELPER = 'keyboard-helper-qa.exe', 'keyboard-helper-mcp.exe'
DASHBOARD_READY_TITLE = 'Keyboard Helper QA'
TRIPLE = 'x86_64-pc-windows-msvc'
STAGE = 'windows-portable-qa-pair'
WORK = 'windows-portable-qa-work'
RECEIPT = 'windows-portable-qa-evidence'
PREFIX = 'com.keyboard-helper.qa.'
UUID4 = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}')
USAGE = b'keyboard-helper-mcp: Usage: keyboard-helper-mcp --endpoint <local application endpoint>\n'
MAX_EXE = 200 * 1024 * 1024
STARTUP_SECONDS = 45
POLL_SECONDS = 0.1
HELPER_SECONDS = 5
HOST = {
    'GITHUB_ACTIONS': 'true', 'RUNNER_ENVIRONMENT': 'github-hosted',
    'RUNNER_OS': 'Windows', 'RUNNER_ARCH': 'X64', 'ImageOS': 'win22',
    'GITHUB_REPOSITORY': 'IgorSterkhov/snippets_helper', 'GITHUB_EVENT_NAME': 'push',
    'GITHUB_JOB': 'portable-pair', 'GITHUB_REF': 'refs/heads/qa/windows-portable',
    'GITHUB_RUN_ATTEMPT': '1',
}
# Only codes made from these literals may reach the Actions log or public annotations.
PAIR_PHASES = ('COPY', 'AFTER_HELPER', 'AFTER_APP', 'UPLOAD')
PAIR_FILE_CHECKS = ('PATH', 'LINKS', 'SIZE')
FAILURE_CODES = frozenset({
    'E_ARGS', 'E_BROWSER', 'E_BUILD_HELPER', 'E_BUILD_QA', 'E_BUILD_VOICE_FIXTURE',
    'E_DATABASE', 'E_EVIDENCE', 'E_HELPER', 'E_HOST', 'E_INTERNAL', 'E_OPT_IN',
    'E_PATH', 'E_PHASE', 'E_PREPARE_TOOL', 'E_PRODUCTION', 'E_PROFILE',
    'E_PYTHON_TESTS', 'E_RUST_CASE', 'E_STAGE', 'E_STARTUP', 'E_WINDOWS', 'E_WORK',
    'E_PAIR_IDENTICAL', 'E_PAIR_SIDECAR_MISMATCH', 'E_PAIR_APP_ALIAS', 'E_PAIR_HELPER_ALIAS',
    'E_PAIR_AFTER_APP_MISSING_APP', 'E_PAIR_AFTER_APP_MISSING_HELPER',
    'E_PAIR_AFTER_APP_EXTRA_FILE', 'E_PAIR_AFTER_APP_EXTRA_DIR',
    'E_PAIR_AFTER_APP_EXTRA_LOG', 'E_PAIR_AFTER_APP_EXTRA_WEBVIEW',
    *(f'E_PAIR_{role}_{reason}' for role in ('APP', 'HELPER', 'SIDECAR') for reason in PAIR_FILE_CHECKS),
    *(f'E_PAIR_{phase}_{role}_{reason}' for phase in PAIR_PHASES
      for role in ('APP', 'HELPER') for reason in PAIR_FILE_CHECKS),
    *(f'E_PAIR_{phase}_{reason}' for phase in PAIR_PHASES for reason in ('NAMES', 'HASH')),
})
RUST_CASES = (
    'agent::qa_profile::tests::refuses_existing_or_linked_roots',
    'agent::qa_profile::tests::refuses_sidecars_before_open',
    'agent::qa_profile::tests::refuses_aliased_database_before_open',
    'agent::qa_profile::tests::refuses_occupied_webview_directory_without_touching_its_contents',
    'agent::qa_profile::tests::independent_sessions',
    'agent::qa_profile::tests::snapshot_only_reads_seeded_rows_and_caps_multibyte_text',
    'agent::qa_profile::tests::windows_session_pins_private_directory_and_database',
    'agent::qa_profile::tests::qa_profile_real_write_recovery',
    'portable_qa::shell::tests::qa_shell_context_drops_production_windows_permissions_and_identity',
    'portable_qa::shell::tests::qa_shell_embedded_assets_require_the_dashboard_and_exact_protocol_request',
    'portable_qa::shell::tests::qa_shell_dashboard_uses_only_the_exact_local_document',
    'portable_qa::shell::tests::qa_shell_dashboard_visibility_and_storage_are_explicit',
    'portable_qa::shell::tests::qa_shell_rejects_argument_and_browser_environment_overrides',
    'portable_qa::shell::tests::qa_shell_exit_closes_a_real_runtime',
    'commands::agent::tests::qa_open_settings_requires_dashboard_label_and_exact_origin_and_document',
    'commands::agent::tests::settings_document_excludes_ota_frames_fragments_and_queries',
    'commands::agent::tests::config_is_unavailable_until_absolute_packaged_sibling_exists',
    'commands::agent::tests::native_settings_and_credential_wire_responses_are_not_channel_objects',
)


class Refused(RuntimeError):
    pass


def require(condition, code):
    if not condition:
        raise Refused(code)


def absent(path):
    try:
        path.lstat()
    except FileNotFoundError:
        return True
    return False


def reject_redirect(info, code):
    require(not stat.S_ISLNK(info.st_mode) and not
            (getattr(info, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT), code)


def checked_path(path, code, *, directory=False, links=(1,), allow_missing_leaf=False):
    """Reject nonlocal paths, redirects, alternate streams, and file aliases."""
    require(path.is_absolute() and '..' not in path.parts, code)
    if os.name == 'nt':
        require(re.fullmatch(r'[A-Za-z]:\\', path.anchor) is not None
                and all(':' not in part for part in path.parts[1:]), code)
    try:
        for component in (*reversed(path.parents), path):
            info = component.lstat()
            reject_redirect(info, code)
            if component != path or directory:
                require(stat.S_ISDIR(info.st_mode), code)
            else:
                require(stat.S_ISREG(info.st_mode), code)
                info = component.stat()
                require(info.st_nlink > 0 and (links is None or info.st_nlink in links), code)
        require(path.resolve(strict=True) == path, code)
        return info
    except OSError as error:
        if allow_missing_leaf and component == path and isinstance(error, FileNotFoundError):
            # Only a missing leaf is transient. A live or dangling link
            # still exists according to lstat, and the parent must remain valid.
            try:
                if absent(path):
                    checked_path(path.parent, code, directory=True)
                    return None
            except OSError:
                pass
        raise Refused(code) from None


def cargo_alias(path, package, code):
    # Cargo may hard-link its public executable name to the compiler output.
    # A staged payload is a fresh file; only the two known source targets get
    # this exception and both names must point at the same file.
    crate = path.stem.replace('-', '_')
    deps, build = path.parent / 'deps', path.parent / 'build' / package
    candidates = []
    if not absent(deps):
        checked_path(deps, code, directory=True)
        # In the legacy deps layout MSVC omits the hash for local binaries.
        # The exact compiler name is only a candidate; require samefile below.
        candidates.extend(entry for entry in deps.iterdir()
                          if re.fullmatch(rf'{crate}(?:-[0-9a-f]{{16}})?\.exe', entry.name))
    if not absent(build):
        checked_path(build, code, directory=True)
        for variant in build.iterdir():
            if re.fullmatch(r'[0-9a-f]{16}', variant.name):
                checked_path(variant, code, directory=True)
                out = variant / 'out'
                if not absent(out):
                    checked_path(out, code, directory=True)
                    binary = out / (crate + '.exe')
                    if not absent(binary):
                        candidates.append(binary)
    matches = 0
    for candidate in candidates:
        checked_path(candidate, code, links=(1, 2))
        matches += candidate.samefile(path)
    require(matches == 1, code)


def digest(path, role, *, cargo_package=None):
    info = checked_path(path, f'E_PAIR_{role}_PATH', links=None)
    require(info.st_nlink in ((1, 2) if cargo_package else (1,)), f'E_PAIR_{role}_LINKS')
    require(0 < info.st_size <= MAX_EXE, f'E_PAIR_{role}_SIZE')
    if info.st_nlink == 2:
        cargo_alias(path, cargo_package, f'E_PAIR_{role}_ALIAS')
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def sources(checkout):
    native = checkout / 'desktop-rust/src-tauri'
    app = native / 'target' / TRIPLE / 'debug' / APP
    helper = native / 'target/mcp-bridge-target' / TRIPLE / 'debug' / HELPER
    staged_helper = native / 'binaries' / f'keyboard-helper-mcp-{TRIPLE}.exe'
    original = (digest(app, 'APP', cargo_package='keyboard-helper'),
                digest(helper, 'HELPER', cargo_package='keyboard-helper-mcp'))
    require(original[0] != original[1], 'E_PAIR_IDENTICAL')
    require(original[1] == digest(staged_helper, 'SIDECAR'), 'E_PAIR_SIDECAR_MISMATCH')
    return (app, helper), original


def after_app_name_error(stage, names):
    # Diagnostic only. Do not follow, read, remove or disclose unexpected entries.
    if APP not in names:
        return 'E_PAIR_AFTER_APP_MISSING_APP'
    if HELPER not in names:
        return 'E_PAIR_AFTER_APP_MISSING_HELPER'
    if len(names) == 3:
        name, = names - {APP, HELPER}
        try:
            info = (stage / name).lstat()
        except OSError:
            return 'E_PAIR_AFTER_APP_NAMES'
        reject_redirect(info, 'E_PAIR_AFTER_APP_NAMES')
        if stat.S_ISDIR(info.st_mode):
            if name.casefold() == (APP + '.WebView2').casefold():
                return 'E_PAIR_AFTER_APP_EXTRA_WEBVIEW'
            return 'E_PAIR_AFTER_APP_EXTRA_DIR'
        if stat.S_ISREG(info.st_mode):
            if name.casefold() == 'debug.log':
                return 'E_PAIR_AFTER_APP_EXTRA_LOG'
            return 'E_PAIR_AFTER_APP_EXTRA_FILE'
    return 'E_PAIR_AFTER_APP_NAMES'


def checked_pair(stage, original, phase):
    checked_path(stage, 'E_STAGE', directory=True)
    names = {path.name for path in stage.iterdir()}
    if names != {APP, HELPER}:
        raise Refused(after_app_name_error(stage, names) if phase == 'AFTER_APP' else f'E_PAIR_{phase}_NAMES')
    current = digest(stage / APP, f'{phase}_APP'), digest(stage / HELPER, f'{phase}_HELPER')
    require(current == original, f'E_PAIR_{phase}_HASH')


def clean_profiles(roaming, local):
    for parent in (roaming, local):
        for name in ('keyboard-helper', 'com.keyboard-helper.app'):
            require(absent(parent / name), 'E_PRODUCTION')
    profiles = [path for path in local.iterdir() if path.name.casefold().startswith(PREFIX)]
    require(not any(path.name.casefold().startswith(PREFIX) for path in roaming.iterdir()), 'E_PROFILE')
    return profiles


def profile_identity(roaming, local, *, pending=False):
    candidates = clean_profiles(roaming, local)
    if pending and not candidates:
        return None, None
    require(len(candidates) == 1, 'E_PROFILE')
    profile, = candidates
    require(profile.name.startswith(PREFIX) and UUID4.fullmatch(profile.name[len(PREFIX):]), 'E_PROFILE')
    checked_path(profile, 'E_PROFILE', directory=True)
    # Windows lstat can report zero identifiers; stat obtains real identity.
    info = profile.stat()
    require(info.st_ino > 0, 'E_PROFILE')
    return profile, (profile.name, str(info.st_dev), str(info.st_ino))


def browser_ready(profile):
    webview = profile / 'webview'
    if absent(webview):
        return False
    checked_path(webview, 'E_BROWSER', directory=True)
    browser = webview / 'EBWebView'
    if absent(browser):
        return False
    checked_path(browser, 'E_BROWSER', directory=True)
    # WebView2 creates EBWebView. Require real non-empty data, but do not
    # depend on an exact browser version's filenames or files written on exit.
    dirs = [(browser, 0)]
    examined = 0
    while dirs:
        directory, depth = dirs.pop()
        for entry in directory.iterdir():
            examined += 1
            require(examined <= 256, 'E_BROWSER')
            try:
                info = entry.lstat()
            except FileNotFoundError:  # Transient WebView2 file, not evidence.
                continue
            directory_entry = stat.S_ISDIR(info.st_mode)
            reject_redirect(info, 'E_BROWSER')
            # A Windows lstat can report zero links. Still reject a known
            # alias and let checked_path confirm link count with stat.
            require(directory_entry or (stat.S_ISREG(info.st_mode) and info.st_nlink <= 1), 'E_BROWSER')
            info = checked_path(entry, 'E_BROWSER', directory=directory_entry, allow_missing_leaf=True)
            if info is None:
                continue  # Not evidence. If nothing is ready, observe polls again.
            if directory_entry:
                if depth < 1:
                    dirs.append((entry, depth + 1))
            elif info.st_size > 0:
                return True
    return False


def check_database(profile):
    db = profile / 'qa.sqlite3'
    require(0 < checked_path(db, 'E_DATABASE').st_size <= 16 * 1024 * 1024, 'E_DATABASE')
    require(all(absent(db.with_name(db.name + suffix)) for suffix in ('-wal', '-shm', '-journal')), 'E_DATABASE')
    try:
        # Startup has already committed the fixture. Never create or update a
        # DB or its sidecars, or trust application-defined SQLite schema functions.
        with contextlib.closing(sqlite3.connect(db.as_uri() + '?mode=ro&immutable=1', uri=True)) as conn:
            conn.execute('PRAGMA trusted_schema = OFF')
            conn.execute('PRAGMA query_only = ON')
            checks = (
                ('SELECT f.name, p.name, f.sync_status FROM note_folders f '
                 'LEFT JOIN note_folders p ON f.parent_id=p.id ORDER BY f.parent_id IS NOT NULL',
                 [('QA · Заметки', None, 'pending'), ('QA · Закрытая', 'QA · Заметки', 'pending')]),
                ('SELECT f.name, n.title, n.content, n.sync_status FROM notes n '
                 'JOIN note_folders f ON n.folder_id=f.id ORDER BY f.parent_id IS NOT NULL',
                 [('QA · Заметки', 'QA · Пример заметки', 'Учебная заметка для чтения и редактирования 🧪', 'pending'),
                  ('QA · Закрытая', 'QA · Закрытая заметка',
                   'Учебная проверка: доступ к родителю не открывает дочернюю папку.', 'pending')]),
                ('SELECT name, value, sync_status FROM shortcuts',
                 [('QA · Пример сниппета', 'Учебный текст без команды.', 'pending')]),
                ('SELECT title, notes_md, sync_status FROM tasks',
                 [('QA · Пример задачи', 'Проверить синтетическую заметку и вернуть исходный текст.', 'pending')]),
                ("SELECT setting_value FROM app_settings WHERE setting_key='ui_language'", [('ru',)]),
                ("SELECT 1 FROM app_settings WHERE setting_key GLOB 'sync_*' "
                 "AND setting_key != 'tasks_sync_backfill_v1'", []),
            )
            for query, expected in checks:
                require(conn.execute(query).fetchmany(len(expected) + 1) == expected, 'E_DATABASE')
            require(conn.execute('SELECT count(*) FROM notes').fetchone() == (2,), 'E_DATABASE')
            profiles = conn.execute('SELECT singleton,profile_uuid FROM agent_local_profile').fetchmany(2)
            require(len(profiles) == 1 and profiles[0][0] == 1 and isinstance(profiles[0][1], str)
                    and UUID4.fullmatch(profiles[0][1]), 'E_DATABASE')
            # Pristine settings have no grant or access row; don't retrieve secrets.
            for table in ('agent_mcp_access', 'agent_mcp_write_grant', 'agent_operations',
                          'agent_owner_bindings', 'agent_backups', 'sync_cursor_context'):
                require(conn.execute(f'SELECT 1 FROM {table} LIMIT 1').fetchone() is None, 'E_DATABASE')
    except sqlite3.Error:
        raise Refused('E_DATABASE') from None


def observe(windows, child, roaming, local):
    failure = 'E_WINDOWS'
    deadline = time.monotonic() + STARTUP_SECONDS
    while time.monotonic() < deadline:
        require(child.poll() is None, 'E_STARTUP')
        profile, identity = profile_identity(roaming, local, pending=True)
        owned = [row for row in windows.windows(child.pid) if row[0] == child.pid]
        # Tauri runtime overrides the Tao class for its normal window. The
        # final title is set only when the embedded dashboard renders a snapshot.
        main = sum(visible and kind == 'Tauri Window' and title == DASHBOARD_READY_TITLE
                   for _, kind, title, visible in owned)
        trays = sum(kind == 'tray_icon_app' for _, kind, _, _ in owned)
        if main == trays == 1:
            failure = 'E_PROFILE'
            if profile is not None:
                failure = 'E_BROWSER'
                if browser_ready(profile):
                    check_database(profile)
                    require(child.poll() is None, 'E_STARTUP')
                    return identity
        else:
            failure = 'E_WINDOWS'
        time.sleep(POLL_SECONDS)
    raise Refused(failure)


def approved_push(env, runner):
    require(env.get('KH_PORTABLE_QA_APPROVED') == 'true', 'E_OPT_IN')
    # GitHub expression contains() is case-insensitive. Recheck the exact
    # marker on the head commit from its local event file without printing it.
    path = Path(env.get('GITHUB_EVENT_PATH', ''))
    require(path.name == 'event.json' and runner in path.parents, 'E_OPT_IN')
    require(checked_path(path, 'E_OPT_IN').st_size <= 8 * 1024 * 1024, 'E_OPT_IN')
    try:
        event = json.loads(path.read_bytes())
        head = event['head_commit']
        require(event['ref'] == HOST['GITHUB_REF'] and head['id'] == env['GITHUB_SHA']
                and isinstance(head['message'], str) and '[portable-qa]' in head['message'], 'E_OPT_IN')
    except (ValueError, KeyError, TypeError):
        raise Refused('E_OPT_IN') from None


def native_step(args, cwd, env, code, *, case=None):
    """One raw witness channel; discard other child diagnostics before the shell sees them."""
    python_tests = code == 'E_PYTHON_TESTS'
    try:
        done = subprocess.run([str(arg) for arg in args], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE if case is not None else subprocess.DEVNULL,
                              stderr=subprocess.PIPE if python_tests else subprocess.DEVNULL)
    except OSError:
        raise Refused(code) from None
    require(done.returncode == 0, code)
    if case is not None:
        lines = done.stdout.splitlines()
        require(f'test {case} ... ok'.encode('ascii') in lines and
                any(re.match(rb'test result: ok\. 1 passed; 0 failed; 0 ignored;', line) for line in lines), code)
    elif python_tests:
        lines = done.stderr.splitlines()
        require(b'OK' in lines and any(re.match(rb'Ran [1-9][0-9]* tests? in ', line) for line in lines), code)


def prepare(env, checkout, runner, profile_home, system):
    python = Path(sys.executable)
    cargo = profile_home / '.cargo/bin/cargo.exe'
    for tool in (python, cargo):
        checked_path(tool, 'E_PREPARE_TOOL', links=None)
        require(not tool.is_relative_to(checkout) and not tool.is_relative_to(runner), 'E_PREPARE_TOOL')
    native = checkout / 'desktop-rust/src-tauri'
    scripts = checkout / 'desktop-rust/scripts'
    checked_path(native, 'E_PREPARE_TOOL', directory=True)
    require(absent(native / 'target'), 'E_PREPARE_TOOL')
    binaries = native / 'binaries'
    if not absent(binaries):
        checked_path(binaries, 'E_BUILD_VOICE_FIXTURE', directory=True)
    for script in ('test_windows_portable_smoke.py', 'build_mcp_bridge.py'):
        checked_path(scripts / script, 'E_PREPARE_TOOL')
    # The existing helper builder starts cargo by name. Give it a fixed cwd
    # outside the checkout and ensure no earlier CreateProcess candidate can
    # beat the checked hosted Cargo proxy. All other launches use full paths.
    require(all(absent(directory / 'cargo.exe') for directory in
                (python.parent, runner, system / 'System32', system / 'System', system)), 'E_PREPARE_TOOL')
    build_env = dict(env)
    build_env['PATH'] = os.pathsep.join(filter(None, (str(cargo.parent), env.get('PATH', ''))))
    build_env['CARGO_HOME'] = str(cargo.parent.parent)
    build_env['CARGO_TARGET_DIR'] = str(native / 'target')
    build_env.pop('CARGO_PROFILE_DEV_DEBUG_ASSERTIONS', None)
    py = [python, '-I', '-B']
    for flag in ([], ['-O']):
        native_step([*py, *flag, scripts / 'test_windows_portable_smoke.py'], runner, build_env, 'E_PYTHON_TESTS')
    native_step([*py, scripts / 'build_mcp_bridge.py', '--target', TRIPLE], runner, build_env, 'E_BUILD_HELPER')
    checked_path(binaries, 'E_BUILD_VOICE_FIXTURE', directory=True)
    for voice in ('whisper-server', 'llama-server'):
        # Build-only fixtures. Neither voice sidecar is staged or executed.
        try:
            with (binaries / f'{voice}-{TRIPLE}.exe').open('xb'):
                pass
        except OSError:
            raise Refused('E_BUILD_VOICE_FIXTURE') from None
    common = ['--locked', '--target', TRIPLE, '--features', 'portable-qa,tauri/custom-protocol']
    native_step([cargo, 'build', *common, '--bin', 'keyboard-helper-qa'], native,
                build_env | {'CARGO_PROFILE_DEV_DEBUG_ASSERTIONS': 'false'}, 'E_BUILD_QA')
    for case in RUST_CASES:
        native_step([cargo, 'test', *common, '--lib', case, '--', '--exact'], native, build_env, 'E_RUST_CASE', case=case)


def hosted(env, platform):
    return platform == 'win32' and all(env.get(key) == value for key, value in HOST.items())


def execute(env, platform, checkout, factory):
    require(hosted(env, platform), 'E_HOST')
    run_id, sha = env.get('GITHUB_RUN_ID', ''), env.get('GITHUB_SHA', '')
    require(re.fullmatch(r'[1-9][0-9]{0,19}', run_id) and re.fullmatch(r'[0-9a-f]{40}', sha), 'E_HOST')
    phase = env.get('KH_PORTABLE_QA_PHASE', 'smoke')
    require(phase in ('prepare', 'smoke', 'verify-upload'), 'E_PHASE')
    runner = checkout.parent.parent / '_temp'
    require(Path(env.get('GITHUB_WORKSPACE', '')) == checkout and Path(env.get('RUNNER_TEMP', '')) == runner, 'E_PATH')
    for directory in (checkout, runner):
        checked_path(directory, 'E_PATH', directory=True)

    windows = factory()
    roaming, local, profile_home, system = windows.known_roots()
    for directory in (roaming, local, profile_home, system):
        checked_path(directory, 'E_PATH', directory=True)
    require(roaming != local and roaming.is_relative_to(profile_home) and local.is_relative_to(profile_home)
            and not any(runner.is_relative_to(root) for root in (profile_home, system)), 'E_PATH')

    if phase == 'prepare':
        require(not clean_profiles(roaming, local), 'E_PROFILE')
        prepare(env, checkout, runner, profile_home, system)
        return

    stage, receipt = runner / STAGE, runner / RECEIPT
    paths, original = sources(checkout)

    def evidence(identity):
        return ('\n'.join(('portable-qa-v2', run_id, sha, *original, *identity)) + '\n').encode('ascii')

    if phase == 'verify-upload':
        approved_push(env, runner)
        info = checked_path(receipt, 'E_EVIDENCE')
        _, current = profile_identity(roaming, local)
        expected = evidence(current)
        require(info.st_size == len(expected) and receipt.read_bytes() == expected, 'E_EVIDENCE')
        checked_pair(stage, original, 'UPLOAD')
        return

    require(not clean_profiles(roaming, local), 'E_PROFILE')
    require(absent(stage) and absent(receipt), 'E_STAGE')
    work = runner / WORK
    require(absent(work), 'E_WORK')
    stage.mkdir(exist_ok=False)
    checked_path(stage, 'E_STAGE', directory=True)
    for source, name in zip(paths, (APP, HELPER)):
        with source.open('rb') as inp, (stage / name).open('xb') as out:
            shutil.copyfileobj(inp, out, length=1024 * 1024)
    checked_pair(stage, original, 'COPY')
    child_env = {'SystemRoot': str(system), 'WINDIR': str(system), 'USERPROFILE': str(profile_home)}
    require(windows.helper_usage(stage / HELPER, child_env) == (1, b'', USAGE), 'E_HELPER')
    checked_pair(stage, original, 'AFTER_HELPER')
    require(not clean_profiles(roaming, local), 'E_PROFILE')
    # Relative runtime output must not land beside the two files for upload.
    # Launch the tested EXE itself; never clean up or filter the staged pair.
    scratch = work / 'temp'
    try:
        for directory in (work, scratch):
            directory.mkdir(exist_ok=False)
            checked_path(directory, 'E_WORK', directory=True)
    except OSError:
        raise Refused('E_WORK') from None
    app_env = child_env | {'APPDATA': str(roaming), 'LOCALAPPDATA': str(local),
                           'TMP': str(scratch), 'TEMP': str(scratch)}
    child = windows.spawn(stage / APP, app_env, cwd=work)
    try:
        observed = observe(windows, child, roaming, local)
    finally:
        # This is Popen's process handle, not a PID lookup or taskkill by name.
        if child.poll() is None:
            child.kill()
        child.wait(timeout=10)
    _, current = profile_identity(roaming, local)
    require(current == observed, 'E_PROFILE')
    checked_pair(stage, original, 'AFTER_APP')
    with receipt.open('xb') as stream:
        stream.write(evidence(observed))


class Windows:
    @staticmethod
    def known_roots():
        known_folder = ctypes.WinDLL('shell32').SHGetFolderPathW
        known_folder.argtypes = [wintypes.HWND, ctypes.c_int, wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR]
        known_folder.restype = ctypes.c_long
        windows_dir = ctypes.WinDLL('kernel32').GetWindowsDirectoryW
        windows_dir.argtypes = [wintypes.LPWSTR, wintypes.UINT]
        windows_dir.restype = wintypes.UINT
        buffer = ctypes.create_unicode_buffer(32768)
        roots = []
        for code in (26, 28, 40):  # Roaming AppData, Local AppData, user home.
            require(known_folder(None, code, None, 0, buffer) == 0, 'E_PATH')
            roots.append(Path(buffer.value))
        require(0 < windows_dir(buffer, len(buffer)) < len(buffer), 'E_PATH')
        return *roots, Path(buffer.value)

    @staticmethod
    def available_bytes(stream):
        import msvcrt

        peek = ctypes.WinDLL('kernel32', use_last_error=True).PeekNamedPipe
        peek.argtypes = [wintypes.HANDLE, wintypes.LPVOID, wintypes.DWORD, wintypes.LPVOID,
                         ctypes.POINTER(wintypes.DWORD), wintypes.LPVOID]
        peek.restype = wintypes.BOOL
        count = wintypes.DWORD()
        if peek(msvcrt.get_osfhandle(stream.fileno()), None, 0, None, ctypes.byref(count), None):
            return count.value
        if ctypes.get_last_error() == 109:  # ERROR_BROKEN_PIPE: all writers closed.
            return None
        raise Refused('E_HELPER')

    @classmethod
    def helper_usage(cls, path, env):
        deadline = time.monotonic() + HELPER_SECONDS
        read_until = deadline - min(0.5, HELPER_SECONDS / 5)
        try:
            child = subprocess.Popen([str(path)], cwd=path.parent, env=env, stdin=subprocess.DEVNULL,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0,
                                     creationflags=subprocess.CREATE_NO_WINDOW)
            with child.stdout, child.stderr:
                try:
                    outputs = [bytearray(), bytearray()]
                    while time.monotonic() < read_until:
                        closed = 0
                        for stream, output, limit in zip((child.stdout, child.stderr), outputs, (0, len(USAGE))):
                            count = cls.available_bytes(stream)
                            if count is None:
                                closed += 1
                            elif count:
                                require(count <= limit - len(output), 'E_HELPER')
                                # One reader only: consume exactly the bytes already in the pipe.
                                data = stream.read(count)
                                require(len(data) == count, 'E_HELPER')
                                output.extend(data)
                        code = child.poll()
                        if closed == 2 and code is not None:
                            return code, bytes(outputs[0]), bytes(outputs[1])
                        time.sleep(max(0, min(POLL_SECONDS, read_until - time.monotonic())))
                    raise Refused('E_HELPER')
                finally:
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=max(0, deadline - time.monotonic()))
        except (OSError, subprocess.TimeoutExpired):
            raise Refused('E_HELPER') from None

    @staticmethod
    def spawn(path, env, *, cwd):
        try:
            return subprocess.Popen([str(path)], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except OSError:
            raise Refused('E_STARTUP') from None

    @staticmethod
    def windows(pid):
        user = ctypes.WinDLL('user32')
        callback = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

        def bind(name, result, *args):
            fn = getattr(user, name)
            fn.restype, fn.argtypes = result, args
            return fn

        enum = bind('EnumWindows', wintypes.BOOL, callback, wintypes.LPARAM)
        owner = bind('GetWindowThreadProcessId', wintypes.DWORD, wintypes.HWND, ctypes.POINTER(wintypes.DWORD))
        get_class = bind('GetClassNameW', ctypes.c_int, wintypes.HWND, wintypes.LPWSTR, ctypes.c_int)
        get_title = bind('GetWindowTextW', ctypes.c_int, wintypes.HWND, wintypes.LPWSTR, ctypes.c_int)
        visible = bind('IsWindowVisible', wintypes.BOOL, wintypes.HWND)
        windows = []

        @callback
        def visit(hwnd, _):
            process = wintypes.DWORD()
            if owner(hwnd, ctypes.byref(process)) and process.value == pid:
                klass, title = ctypes.create_unicode_buffer(256), ctypes.create_unicode_buffer(256)
                if get_class(hwnd, klass, len(klass)):
                    get_title(hwnd, title, len(title))
                    if owner(hwnd, ctypes.byref(process)) and process.value == pid:
                        windows.append((pid, klass.value, title.value, bool(visible(hwnd))))
            return True

        require(enum(visit, 0), 'E_WINDOWS')
        return windows


def main():
    code = 'E_INTERNAL'
    try:
        require(len(sys.argv) == 1, 'E_ARGS')
        execute(os.environ, sys.platform, Path(__file__).absolute().parents[2], Windows)
    except Refused as failure:
        if len(failure.args) == 1 and type(failure.args[0]) is str and failure.args[0] in FAILURE_CODES:
            code = failure.args[0]
    except Exception:
        pass  # Unexpected errors stay redacted.
    else:
        print('PORTABLE_QA_OK')
        return 0
    print(code, file=sys.stderr)
    if hosted(os.environ, sys.platform):
        print(f'::error title=Windows portable QA::{code}')
    return 1


if __name__ == '__main__':
    sys.exit(main())
