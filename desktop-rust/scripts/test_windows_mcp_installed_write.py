"""Portable checks of installed QA evidence; never start an installed app here."""

import argparse
from contextlib import ExitStack, closing, redirect_stderr, redirect_stdout
import ctypes
import http.client
from io import StringIO
import os
from pathlib import Path
from queue import Queue
import runpy
import threading
import unittest
from unittest.mock import patch

import windows_mcp_install_smoke as install
import windows_conflict_smoke as windows
import windows_mcp_installed_ui as ui
import windows_mcp_installed_write as write
from windows_mcp_sync_peer import SyncMode
import windows_mcp_tray as tray


class TrayFixture:
    """Fake native boundary, keeping the controller's enumeration and menu checks."""

    def __init__(self):
        self.now = 0.0
        self.controller = object.__new__(tray.OwnedWindows)
        self.controller.proc = argparse.Namespace(pid=605)
        self.owner, self.popup, self.thread = 601, 602, 603
        self.owner_thread = self.thread
        self.cursor = lambda: True
        self.rect = lambda: 0
        self.shell_window = lambda: 0
        self.show_after = None
        self.show_delay = 0.0
        self.on_post = lambda: True
        self.posts, self.cancels, self.probes = [], [], []
        self.rect_inputs = []
        self.cursor_sizes = []
        self.shell_window_probes = []
        controller = self.controller
        controller.alive = lambda: None
        controller.callback = lambda callback: callback
        controller.enum = self.enum
        controller.enum_thread = self.enum_thread
        controller.pid = self.pid
        controller.class_name = self.class_name
        controller.get_cursor_pos = self.get_cursor_pos
        controller.shell_rect = self.shell_rect
        controller.get_shell_window = self.get_shell_window
        controller._rect_pending = None
        controller.post = self.post
        controller.send_timeout = self.cancel
        controller.menu_info = self.menu
        controller.menu_count = lambda menu: 2 if menu == 604 else -1
        controller.menu_text = self.menu_text
        controller.menu_id = lambda menu, index: (37001, 47001)[index] if menu == 604 else -1

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds

    def enum(self, callback, context):
        return callback(self.owner, context) if self.owner else True

    def enum_thread(self, thread, callback, context):
        witnessed = self.owner and thread == self.owner_thread
        if witnessed and not callback(self.owner, context):
            return False
        if self.show_after is not None and self.now >= self.show_after and thread == self.thread:
            return callback(self.popup, context)
        return bool(witnessed)

    def pid(self, hwnd, process):
        if hwnd == self.owner or hwnd == self.popup:
            process._obj.value = 605
            return self.owner_thread if hwnd == self.owner else self.thread
        return 0

    def class_name(self, hwnd, output, size):
        output.value = "tray_icon_app" if hwnd == self.owner else "#32768"
        return len(output.value)

    def get_cursor_pos(self, output):
        self.probes.append("cursor")
        self.cursor_sizes.append(ctypes.sizeof(output._obj))
        return self.cursor()

    def shell_rect(self, identifier, output):
        self.probes.append("rect")
        identity = identifier._obj
        self.rect_inputs.append((identity.cbSize, identity.hWnd, identity.uID,
                                 bytes(identity.guidItem), ctypes.sizeof(output._obj),
                                 type(identity).hWnd.offset, type(identity).guidItem.offset))
        return self.rect()

    def get_shell_window(self):
        self.shell_window_probes.append((self.now, len(self.posts)))
        return self.shell_window()

    def post(self, hwnd, message, wparam, lparam):
        self.posts.append((self.now, hwnd, message, wparam, lparam))
        if (hwnd, message, wparam, lparam) == (self.owner, 6002, 0, 0x0204) and self.on_post():
            self.show_after = self.now + self.show_delay
        return True

    def menu(self, hwnd, kind, item, output):
        if (hwnd, kind, item) != (self.popup, -4, 0) or self.show_after is None:
            return False
        output._obj.menu = 604
        return True

    def menu_text(self, menu, index, buf, size, flags):
        if menu != 604 or flags != 0x400:
            return 0
        buf.value = ("Открыть", "Выход")[index]
        return len(buf.value)

    def cancel(self, hwnd, message, wparam, lparam, flags, timeout, output):
        self.cancels.append((hwnd, message, wparam, lparam))
        if hwnd != self.owner or message != 0x001F:
            return False
        self.show_after = None
        return True


class InlineProbeThread:
    """Make native probe completion deterministic; the hung-probe case uses a real thread."""

    def __init__(self, *, target, daemon):
        self.target = target

    def start(self):
        self.target()


class FailureAnnotationTest(unittest.TestCase):
    marker = "PRIVATE-605: https://fixture.invalid/secret 🚫\n::error::not allowed"
    prefix = "::error::Windows fixture failed at "

    def cli_failure(self, fail, *, expect_location=True):
        # Inject a failure at argument parsing, before main or any native action.
        out, err = StringIO(), StringIO()
        escaped = False
        try:
            with (patch.object(argparse.ArgumentParser, "parse_args", side_effect=fail),
                  patch.object(os, "environ", {"GITHUB_ACTIONS": "true"}),
                  redirect_stdout(out), redirect_stderr(err), self.assertRaises(SystemExit) as stopped):
                runpy.run_path(windows.__file__, run_name="__main__")
        except RuntimeError:
            escaped = True
        self.assertFalse(escaped, "the CLI let a diagnostic exception escape to its caller")
        self.assertEqual(stopped.exception.code, 1)
        self.assertEqual(err.getvalue(), "")
        self.assertNotIn(self.marker.splitlines()[0], out.getvalue())
        lines = out.getvalue().splitlines()
        if not expect_location:
            return [], lines
        self.assertTrue(lines[0].startswith(self.prefix))
        locations = lines[0][len(self.prefix):].split(" -> ")
        for location in locations:
            self.assertRegex(location, r"\A(?:gui|install|write|ui|tray):[1-9][0-9]*\Z")
        return locations, lines[1:]

    def test_suppressed_context_reports_actual_locations_without_exception_text(self):
        marker = self.marker

        class FakePage:
            def locator(self, *_args, **_kwargs):
                raise RuntimeError(marker)

        expected = []
        approved = {write.read_record.__code__: "write", tray.wait_for.__code__: "tray", ui.card.__code__: "ui"}

        def fail():
            try:
                write.read_record(lambda *_: tray.wait_for(lambda: ui.card(FakePage()), "test"), "note", "synthetic")
            except RuntimeError as original:
                tb = original.__traceback__
                while tb:
                    alias = approved.get(tb.tb_frame.f_code)
                    if alias:
                        expected.append(f"{alias}:{tb.tb_lineno}")
                    tb = tb.tb_next
                raise RuntimeError("Windows installer acceptance failed at fixture I605") from None

        locations, other = self.cli_failure(fail)
        self.assertEqual([entry.split(":")[0] for entry in expected], ["write", "tray", "ui"])
        self.assertEqual(locations[1:], expected)
        self.assertEqual(other, ["::error::Windows installer acceptance failed at fixture I605"])

    def test_reads_linked_metadata_without_invoking_custom_accessors(self):
        marker, called = self.marker, []

        def custom_hook(_):
            called.append(True)
            raise RuntimeError(marker)

        class BadError(RuntimeError):
            __traceback__ = __cause__ = __context__ = property(custom_hook)
            __str__ = custom_hook

        class BadFilename(str):
            __hash__ = custom_hook

        program = compile("raise error", "<fixture>", "exec").replace(co_filename=BadFilename("<fixture>"))

        def fail():
            try:
                write.read_record(lambda *_: exec(program, {"error": BadError(marker)}), "note", "synthetic")
            except BadError:
                raise RuntimeError("Windows installer acceptance failed at fixture I605") from None

        locations, other = self.cli_failure(fail)
        self.assertEqual(called, [])
        self.assertEqual([entry.split(":")[0] for entry in locations], ["gui", "write"])
        self.assertEqual(other, ["::error::Windows installer acceptance failed at fixture I605"])

    def test_location_collection_failure_does_not_replace_the_installer_code(self):
        with ExitStack() as stack:
            def fail():
                stack.enter_context(patch.object(os.path, "abspath", side_effect=RuntimeError(self.marker)))
                raise RuntimeError("Windows installer acceptance failed at fixture I605")

            _, other = self.cli_failure(fail, expect_location=False)
        self.assertEqual(other, ["::error::Windows installer acceptance failed at fixture I605"])

    def test_accepts_only_exact_approved_source_paths(self):
        own = Path(windows.__file__)
        filenames = (own.name, str(own.parent / "foreign" / own.name),
                     str(own.parent / "foreign" / ".." / own.name),
                     str(own) + "\n::error::not allowed")
        for filename in filenames:
            with self.subTest(filename=filename):
                program = compile("raise RuntimeError(marker)", filename, "exec")
                locations, other = self.cli_failure(lambda: exec(program, {"marker": self.marker}))
                self.assertEqual([entry.split(":")[0] for entry in locations], ["gui"])
                self.assertEqual(other, [])

    def test_bounds_traceback_walk_before_an_allowlisted_deep_frame(self):
        program = compile("raise RuntimeError(marker)", windows.__file__, "exec")

        def fail(depth=64):
            if depth:
                fail(depth - 1)
            else:
                exec(program, {"marker": self.marker})

        locations, other = self.cli_failure(fail)
        self.assertEqual([entry.split(":")[0] for entry in locations], ["gui"])
        self.assertEqual(other, [])

    def test_bounds_exception_chain_and_reports_cyclic_shared_frames_once(self):
        def from_source(filename):
            program = compile("raise RuntimeError(marker)", filename, "exec")
            try:
                exec(program, {"marker": self.marker})
            except RuntimeError as exc:
                return exc

        near = from_source(install.__file__)
        far = from_source(ui.__file__)
        for _ in range(64):
            wrapper = RuntimeError(self.marker)
            wrapper.__context__ = far
            far = wrapper
        near.__context__ = far
        shared = RuntimeError(self.marker).with_traceback(near.__traceback__)
        shared.__context__ = near

        def fail():
            raise RuntimeError(self.marker) from shared

        # Two linked exceptions share the exact same install frame.
        # The overlong context hides an otherwise safe ui frame.
        locations, other = self.cli_failure(fail)
        self.assertEqual(locations[1:], ["install:1"])
        self.assertEqual(other, [])

        near.__context__ = near
        locations, other = self.cli_failure(fail)
        self.assertEqual(locations[1:], ["install:1"])
        self.assertEqual(other, [])

    def test_only_plain_exact_public_failure_markers_are_emitted(self):
        installer = "Windows installer acceptance failed at fixture "
        blocked = "::error::BLOCKED: same-token public link evidence not established"
        publication = "Unexpected desktop publication attempt"

        def verify(error, expected):
            def fail():
                raise error

            _, other = self.cli_failure(fail)
            self.assertEqual(other, expected)

        for code in ("I602", "I609", "I611"):
            verify(RuntimeError(installer + code), ["::error::" + installer + code, blocked])
        verify(RuntimeError(publication), ["::error::" + publication])
        verify(RuntimeError(installer + "I609\n"), [])

        replies = iter((installer + "I609", self.marker))

        class MisleadingError(RuntimeError):
            def __str__(self):
                return next(replies, "")

        verify(MisleadingError(), [])

    def test_tray_popup_timeout_has_distinct_redacted_native_gate_locations(self):
        def fail_probe():
            raise OSError(self.marker)

        def present():
            return 0x100000005 if ctypes.sizeof(ctypes.c_void_p) == 8 else 5

        def absent():
            return None  # ctypes HWND restype returns None for NULL.

        e_fail = -2147467259
        outcomes = (
            ("cursor unavailable", False, 0, present, 0),
            ("cursor and shell icon rect unavailable", False, 1, present, 0),
            ("cursor and shell icon rect unavailable", False, e_fail, present, 1),
            ("both prerequisites available", True, 0, present, 0),
            ("shell icon rect S_FALSE", True, 1, present, 0),
            ("shell icon rect E_FAIL; shell window observed", True, e_fail, present, 1),
            ("shell icon rect E_FAIL; shell window not observed", True, e_fail, absent, 1),
            ("shell icon rect E_FAIL; shell window unknown", True, e_fail, fail_probe, 1),
            ("shell icon rect E_FAIL; shell window unknown", True, e_fail, None, 0),
            ("shell icon rect other HRESULT", True, -2147024809, present, 0),  # E_INVALIDARG
            ("diagnostic unknown", True, fail_probe, present, 0),
            ("diagnostic unknown", fail_probe, 0, present, 0),
        )
        terminal_locations = {}
        expected_classes = {reason for reason, *_ in outcomes}
        for reason, cursor, rect, shell, shell_calls in outcomes:
            with self.subTest(reason=reason, cursor=cursor, rect=rect, shell_calls=shell_calls):
                fixture = TrayFixture()
                fixture.cursor = cursor if callable(cursor) else lambda: cursor
                fixture.shell_window = shell
                if shell is None:
                    fixture.controller.get_shell_window = None
                fixture.on_post = lambda: False

                def native_rect():
                    if not fixture.posts:
                        return 1 if rect == e_fail else e_fail
                    return rect() if callable(rect) else rect

                fixture.rect = native_rect
                errors = []

                def fail():
                    try:
                        write.read_record(lambda *_: fixture.controller.tray("Открыть"), "note", "synthetic")
                    except RuntimeError as error:
                        errors.append(str(error))
                        raise RuntimeError("Windows installer acceptance failed at fixture I605") from None

                with (patch.object(tray, "time", fixture),
                      patch.object(threading, "Thread", InlineProbeThread)):
                    locations, other = self.cli_failure(fail)
                self.assertEqual(other, ["::error::Windows installer acceptance failed at fixture I605"])
                self.assertEqual([entry.split(":")[0] for entry in locations[:2]], ["gui", "write"])
                self.assertTrue(locations[-1].startswith("tray:"))
                terminal_locations.setdefault(reason, set()).add(locations[-1])
                self.assertAlmostEqual(fixture.now, 15.0)
                self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
                self.assertEqual(fixture.cancels, [])
                self.assertEqual(errors, ["Windows write fixture guard: tray popup timeout: " + reason])
                self.assertEqual(len(fixture.shell_window_probes), shell_calls)
                for sampled_at, prior_posts in fixture.shell_window_probes:
                    self.assertGreaterEqual(sampled_at, 14.75)
                    self.assertLess(sampled_at, 15.0)
                    self.assertEqual(prior_posts, 1)
        self.assertEqual(terminal_locations.keys(), expected_classes)
        self.assertEqual({len(values) for values in terminal_locations.values()}, {1})
        self.assertEqual(len(set().union(*terminal_locations.values())), len(expected_classes))


class TrayReadinessTest(unittest.TestCase):
    def assert_opened(self, fixture):
        self.assertEqual([post[1:] for post in fixture.posts],
                         [(601, 6002, 0, 0x0204), (601, 0x0111, 37001, 0)])
        self.assertEqual(fixture.cancels, [(601, 0x001F, 0, 0)])

    def test_waits_briefly_for_late_owned_tray_icon_before_single_post(self):
        fixture = TrayFixture()
        fixture.rect = lambda: 0 if fixture.now >= 0.2 else -2147467259
        fixture.on_post = lambda: fixture.now >= 0.2
        with (patch.object(tray, "time", fixture),
              patch.object(threading, "Thread", InlineProbeThread)):
            try:
                fixture.controller.tray("Открыть")
            except RuntimeError as err:
                self.fail(f"the sole tray callback was sent before icon readiness: {err}")
        self.assert_opened(fixture)
        self.assertGreaterEqual(fixture.posts[0][0], 0.2)
        self.assertLessEqual(fixture.posts[0][0], 1.0)
        self.assertEqual(set(fixture.cursor_sizes), {8})
        size, hwnd_offset, guid_offset = (40, 8, 20) if ctypes.sizeof(ctypes.c_void_p) == 8 else (28, 4, 12)
        self.assertEqual(set(fixture.rect_inputs), {(size, 601, 2, bytes(16), 16, hwnd_offset, guid_offset)})

    def test_unavailable_icon_diagnostic_still_allows_delayed_real_popup(self):
        fixture = TrayFixture()
        fixture.rect = lambda: 1  # S_FALSE must not be mistaken for S_OK.
        fixture.show_delay = 13.5
        with (patch.object(tray, "time", fixture),
              patch.object(threading, "Thread", InlineProbeThread)):
            fixture.controller.tray("Открыть")
        self.assert_opened(fixture)
        self.assertIn("rect", fixture.probes)
        self.assertGreater(fixture.posts[0][0], 0)
        self.assertLessEqual(fixture.posts[0][0], 1.0)
        self.assertLessEqual(fixture.now, 15.0)

    def test_rejects_changed_owner_thread_or_popup_before_post(self):
        for attribute, changed in (("owner", 606), ("owner_thread", 607), ("show_after", 0.0), ("enum", None)):
            with self.subTest(attribute=attribute):
                fixture = TrayFixture()

                def change():
                    if attribute == "enum":
                        fixture.controller.enum = lambda *_: False
                    else:
                        setattr(fixture, attribute, changed)
                    return -2147467259

                fixture.rect = change
                with (patch.object(tray, "time", fixture),
                      patch.object(threading, "Thread", InlineProbeThread)):
                    with self.assertRaisesRegex(RuntimeError, r"ownership changed|menu initially closed|enumerate app windows"):
                        fixture.controller.tray("Открыть")
                self.assertEqual(fixture.posts, [])
                self.assertEqual(fixture.cancels, [])

    def test_rejects_owner_change_while_waiting_for_popup(self):
        fixture = TrayFixture()

        def change():
            fixture.owner_thread = 607
            return True

        fixture.on_post = change
        with (patch.object(tray, "time", fixture),
              patch.object(threading, "Thread", InlineProbeThread)):
            with self.assertRaisesRegex(RuntimeError, "ownership changed"):
                fixture.controller.tray("Открыть")
        self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
        self.assertEqual(fixture.cancels, [])

    def test_hung_shell_probe_cannot_block_post_or_timeout_report(self):
        for hung_api in ("rect", "shell_window"):
            with self.subTest(hung_api=hung_api):
                fixture = TrayFixture()
                fixture.on_post = lambda: False
                entered, finished, release = threading.Event(), threading.Event(), threading.Event()

                def hang():
                    entered.set()
                    try:
                        release.wait(timeout=3)
                        return 0
                    finally:
                        finished.set()

                start_thread = threading.Thread.start

                def start_probe(thread):
                    healthy_preflight = hung_api == "shell_window" and not fixture.posts
                    start_thread(thread)
                    # Freeze fixture time until the preflight reply is queued,
                    # or until the worker enters the call that must hang.
                    if healthy_preflight:
                        thread.join(timeout=2)
                        self.assertFalse(thread.is_alive(), "the synthetic preflight failed to finish")
                    else:
                        self.assertTrue(entered.wait(timeout=2), "the synthetic diagnostic did not run")

                fixture.rect = lambda: -2147467259 if fixture.posts else 0
                setattr(fixture, hung_api, hang)
                try:
                    with (patch.object(tray, "time", fixture),
                          patch.object(threading.Thread, "start", start_probe)):
                        with self.assertRaisesRegex(RuntimeError, "diagnostic unknown"):
                            fixture.controller.tray("Открыть")
                    self.assertTrue(entered.is_set(), "the synthetic diagnostic did not run")
                    self.assertFalse(finished.is_set(), "the controller waited for the hung diagnostic")
                    self.assertEqual(fixture.probes.count("rect"), 1 if hung_api == "rect" else 2)
                    self.assertEqual(len(fixture.shell_window_probes), int(hung_api == "shell_window"))
                    self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
                    self.assertEqual(fixture.cancels, [])
                    self.assertAlmostEqual(fixture.now, 15.0)
                finally:
                    release.set()
                    if entered.is_set():
                        self.assertTrue(finished.wait(timeout=2), "the synthetic diagnostic failed to stop")

    def test_completed_preflight_probe_does_not_supply_stale_timeout_evidence(self):
        fixture = TrayFixture()
        fixture.on_post = lambda: False
        delayed = []
        measurements = []

        def rect():
            hr = -2147467259 if fixture.posts else 1
            measurements.append((bool(fixture.posts), hr))
            return hr

        class LateProbeQueue(Queue):
            def put(self, item, block=True, timeout=None):
                if fixture.now == 0:
                    delayed.append((self, item))
                else:
                    super().put(item, block, timeout)

        def sleep(seconds):
            fixture.now += seconds
            if fixture.now >= 2 and delayed:
                queue, item = delayed.pop()
                queue.put_nowait(item)

        fixture.rect = rect
        with (patch.object(tray, "time", fixture), patch.object(tray, "Queue", LateProbeQueue),
              patch.object(fixture, "sleep", sleep), patch.object(threading, "Thread", InlineProbeThread)):
            with self.assertRaisesRegex(RuntimeError, r"timeout: shell icon rect E_FAIL; shell window not observed\Z"):
                fixture.controller.tray("Открыть")
        self.assertEqual(measurements, [(False, 1), (True, -2147467259)])
        self.assertEqual(delayed, [])
        self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
        self.assertEqual(fixture.cancels, [])
        self.assertEqual(len(fixture.shell_window_probes), 1)

    def test_incomplete_thread_enumeration_after_cancel_does_not_prove_dismissal(self):
        for failure in ("failed", "empty", "unknown_owner", "unknown_class", "lookup_raised"):
            with self.subTest(failure=failure):
                fixture = TrayFixture()

                def cancel(*args):
                    shown = fixture.show_after
                    accepted = fixture.cancel(*args)
                    fixture.show_after = shown
                    if failure in ("failed", "empty"):
                        fixture.controller.enum_thread = lambda *_: failure == "empty"
                    elif failure == "unknown_class":
                        fixture.controller.class_name = (
                            lambda hwnd, *args: 0 if hwnd == fixture.popup else fixture.class_name(hwnd, *args)
                        )
                    else:
                        def pid(hwnd, process):
                            if hwnd != fixture.popup:
                                return fixture.pid(hwnd, process)
                            if failure == "lookup_raised":
                                raise OSError("synthetic lookup failure")
                            return 0

                        def native_enum(*args):
                            try:
                                return fixture.enum_thread(*args)
                            except OSError:
                                return True  # exceptions cannot propagate out of a native ctypes callback

                        fixture.controller.pid = pid
                        fixture.controller.enum_thread = native_enum
                    return accepted

                fixture.controller.send_timeout = cancel
                with (patch.object(tray, "time", fixture),
                      patch.object(threading, "Thread", InlineProbeThread)):
                    error = OSError if failure == "lookup_raised" else RuntimeError
                    reason = (r"enumerate app thread windows|missing from thread enumeration"
                              r"|thread window ownership changed|thread window class unavailable|synthetic lookup failure")
                    with self.assertRaisesRegex(error, reason):
                        fixture.controller.tray("Открыть")
                self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
                self.assertEqual(fixture.cancels, [(601, 0x001F, 0, 0)])

    def test_preflight_reply_arriving_during_terminal_probe_is_not_timeout_evidence(self):
        fixture = TrayFixture()
        fixture.on_post = lambda: False
        fixture.rect = lambda: 0 if fixture.now < 10 else -2147467259

        class DelayedReplyQueue(Queue):
            # Hold the first successful result as if Explorer were still in
            # flight, then release it only during a terminal blocking wait.
            def __init__(self, *, maxsize):
                super().__init__(maxsize=maxsize)
                self.delay = fixture.now == 0
                self.held = None

            def put(self, item, block=True, timeout=None):
                if self.delay:
                    self.held = item
                else:
                    super().put(item, block, timeout)

            def get(self, block=True, timeout=None):
                if block and self.delay and fixture.now > 14.7 and self.held is not None:
                    self.delay = False
                    super().put(self.held)
                return super().get(block, timeout)

        with (patch.object(tray, "time", fixture), patch.object(tray, "Queue", DelayedReplyQueue),
              patch.object(threading, "Thread", InlineProbeThread)):
            with self.assertRaisesRegex(RuntimeError, r"timeout: diagnostic unknown\Z"):
                fixture.controller.tray("Открыть")
        self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
        self.assertEqual(fixture.cancels, [])
        self.assertEqual(fixture.shell_window_probes, [])

        # A fresh reply that becomes visible after the budget is also not
        # evidence, even if the wait itself returns a result instead of Empty.
        fixture = TrayFixture()
        fixture.on_post = lambda: False
        fixture.rect = lambda: 1 if fixture.posts else 0

        class OverdueReplyQueue(Queue):
            def get(self, block=True, timeout=None):
                result = super().get(block, timeout)
                if block and fixture.posts:
                    fixture.now = 15.01
                return result

        with (patch.object(tray, "time", fixture), patch.object(tray, "Queue", OverdueReplyQueue),
              patch.object(threading, "Thread", InlineProbeThread)):
            with self.assertRaisesRegex(RuntimeError, r"timeout: diagnostic unknown\Z"):
                fixture.controller.tray("Открыть")
        self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
        self.assertEqual(fixture.cancels, [])
        self.assertEqual(fixture.shell_window_probes, [])

    def test_popup_first_observed_after_deadline_is_not_acted_on(self):
        for slow_step in ("wake", "enumerate"):
            with self.subTest(slow_step=slow_step):
                fixture = TrayFixture()
                fixture.show_delay = 15.1
                normal_enum = fixture.enum_thread
                normal_sleep = fixture.sleep

                def sleep(seconds):
                    normal_sleep(seconds + (0.7 if fixture.now >= 14.9 and slow_step == "wake" else 0))

                def enum_thread(thread, callback, context):
                    if slow_step == "enumerate" and 14.9 <= fixture.now < 15:
                        normal_sleep(0.7)
                    return normal_enum(thread, callback, context)

                fixture.controller.enum_thread = enum_thread
                with (patch.object(tray, "time", fixture), patch.object(fixture, "sleep", sleep),
                      patch.object(threading, "Thread", InlineProbeThread)):
                    with self.assertRaisesRegex(RuntimeError, "tray popup timeout"):
                        fixture.controller.tray("Открыть")
                self.assertGreater(fixture.now, 15.0)
                self.assertEqual([post[1:] for post in fixture.posts], [(601, 6002, 0, 0x0204)])
                self.assertEqual(fixture.cancels, [])


class DeliveryEvidenceTest(unittest.TestCase):
    def test_requires_fresh_exact_ack_then_controlled_pull(self):
        # A previous ACK, a 200 that only accepted some rows, or a pull before
        # this push must not pass even if the native UI reports sync complete.
        note = ("notes", "note")
        child = ("task_checkboxes", "child")
        held = ("notes", "legacy")
        both = frozenset((note, child))
        only_note = frozenset((note,))
        empty = frozenset()
        ack = ("push", 200, both, both)
        pull = ("pull", 200, empty, both)
        prior = (ack, pull)
        self.assertTrue(hasattr(SyncMode, "delivered_since"), "fresh exact ACK/pull is not checked")
        cases = (
            ((), False),
            ((ack,), False),
            ((pull, ack), False),
            ((("push", 200, both, only_note), pull), False),
            ((("push", 200, both | {held}, both | {held}), pull), False),
            ((ack, ("pull", 409, empty, both)), False),
            ((ack, ("pull", 200, empty, only_note)), False),
            ((ack, pull), True),
        )
        for later, expected in cases:
            with self.subTest(later=later):
                self.assertIs(SyncMode.delivered_since(prior + later, prior, both), expected)
        self.assertFalse(SyncMode.delivered_since((ack, pull), (("push", 409, both, empty),), both))


class DenialEvidenceTest(unittest.TestCase):
    def test_distinguishes_authentication_unavailable_and_an_unknown_outcome(self):
        self.assertTrue(hasattr(install, "bridge_denied_before_dispatch"),
                        "pre-dispatch denial is not distinguished from transport failure")
        prefix = b"keyboard-helper-mcp: "
        auth = prefix + b"Could not authenticate the desktop MCP connection; check the app and credential\r\n"
        unavailable = prefix + b"Desktop MCP endpoint is unavailable; start the desktop app and enable MCP\n"
        unknown = prefix + b"No valid reply after sending a desktop request; the outcome is unknown. Do not blindly retry\n"
        check = install.bridge_denied_before_dispatch
        self.assertTrue(check(1, b"", auth, endpoint_present=True))
        self.assertTrue(check(1, b"", unavailable, endpoint_present=False))
        self.assertFalse(check(1, b"", auth, endpoint_present=False))
        self.assertFalse(check(1, b"", unavailable, endpoint_present=True))
        self.assertFalse(check(1, b"", unknown, endpoint_present=True))
        self.assertFalse(check(1, b'{"result":{"replayed":true}}\n', auth, endpoint_present=True))
        self.assertFalse(check(0, b"", auth, endpoint_present=True))


class PublicationProxyTest(unittest.TestCase):
    def test_local_deny_proxy_observes_telegraph_and_never_tunnels(self):
        fixture = windows.Fixture()
        self.assertTrue(hasattr(windows, "denied_egress"), "direct Telegra.ph attempts are not observable")
        with windows.denied_egress(fixture) as port:
            for url, recorded in (("example.invalid:443", False), ("API.TELEGRa.PH.:443", True)):
                with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as proxy:
                    proxy.request("CONNECT", url)
                    response = proxy.getresponse()
                    self.assertEqual((response.status, response.read()), (403, b""))
                self.assertIs(fixture.proxy_publication.is_set(), recorded)
        with self.assertRaisesRegex(RuntimeError, "Unexpected desktop publication attempt"):
            fixture.no_publication_attempts()
