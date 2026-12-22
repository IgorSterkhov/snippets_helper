"""Real file/database checks with a synthetic Windows process boundary."""

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name('windows_portable_smoke.py')
APP, HELPER = 'keyboard-helper-qa.exe', 'keyboard-helper-mcp.exe'
PROFILE = 'com.keyboard-helper.qa.12345678-9abc-4def-8123-456789abcdef'
USAGE = b'keyboard-helper-mcp: Usage: keyboard-helper-mcp --endpoint <local application endpoint>\n'


class PollClock:
    """Keep simulated process deadlines independent of real NTFS and scheduler delays."""
    now = 0.0
    late_by = 0.0

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        if seconds <= 0:
            raise AssertionError('polling must make progress')
        self.now += seconds + self.late_by


class Child:
    pid = 437

    def __init__(self):
        self.dead = False
        self.kills = 0

    def poll(self):
        return 1 if self.dead else None

    def kill(self):
        self.kills += 1
        self.dead = True

    def wait(self, *, timeout):
        if not self.dead or not 0 < timeout <= 10:
            raise RuntimeError('invalid cleanup')
        return 1


class PackagingTest(unittest.TestCase):
    def setUp(self):
        self.assertTrue(SCRIPT.is_file(), 'portable smoke implementation has not been added')
        spec = importlib.util.spec_from_file_location('portable_smoke', SCRIPT)
        self.smoke = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.smoke)
        root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        runner = root / '_work'
        self.checkout = runner / 'snippets_helper' / 'snippets_helper'
        self.temp = runner / '_temp'
        self.stage = self.temp / 'windows-portable-qa-pair'
        self.profile_home = root / 'User'
        self.system = root / 'Windows'
        self.roaming = self.profile_home / 'AppData' / 'Roaming'
        self.local = self.profile_home / 'AppData' / 'Local'
        self.profile = self.local / PROFILE
        self.db = self.profile / 'qa.sqlite3'
        self.event_file = self.temp / 'event.json'
        native = self.checkout / 'desktop-rust/src-tauri'
        self.app = native / 'target/x86_64-pc-windows-msvc/debug' / APP
        self.helper = native / 'target/mcp-bridge-target/x86_64-pc-windows-msvc/debug' / HELPER
        self.sibling = native / 'binaries/keyboard-helper-mcp-x86_64-pc-windows-msvc.exe'
        for directory in (self.temp, self.roaming, self.local, self.system):
            directory.mkdir(parents=True)
        for path, content in ((self.app, b'fresh app'), (self.helper, b'matching helper'),
                              (self.sibling, b'matching helper')):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
        self.env = {
            'GITHUB_ACTIONS': 'true', 'RUNNER_ENVIRONMENT': 'github-hosted',
            'RUNNER_OS': 'Windows', 'RUNNER_ARCH': 'X64', 'ImageOS': 'win22',
            'GITHUB_REPOSITORY': 'IgorSterkhov/snippets_helper', 'GITHUB_EVENT_NAME': 'push',
            'GITHUB_JOB': 'portable-pair', 'GITHUB_REF': 'refs/heads/qa/windows-portable',
            'GITHUB_RUN_ATTEMPT': '1', 'GITHUB_RUN_ID': '13579', 'GITHUB_SHA': '1' * 40,
            'GITHUB_WORKSPACE': str(self.checkout), 'RUNNER_TEMP': str(self.temp),
            'GITHUB_EVENT_PATH': str(self.event_file), 'KH_PORTABLE_QA_APPROVED': 'true',
            'WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS': 'discard', 'KEYBOARD_HELPER_MCP_TOKEN': 'fake',
            'USERPROFILE': 'discard', 'LOCALAPPDATA': 'discard', 'TAURI_CONFIG': 'discard',
        }
        self.event('[portable-qa]')
        self.child = Child()
        self.observed = [(437, 'Tauri Window', 'Keyboard Helper QA', True),
                         (437, 'tray_icon_app', '', False)]
        self.make_profile = self.seed_db
        self.helper_result = 1, b'', USAGE
        self.touched = []
        self.clock = PollClock()
        self.enterContext(patch.multiple(self.smoke, time=self.clock, STARTUP_SECONDS=0.25))

    def event(self, message):
        self.event_file.write_text(json.dumps({
            'ref': 'refs/heads/qa/windows-portable', 'head_commit': {'id': '1' * 40, 'message': message},
        }), encoding='utf-8')

    def execute(self, *, platform='win32'):
        self.smoke.execute(self.env, platform, self.checkout, lambda: self)

    def rejects(self, code, **kwargs):
        with self.assertRaisesRegex(self.smoke.Refused, '^' + code + '$'):
            self.execute(**kwargs)

    def known_roots(self):
        self.touched.append('roots')
        return self.roaming, self.local, self.profile_home, self.system

    def check_launch(self, path, env, name):
        self.assertEqual(path, self.stage / name)
        self.assertEqual(env, {'SystemRoot': str(self.system), 'WINDIR': str(self.system),
                               'USERPROFILE': str(self.profile_home)})

    def helper_usage(self, path, env):
        self.check_launch(path, env, HELPER)
        self.touched.append('helper')
        return self.helper_result

    def spawn(self, path, env, *, cwd):
        self.assertEqual(path, self.stage / APP)
        self.assertEqual(cwd, self.temp / 'windows-portable-qa-work')
        self.touched.append('child')
        self.make_profile()
        return self.child

    def windows(self, pid):
        self.assertEqual(pid, 437)
        return self.observed

    def seed_db(self):
        browser = self.profile / 'webview' / 'EBWebView'
        browser.mkdir(parents=True)
        (browser / 'browser-state').write_bytes(b'synthetic')
        with contextlib.closing(sqlite3.connect(self.db)) as conn, conn:
            conn.executescript('''
                CREATE TABLE note_folders(id PRIMARY KEY, parent_id, name, sync_status);
                INSERT INTO note_folders VALUES (1,NULL,'QA · Заметки','pending'), (2,1,'QA · Закрытая','pending');
                CREATE TABLE notes(folder_id, title, content, sync_status);
                INSERT INTO notes VALUES (1,'QA · Пример заметки','Учебная заметка для чтения и редактирования 🧪','pending'),
                                         (2,'QA · Закрытая заметка','Учебная проверка: доступ к родителю не открывает дочернюю папку.','pending');
                CREATE TABLE shortcuts(name, value, sync_status);
                INSERT INTO shortcuts VALUES ('QA · Пример сниппета','Учебный текст без команды.','pending');
                CREATE TABLE tasks(title, notes_md, sync_status);
                INSERT INTO tasks VALUES ('QA · Пример задачи','Проверить синтетическую заметку и вернуть исходный текст.','pending');
                CREATE TABLE app_settings(setting_key, setting_value);
                INSERT INTO app_settings VALUES ('ui_language','ru');
                CREATE TABLE agent_mcp_access(singleton, enabled, modules, note_folders, credential_id, secret_hash);
                CREATE TABLE agent_mcp_write_grant(singleton);
                CREATE TABLE agent_local_profile(singleton,profile_uuid);
                INSERT INTO agent_local_profile VALUES (1,'d7363e2f-a833-4827-95b0-e7f0414d25d0');
                CREATE TABLE agent_operations(sequence);
                CREATE TABLE agent_owner_bindings(sequence);
                CREATE TABLE agent_backups(sequence);
                CREATE TABLE sync_cursor_context(sequence);
            ''')

    def mutate_profile(self, sql):
        self.seed_db()
        with contextlib.closing(sqlite3.connect(self.db)) as conn, conn:
            conn.execute(sql)

    def test_only_first_hosted_push_to_portable_branch_touches_windows(self):
        self.rejects('E_HOST', platform='linux')
        for var, value in {'RUNNER_ENVIRONMENT': 'self-hosted', 'ImageOS': 'win25',
                           'GITHUB_JOB': 'disposable-profile', 'RUNNER_ARCH': 'ARM64',
                           'GITHUB_EVENT_NAME': 'workflow_dispatch', 'GITHUB_REF': 'refs/heads/main',
                           'GITHUB_REPOSITORY': 'example/other', 'GITHUB_RUN_ATTEMPT': '2'}.items():
            with self.subTest(var=var), patch.dict(self.env, {var: value}):
                self.rejects('E_HOST')
        self.assertEqual(self.touched, [])

    def test_workspace_and_temp_cannot_be_substituted(self):
        for key in ('GITHUB_WORKSPACE', 'RUNNER_TEMP'):
            with self.subTest(key=key), patch.dict(self.env, {key: str(self.local)}):
                self.rejects('E_PATH')
        self.assertNotIn('helper', self.touched)

    def test_smoke_checks_two_payloads_and_owned_child_then_allows_upload(self):
        self.execute()
        self.assertEqual(sorted(p.name for p in self.stage.iterdir()), [HELPER, APP])
        self.assertEqual((self.stage / APP).read_bytes(), b'fresh app')
        self.assertEqual((self.stage / HELPER).read_bytes(), b'matching helper')
        self.assertEqual(self.touched, ['roots', 'helper', 'child'])
        self.assertEqual(self.child.kills, 1)
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        self.execute()
        self.assertEqual(self.touched, ['roots', 'helper', 'child', 'roots'])

    def test_smoke_without_opt_in_is_allowed_but_upload_is_not(self):
        self.env['KH_PORTABLE_QA_APPROVED'] = 'false'
        self.event('normal smoke')
        self.execute()
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        self.rejects('E_OPT_IN')

    def test_upload_requires_exact_head_commit_opt_in_and_verified_evidence(self):
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        self.event('[PORTABLE-QA]')
        self.rejects('E_OPT_IN')
        self.event('[portable-qa]')
        self.rejects('E_EVIDENCE')

    def test_no_restart_into_occupied_stage_even_if_pair_looks_valid(self):
        self.stage.mkdir()
        shutil.copyfile(self.app, self.stage / APP)
        shutil.copyfile(self.helper, self.stage / HELPER)
        self.rejects('E_STAGE')
        self.assertNotIn('helper', self.touched)

    def test_bad_source_cannot_be_packaged(self):
        self.sibling.write_bytes(b'wrong helper')
        self.rejects('E_PAIR_SIDECAR_MISMATCH')
        shutil.copyfile(self.helper, self.sibling)
        self.app.unlink()
        self.app.mkdir()
        self.rejects('E_PAIR_APP_PATH')
        self.app.rmdir()
        self.rejects('E_PAIR_APP_PATH')
        os.link(self.helper, self.app)
        self.rejects('E_PAIR_APP_ALIAS')

    def test_bad_bridge_is_distinguished_from_a_bad_app_before_staging(self):
        self.helper.write_bytes(self.app.read_bytes())
        self.rejects('E_PAIR_IDENTICAL')
        self.helper.unlink()
        self.rejects('E_PAIR_HELPER_PATH')
        shutil.copyfile(self.sibling, self.helper)
        os.link(self.helper, self.profile_home / 'unrelated.exe')
        self.rejects('E_PAIR_HELPER_ALIAS')
        self.assertFalse(self.stage.exists())
        self.assertNotIn('helper', self.touched)

    def test_empty_and_oversized_source_are_refused(self):
        self.app.write_bytes(b'')
        self.rejects('E_PAIR_APP_SIZE')
        self.app.write_bytes(b'fresh app')
        with patch.object(self.smoke, 'MAX_EXE', 4):
            self.rejects('E_PAIR_APP_SIZE')

    def test_only_cargo_internal_second_link_allowed_on_build_outputs(self):
        build = self.app.parent / 'build/keyboard-helper/1020304050607080/out'
        build.mkdir(parents=True)
        os.link(self.app, build / 'keyboard_helper_qa.exe')
        deps = self.helper.parent / 'deps'
        deps.mkdir()
        os.link(self.helper, deps / 'keyboard_helper_mcp-1020304050607080.exe')
        extra = self.app.parent / 'not-a-cargo-output.exe'
        os.link(self.app, extra)
        self.rejects('E_PAIR_APP_LINKS')
        extra.unlink()
        try:
            self.execute()
        except self.smoke.Refused as failure:
            self.fail(f'legitimate Cargo executable alias refused: {failure}')
        self.assertEqual((self.stage / APP).stat().st_nlink, 1)
        self.assertEqual((self.stage / HELPER).stat().st_nlink, 1)

    def test_msvc_plain_deps_names_allow_only_the_compilers_own_second_link(self):
        for path, name in ((self.app, 'keyboard_helper_qa.exe'), (self.helper, 'keyboard_helper_mcp.exe')):
            deps = path.parent / 'deps'
            deps.mkdir()
            os.link(path, deps / name)
        try:
            self.execute()
        except self.smoke.Refused as failure:
            self.fail(f'unhashed Windows MSVC output refused: {failure}')
        for name in (APP, HELPER):
            self.assertEqual((self.stage / name).stat().st_nlink, 1)

    def test_identical_bytes_in_deps_cannot_hide_a_foreign_second_link(self):
        deps = self.app.parent / 'deps'
        deps.mkdir()
        shutil.copyfile(self.app, deps / 'keyboard_helper_qa.exe')
        os.link(self.app, deps / 'keyboard_helper_qa-other.exe')
        self.rejects('E_PAIR_APP_ALIAS')
        self.assertFalse(self.stage.exists())
        self.assertNotIn('helper', self.touched)

    def test_upload_rejects_modified_extra_missing_and_hard_linked_files(self):
        self.execute()
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        extra, staged = self.stage / 'not-an-exe', self.stage / HELPER
        extra.touch()
        self.rejects('E_PAIR_UPLOAD_NAMES')
        extra.unlink()
        staged.write_bytes(b'altered')
        self.rejects('E_PAIR_UPLOAD_HASH')
        staged.unlink()
        self.rejects('E_PAIR_UPLOAD_NAMES')
        os.link(self.helper, staged)
        self.rejects('E_PAIR_HELPER_ALIAS')

    def test_sidecar_is_not_a_cargo_output_and_must_have_one_link(self):
        os.link(self.sibling, self.profile_home / 'another-name.exe')
        self.rejects('E_PAIR_SIDECAR_LINKS')
        self.assertFalse(self.stage.exists())

    def test_upload_rejects_an_extra_link_to_the_staged_helper_alone(self):
        self.execute()
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        os.link(self.stage / HELPER, self.profile_home / 'another-name.exe')
        self.assertEqual(self.helper.stat().st_nlink, 1)
        self.rejects('E_PAIR_UPLOAD_HELPER_LINKS')

    def test_truncated_staged_app_after_helper_blocks_launch(self):
        def truncate_app(path, env):
            (path.parent / APP).write_bytes(b'')
            return self.helper_result
        with patch.object(self, 'helper_usage', side_effect=truncate_app):
            self.rejects('E_PAIR_AFTER_HELPER_APP_SIZE')
        self.assertNotIn('child', self.touched)

    def test_new_staged_entry_during_helper_check_blocks_app_launch(self):
        def unexpected_file(path, env):
            (path.parent / 'forbidden.log').touch()
            return self.helper_result
        with patch.object(self, 'helper_usage', side_effect=unexpected_file):
            self.rejects('E_PAIR_AFTER_HELPER_NAMES')
        self.assertNotIn('child', self.touched)

    def test_relative_app_output_cannot_contaminate_the_upload_directory(self):
        def started(args, *, cwd, env, **kwargs):
            self.assertEqual(args, [str(self.stage / APP)])
            (cwd / 'runtime.tmp').write_bytes(b'local only')
            self.seed_db()
            return self.child

        with patch.object(self, 'spawn', self.smoke.Windows.spawn), \
             patch.object(subprocess, 'Popen', side_effect=started):
            try:
                self.execute()
            except self.smoke.Refused as error:
                self.fail(f'relative output contaminated the tested pair: {error}')
        self.assertEqual((self.temp / 'windows-portable-qa-work/runtime.tmp').read_bytes(), b'local only')
        self.assertEqual({p.name for p in self.stage.iterdir()}, {APP, HELPER})
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        self.execute()

    def test_app_uses_checked_windows_roots_and_isolated_temp(self):
        work = self.temp / 'windows-portable-qa-work'

        def started(args, *, cwd, env, **kwargs):
            self.assertEqual(env, {
                'SystemRoot': str(self.system), 'WINDIR': str(self.system),
                'USERPROFILE': str(self.profile_home), 'APPDATA': str(self.roaming),
                'LOCALAPPDATA': str(self.local), 'TMP': str(work / 'temp'), 'TEMP': str(work / 'temp'),
            })
            self.assertEqual(cwd, work)
            self.assertEqual(list((work / 'temp').iterdir()), [])
            (Path(env['TMP']) / 'browser.tmp').touch()
            self.seed_db()
            return self.child

        self.env.update(APPDATA='discard', TEMP=str(self.stage), TMP=str(self.stage))
        with patch.object(self, 'spawn', self.smoke.Windows.spawn), \
             patch.object(subprocess, 'Popen', side_effect=started):
            self.execute()
        self.assertTrue((work / 'temp/browser.tmp').is_file())
        self.assertEqual({p.name for p in self.stage.iterdir()}, {APP, HELPER})

    def test_existing_runtime_directory_blocks_both_executables(self):
        work = self.temp / 'windows-portable-qa-work'
        work.mkdir()
        (work / 'keep').write_bytes(b'existing')
        self.rejects('E_WORK')
        self.assertEqual((work / 'keep').read_bytes(), b'existing')
        self.assertFalse(self.stage.exists())
        self.assertNotIn('helper', self.touched)

    def test_runtime_directory_claimed_by_helper_blocks_app(self):
        def claim_work(path, env):
            (self.temp / 'windows-portable-qa-work').mkdir()
            return self.helper_result
        with patch.object(self, 'helper_usage', side_effect=claim_work):
            self.rejects('E_WORK')
        self.assertNotIn('child', self.touched)

    def test_missing_exe_after_app_blocks_evidence_even_with_an_extra_entry(self):
        def lose_helper():
            self.seed_db()
            (self.stage / HELPER).rename(self.stage / 'not-the-helper.exe')
        self.make_profile = lose_helper
        self.rejects('E_PAIR_AFTER_APP_MISSING_HELPER')
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_extra_folder_beside_exes_after_app_is_never_filtered_or_removed(self):
        def add_folder():
            self.seed_db()
            (self.stage / 'unexpected').mkdir()
        self.make_profile = add_folder
        self.rejects('E_PAIR_AFTER_APP_EXTRA_DIR')
        self.assertTrue((self.stage / 'unexpected').is_dir())
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_unexpected_app_output_has_only_fixed_diagnostics(self):
        self.stage.mkdir()
        (self.stage / HELPER).touch()
        with self.subTest(name='missing app'), \
             self.assertRaisesRegex(self.smoke.Refused, '^E_PAIR_AFTER_APP_MISSING_APP$'):
            self.smoke.checked_pair(self.stage, (), 'AFTER_APP')
        (self.stage / APP).touch()
        for name, directory, code in (
                ('private.txt', False, 'E_PAIR_AFTER_APP_EXTRA_FILE'),
                ('debug.log', False, 'E_PAIR_AFTER_APP_EXTRA_LOG'),
                ('keyboard-helper-qa.exe.WebView2', True, 'E_PAIR_AFTER_APP_EXTRA_WEBVIEW')):
            with self.subTest(name=name):
                extra = self.stage / name
                if directory:
                    extra.mkdir()
                else:
                    extra.touch()
                with self.assertRaisesRegex(self.smoke.Refused, '^' + code + '$'):
                    self.smoke.checked_pair(self.stage, (), 'AFTER_APP')
                self.assertIn(code, self.smoke.FAILURE_CODES)
                if directory:
                    extra.rmdir()
                else:
                    extra.unlink()

    def test_changed_staged_bytes_after_app_launch_block_evidence(self):
        def change_pair():
            self.seed_db()
            (self.stage / HELPER).write_bytes(b'changed')
        self.make_profile = change_pair
        self.rejects('E_PAIR_AFTER_APP_HASH')
        self.assertEqual(self.child.kills, 1)
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_upload_rejects_single_run_evidence_replay(self):
        self.execute()
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        self.env['GITHUB_RUN_ID'] = '24680'
        self.rejects('E_EVIDENCE')

    def test_second_profile_after_smoke_never_authorizes_upload(self):
        self.execute()
        (self.local / 'com.keyboard-helper.qa.12345678-9abc-4def-8123-456789abcdee').mkdir()
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        self.rejects('E_PROFILE')

    def test_replacement_at_same_profile_name_never_authorizes_upload(self):
        self.execute()
        self.profile.rename(self.profile_home / 'renamed-fixture')
        self.profile.mkdir()
        self.env['KH_PORTABLE_QA_PHASE'] = 'verify-upload'
        self.rejects('E_EVIDENCE')

    def test_missing_profile_after_owned_cleanup_never_writes_evidence(self):
        original = self.child.kill

        def lose_profile():
            original()
            self.profile.rename(self.profile_home / 'renamed-fixture')

        with patch.object(self.child, 'kill', side_effect=lose_profile):
            self.rejects('E_PROFILE')
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_occupied_or_production_profiles_are_never_launched(self):
        self.profile.mkdir()
        self.rejects('E_PROFILE')
        self.profile.rmdir()
        (self.roaming / 'keyboard-helper').mkdir()
        self.rejects('E_PRODUCTION')
        self.assertNotIn('helper', self.touched)

    def test_exact_helper_no_arg_usage_has_to_match_status_and_both_streams(self):
        self.helper_result = 1, b'unexpected', USAGE
        self.rejects('E_HELPER')
        self.assertNotIn('child', self.touched)

    def test_exact_usage_with_unexpected_exit_status_is_not_the_helper_contract(self):
        self.helper_result = 0, b'', USAGE
        self.rejects('E_HELPER')
        self.assertNotIn('child', self.touched)

    def test_extra_stderr_is_not_the_exact_helper_contract(self):
        self.helper_result = 1, b'', USAGE + b'other output\n'
        self.rejects('E_HELPER')
        self.assertNotIn('child', self.touched)

    def test_failed_startup_is_not_evidence(self):
        self.child.dead = True
        self.rejects('E_STARTUP')
        self.assertEqual(self.child.kills, 0)
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_unrelated_windows_do_not_count_as_owned_evidence(self):
        self.observed[1] = (2, 'tray_icon_app', '', False)
        self.rejects('E_WINDOWS')
        self.assertEqual(self.child.kills, 1)

    def test_tray_class_window_cannot_also_count_as_the_dashboard(self):
        self.observed[0] = (437, 'tray_icon_app', 'Keyboard Helper QA', True)
        self.rejects('E_WINDOWS')
        self.assertEqual(self.child.kills, 1)

    def test_dashboard_title_without_visibility_is_not_evidence(self):
        self.observed[0] = (437, 'Tauri Window', 'Keyboard Helper QA', False)
        self.rejects('E_WINDOWS')
        self.assertEqual(self.child.kills, 1)

    def test_dashboard_still_loading_does_not_authorize_evidence(self):
        self.observed[0] = (437, 'Tauri Window', 'Keyboard Helper QA · Загрузка…', True)
        self.rejects('E_WINDOWS')
        self.assertEqual(self.child.kills, 1)
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_visible_win32_error_dialog_with_same_title_is_not_the_dashboard(self):
        self.observed[0] = (437, '#32770', 'Keyboard Helper QA', True)
        self.rejects('E_WINDOWS')
        self.assertEqual(self.child.kills, 1)

    def verify_helper_boundary(self, output, keep_open):
        class FakeHelper(Child):
            stdout = io.BytesIO()
            stderr = io.BytesIO(output)
            waits = []

            def wait(self, *, timeout):
                # Popen.wait(0) can collect a child that already exited.
                if not self.dead or not 0 <= timeout <= 0.06:
                    raise RuntimeError('invalid helper cleanup')
                self.waits.append(timeout)
                return 1

        child = FakeHelper()
        child.dead = keep_open  # Descendant alone can hold the pipe open.
        reads = []

        def available(stream):
            reads.append(stream)
            left = len(stream.getvalue()) - stream.tell()
            return left if left or keep_open else None

        with patch.object(subprocess, 'CREATE_NO_WINDOW', 0, create=True), \
             patch.object(subprocess, 'run', side_effect=AssertionError('unbounded helper capture')), \
             patch.object(subprocess, 'Popen', return_value=child), \
             patch.object(self.smoke.Windows, 'available_bytes', side_effect=available, create=True), \
             patch.object(self.smoke, 'HELPER_SECONDS', 0.06, create=True):
            with self.assertRaisesRegex(self.smoke.Refused, '^E_HELPER$'):
                self.smoke.Windows.helper_usage(self.helper, {})
        self.assertTrue(reads)
        self.assertEqual(child.kills, 0 if keep_open else 1)
        self.assertTrue(child.stdout.closed and child.stderr.closed)
        self.assertEqual(len(child.waits), 1)
        return child.waits[0]

    def test_helper_capture_rejects_oversized_output_without_buffering_it(self):
        self.verify_helper_boundary(USAGE + b'x' * 4096, keep_open=False)

    def test_helper_capture_times_out_if_exited_childs_pipe_stays_open(self):
        self.assertGreater(self.verify_helper_boundary(USAGE, keep_open=True), 0)

    def test_helper_late_wakeup_still_refuses_open_pipe_after_exit(self):
        # A Windows scheduler tick may consume the entire cleanup reserve.
        self.clock.late_by = 1 / 64
        self.assertEqual(self.verify_helper_boundary(USAGE, keep_open=True), 0)

    def test_helper_capture_accepts_exact_bytes_only_after_both_eofs_and_exit(self):
        child = Child()
        child.dead = True
        child.stdout, child.stderr = io.BytesIO(), io.BytesIO(USAGE)

        def available(stream):
            return (len(stream.getvalue()) - stream.tell()) or None

        with patch.object(subprocess, 'CREATE_NO_WINDOW', 0, create=True), \
             patch.object(subprocess, 'Popen', return_value=child), \
             patch.object(self.smoke.Windows, 'available_bytes', side_effect=available):
            self.assertEqual(self.smoke.Windows.helper_usage(self.helper, {}), (1, b'', USAGE))
        self.assertEqual(child.kills, 0)
        self.assertTrue(child.stdout.closed and child.stderr.closed)

    def test_native_test_witness_in_wrong_stream_does_not_count(self):
        self.assertTrue(hasattr(self.smoke, 'native_step'), 'private native execution is not implemented')
        case = 'qa::fixture'
        rust = f'test {case} ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured\n'
        unit = 'Ran 2 tests in 0.01s\n\nOK\n'
        stage = ([sys.executable, '-I', '-B', '-c'], self.checkout, os.environ)
        for expected, witness in ((rust, case), (unit, None)):
            with self.subTest(witness=witness):
                code = 'E_RUST_CASE' if witness else 'E_PYTHON_TESTS'
                right, wrong = ('stdout', 'stderr') if witness else ('stderr', 'stdout')
                for stream in (right, wrong):
                    args = stage[0] + [f'import sys; sys.{stream}.write({expected!r})']
                    if stream == right:
                        self.smoke.native_step(args, *stage[1:], code, case=witness)
                    else:
                        with self.assertRaisesRegex(self.smoke.Refused, '^' + code + '$'):
                            self.smoke.native_step(args, *stage[1:], code, case=witness)

    def test_native_tool_launch_errors_are_redacted(self):
        self.assertTrue(hasattr(self.smoke, 'native_step'), 'private native execution is not implemented')
        with self.assertRaisesRegex(self.smoke.Refused, '^E_BUILD_QA$'):
            self.smoke.native_step([str(self.checkout / 'private-nonexistent.exe')], self.checkout, {}, 'E_BUILD_QA')

    def test_native_preparation_uses_checked_host_tools_and_exact_scoped_selectors(self):
        python = self.profile_home / 'python.exe'
        cargo = self.profile_home / '.cargo/bin/cargo.exe'
        cargo.parent.mkdir(parents=True)
        cargo.touch()
        python.touch()
        checkout = self.checkout / 'fresh-checkout'
        native = checkout / 'desktop-rust/src-tauri'
        (native / 'binaries').mkdir(parents=True)
        scripts = checkout / 'desktop-rust/scripts'
        scripts.mkdir()
        for script in ('test_windows_portable_smoke.py', 'build_mcp_bridge.py'):
            (scripts / script).touch()
        fake = checkout / 'python.exe'
        fake.touch()
        self.env['KH_PORTABLE_QA_PHASE'] = 'prepare'
        with patch.object(self.smoke, 'native_step') as launch:
            with patch.object(self.smoke.sys, 'executable', str(fake)), \
                 self.assertRaisesRegex(self.smoke.Refused, '^E_PREPARE_TOOL$'):
                self.smoke.prepare(self.env, checkout, self.temp, self.profile_home, self.system)
            launch.assert_not_called()
            with patch.object(self.smoke.sys, 'executable', str(python)):
                self.smoke.prepare(self.env, checkout, self.temp, self.profile_home, self.system)
        calls = launch.call_args_list
        self.assertEqual(len(calls), 22)  # 2 unittest runs, 2 builds, 18 named Rust cases.
        self.assertEqual(calls[0].args[0], [python, '-I', '-B', scripts / 'test_windows_portable_smoke.py'])
        self.assertEqual(calls[1].args[0], [python, '-I', '-B', '-O', scripts / 'test_windows_portable_smoke.py'])
        self.assertEqual(calls[2].args[0], [python, '-I', '-B', scripts / 'build_mcp_bridge.py', '--target', 'x86_64-pc-windows-msvc'])
        self.assertEqual(calls[2].args[1], self.temp)
        self.assertEqual(calls[2].args[2]['PATH'].split(os.pathsep)[0], str(cargo.parent))
        self.assertEqual(calls[3].args[0], [cargo, 'build', '--locked', '--target', 'x86_64-pc-windows-msvc',
                                          '--features', 'portable-qa,tauri/custom-protocol', '--bin', 'keyboard-helper-qa'])
        self.assertEqual(calls[3].args[2]['CARGO_PROFILE_DEV_DEBUG_ASSERTIONS'], 'false')
        families = {}
        for call in calls[4:]:
            args, _, env, code = call.args
            case = call.kwargs['case']
            self.assertEqual(args, [cargo, 'test', '--locked', '--target', 'x86_64-pc-windows-msvc',
                                    '--features', 'portable-qa,tauri/custom-protocol', '--lib', case, '--', '--exact'])
            self.assertEqual(code, 'E_RUST_CASE')
            self.assertNotIn('CARGO_PROFILE_DEV_DEBUG_ASSERTIONS', env)
            family = '::'.join(case.split('::')[:2])
            families[family] = families.get(family, 0) + 1
        self.assertEqual(families, {'agent::qa_profile': 8, 'portable_qa::shell': 6, 'commands::agent': 4})
        self.assertEqual(len({call.kwargs['case'] for call in calls[4:]}), 18)

    def test_empty_reserved_browser_directory_is_not_browser_evidence(self):
        def seed_empty():
            self.seed_db()
            (self.profile / 'webview/EBWebView/browser-state').unlink()
        self.make_profile = seed_empty
        self.rejects('E_BROWSER')

    def test_browser_file_vanishing_between_lookups_does_not_abort_startup(self):
        transient = self.profile / 'webview/EBWebView/browser-state'
        lstat = Path.lstat
        lookups = 0

        def race(path, *args, **kwargs):
            nonlocal lookups
            if path == transient:
                lookups += 1
                if lookups == 2:
                    path.unlink()
                    path.with_name('stable-state').write_bytes(b'validated browser data')
            return lstat(path, *args, **kwargs)

        with patch.object(Path, 'lstat', race):
            self.execute()
        self.assertGreaterEqual(lookups, 2)
        self.assertFalse(transient.exists())
        self.assertTrue((self.temp / 'windows-portable-qa-evidence').is_file())

    def test_browser_file_still_present_after_a_missing_lookup_is_refused(self):
        entry = self.profile / 'webview/EBWebView/browser-state'
        lstat = Path.lstat
        lookups = 0

        def uncertain(path, *args, **kwargs):
            nonlocal lookups
            if path == entry:
                lookups += 1
                if lookups == 2:
                    raise FileNotFoundError('uncertain lookup')
            return lstat(path, *args, **kwargs)

        with patch.object(Path, 'lstat', uncertain):
            self.rejects('E_BROWSER')
        self.assertTrue(entry.is_file())
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_browser_hardlink_cannot_be_startup_evidence(self):
        entry = self.profile / 'webview/EBWebView/browser-state'

        def seed_alias():
            self.seed_db()
            os.link(entry, self.profile_home / 'aliased-browser-data')

        self.make_profile = seed_alias
        self.rejects('E_BROWSER')
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_wrong_seed_or_enabled_access_never_authorizes_upload(self):
        self.make_profile = lambda: self.mutate_profile('UPDATE notes SET title=\'not QA\'')
        self.rejects('E_DATABASE')
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_granted_mcp_access_never_authorizes_upload(self):
        self.make_profile = lambda: self.mutate_profile("INSERT INTO agent_mcp_access VALUES (1,1,'[]','[]',NULL,NULL)")
        self.rejects('E_DATABASE')
        self.assertFalse((self.temp / 'windows-portable-qa-evidence').exists())

    def test_detects_new_production_state_and_stops_only_owned_child(self):
        def seed_leak():
            self.seed_db()
            (self.local / 'com.keyboard-helper.app').mkdir()
        self.make_profile = seed_leak
        self.rejects('E_PRODUCTION')
        self.assertEqual(self.child.kills, 1)

    def test_cli_never_prints_unexpected_exception_details(self):
        with patch.object(self.smoke, 'execute', side_effect=OSError('private marker')), \
             patch.object(self.smoke.os, 'environ', {}), \
             patch.object(self.smoke.sys, 'argv', [str(SCRIPT)]), \
             contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(self.smoke.main(), 1)
        self.assertEqual((out.getvalue(), err.getvalue()), ('', 'E_INTERNAL\n'))

    def test_hosted_failure_annotation_contains_only_an_allowlisted_code(self):
        for error, expected in ((self.smoke.Refused('E_PYTHON_TESTS'), 'E_PYTHON_TESTS'),
                                (self.smoke.Refused('E_PAIR_APP_ALIAS'), 'E_PAIR_APP_ALIAS'),
                                (self.smoke.Refused('E_PAIR_AFTER_APP_HASH'), 'E_PAIR_AFTER_APP_HASH'),
                                (self.smoke.Refused('E_WORK'), 'E_WORK'),
                                (self.smoke.Refused('E_PAIR_AFTER_APP_MISSING_HELPER'), 'E_PAIR_AFTER_APP_MISSING_HELPER'),
                                (self.smoke.Refused('E_PAIR_AFTER_APP_MISSING_APP'), 'E_PAIR_AFTER_APP_MISSING_APP'),
                                (self.smoke.Refused('E_PAIR_AFTER_APP_EXTRA_DIR'), 'E_PAIR_AFTER_APP_EXTRA_DIR'),
                                (self.smoke.Refused('E_PAIR_AFTER_APP_EXTRA_PRIVATE'), 'E_INTERNAL'),
                                (self.smoke.Refused('E_PAIR_UPLOAD_HELPER_LINKS'), 'E_PAIR_UPLOAD_HELPER_LINKS'),
                                (self.smoke.Refused('E_PAIR_APP_PRIVATE'), 'E_INTERNAL'),
                                (self.smoke.Refused('E_HELPER\n::warning::private'), 'E_INTERNAL'),
                                (self.smoke.Refused('E_PRIVATE_MARKER'), 'E_INTERNAL'),
                                (OSError('private marker'), 'E_INTERNAL')):
            with self.subTest(expected=expected), \
                 patch.object(self.smoke, 'execute', side_effect=error), \
                 patch.object(self.smoke.os, 'environ', self.env), \
                 patch.multiple(self.smoke.sys, platform='win32', argv=[str(SCRIPT)]), \
                 contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
                self.assertEqual(self.smoke.main(), 1)
                self.assertEqual(err.getvalue(), expected + '\n')
                self.assertEqual(out.getvalue(), f'::error title=Windows portable QA::{expected}\n')

    def test_cli_refuses_paths_or_flags_as_arguments_before_touching_windows(self):
        with patch.object(self.smoke, 'execute', side_effect=RuntimeError('unexpected execution')) as execute, \
             patch.object(self.smoke.os, 'environ', self.env | {'GITHUB_RUN_ATTEMPT': '2'}), \
             patch.object(self.smoke.sys, 'argv', [str(SCRIPT), 'not-a-validated-path']), \
             contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(self.smoke.main(), 1)
        execute.assert_not_called()
        self.assertEqual(out.getvalue(), '')
        self.assertEqual(err.getvalue(), 'E_ARGS\n')


if __name__ == '__main__':
    unittest.main()
