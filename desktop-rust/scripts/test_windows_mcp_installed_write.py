"""Portable checks of installed QA evidence; never start an installed app here."""

from contextlib import closing
import http.client
import unittest

import windows_mcp_install_smoke as install
import windows_conflict_smoke as windows
from windows_mcp_sync_peer import SyncMode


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
