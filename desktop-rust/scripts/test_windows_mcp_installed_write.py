"""Portable checks of installed QA evidence; never start an installed app here."""

import argparse
from contextlib import ExitStack, closing, redirect_stderr, redirect_stdout
import http.client
from io import StringIO
import os
from pathlib import Path
import runpy
import unittest
from unittest.mock import patch

import windows_mcp_install_smoke as install
import windows_conflict_smoke as windows
import windows_mcp_installed_ui as ui
import windows_mcp_installed_write as write
from windows_mcp_sync_peer import SyncMode
import windows_mcp_tray as tray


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
