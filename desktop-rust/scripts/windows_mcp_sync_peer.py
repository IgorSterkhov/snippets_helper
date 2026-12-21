"""Exact per-batch authorization and real route adapter for MCP-only QA."""

from collections import deque
from contextlib import contextmanager
import json
import os
from pathlib import Path
from queue import Empty, Full, Queue
import subprocess
import sys
from threading import RLock, Thread

from windows_mcp_write_profile import exact_path, require, uuid4


class RouteWorker:
    def __init__(self, process):
        self.process = process
        self._usable = True
        self.lines = Queue(maxsize=1)
        self.reader = Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        while True:
            line = self.process.stdout.readline(2 * 1024 * 1024)
            try:
                self.lines.put(line, timeout=4)
            except Full:
                return
            if not line:
                return

    def exchange(self, message):
        require(self._usable, "worker exchange invalidated")
        encoded = json.dumps(message, ensure_ascii=True, separators=(",", ":")).encode("ascii")
        require(len(encoded) < 1100 * 1024, "worker frame")
        try:
            self.process.stdin.write(encoded + b"\n")
            self.process.stdin.flush()
            line = self.lines.get(timeout=10)
            require(0 < len(line) < 2 * 1024 * 1024 and line.endswith(b"\n"), "worker reply")
            return json.loads(line)
        except (Empty, OSError, RuntimeError, ValueError):
            # Pipe frames are sequential. After an uncertain exchange, a late
            # ACK (possibly for the same UUIDs) can never answer another call.
            self._usable = False
            raise RuntimeError("Isolated QA API unavailable") from None


@contextmanager
def isolated_routes(tmp, seed):
    # No inherited key, project environment or Python path. The child's
    # audit hook independently denies outbound I/O and disk SQLite.
    exact_path(tmp, directory=True)
    worker = exact_path(Path(__file__).absolute().with_name("windows_mcp_qa_api.py"))
    keep = {"SYSTEMROOT", "WINDIR"} if os.name == "nt" else set()
    env = {k: v for k, v in os.environ.items() if k.upper() in keep}
    with subprocess.Popen([sys.executable, "-I", "-B", str(worker)], cwd=tmp, env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as process:
        routes = RouteWorker(process)
        try:
            require(routes.exchange(seed) == {"ready": True}, "worker ready")
            yield routes
            require(routes.exchange(["stop", {}]) == {"stopped": True}
                    and process.wait(timeout=5) == 0, "worker exit")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)
            routes.reader.join(timeout=2)


def batch_identities(request, account, original, permitted):
    if set(request) != {"changes"} or not isinstance(request["changes"], dict):
        return None
    identities = set()
    for table, rows in request["changes"].items():
        if table not in permitted or not isinstance(rows, list) or not rows:
            return None
        for row in rows:
            if not isinstance(row, dict):
                return None
            identifier = row.get("uuid")
            if (not uuid4(identifier) or identifier == original or identifier not in permitted[table]
                    or (table, identifier) in identities
                    or row.get("user_id") not in (None, "", account)
                    or not isinstance(row.get("is_deleted", False), bool)):
                return None
            properties = permitted[table][identifier]
            allow_delete = properties.get("allow_delete", False)
            if row.get("is_deleted", False) and not allow_delete:
                return None
            if not row.get("is_deleted", False) and any(
                    row.get(k) != v for k, v in properties.items() if k != "allow_delete"):
                return None
            identities.add((table, identifier))
    return frozenset(identities) if identities else None


class SyncMode:
    def __init__(self, fixture, routes, permitted):
        self._fixture = fixture
        self._routes = routes
        self._permitted = permitted
        self._accepting = False
        self._closed = False
        self._events = deque(maxlen=256)
        self._watermarks = deque(maxlen=256)
        self._lock = RLock()

    def set_accepting(self, accepting):
        with self._lock:
            require(type(accepting) is bool and not self._closed, "sync mode")
            self._accepting = accepting

    def close(self):
        with self._lock:
            self._accepting = False
            self._closed = True

    def events(self):
        """Immutable events: (operation, status, submitted IDs, confirmed IDs)."""
        with self._lock:
            require(len(self._events) < self._events.maxlen, "peer evidence buffer exhausted")
            return tuple(self._events)

    @staticmethod
    def delivered_since(events, checkpoint, batch, *, affected=None):
        return bool(SyncMode._delivery_positions(events, checkpoint, batch, affected=affected))

    @staticmethod
    def _delivery_positions(events, checkpoint, batch, *, affected):
        # If the bounded event buffer wrapped, the older proof is no longer
        # attributable to this action. An independent snapshot is not this pull.
        if not batch or events[:len(checkpoint)] != checkpoint:
            return ()
        affected = batch if affected is None else affected
        acknowledged = False
        matches = []
        for index, (operation, status, submitted, confirmed) in enumerate(events[len(checkpoint):], len(checkpoint)):
            if operation == "push" and status == 200:
                if submitted != batch or confirmed != batch or acknowledged:
                    return ()
                acknowledged = True
            if operation == "pull" and status == 200 and acknowledged and affected <= confirmed:
                matches.append(index)
        return tuple(matches)

    def delivery_watermarks(self, checkpoint, batch, *, affected):
        with self._lock:
            positions = self._delivery_positions(self.events(), checkpoint, batch, affected=affected)
            return tuple(self._watermarks[index] for index in positions)

    def _observe(self, operation, status, submitted, confirmed, watermark=None):
        self._events.append((operation, status, submitted, confirmed))
        self._watermarks.append(watermark)

    def request(self, operation, request):
        with self._lock:
            if self._closed:
                return 409, {}
            if operation == "push":
                submitted = batch_identities(request, self._fixture.account, self._fixture.note, self._permitted)
                if not self._accepting or submitted is None:
                    self._observe("push", 409, submitted or frozenset(), frozenset())
                    return 409, {}
            elif operation == "pull" and set(request) == {"last_sync_at"}:
                submitted = frozenset()
            else:
                return 400, {}
            status, response = self._routes.exchange([operation, request])
            confirmed = frozenset()
            watermark = None
            if status == 200 and operation == "push":
                confirmed = frozenset((table, identifier)
                                      for table, ids in response["accepted_uuids"].items() for identifier in ids)
                require(confirmed == submitted and response["accepted"] == len(confirmed), "API ACK")
            elif status == 200:
                confirmed = frozenset((table, row["uuid"]) for table, rows in response["changes"].items() for row in rows)
                require(all(identifier != self._fixture.note for _, identifier in confirmed), "held note in MCP pull")
                watermark = response.get("server_time")
                require(isinstance(watermark, str) and 0 < len(watermark) <= 64, "API pull watermark")
            self._observe(operation, status, submitted, confirmed, watermark)
            return status, response

    def snapshot(self):
        """Independent authenticated full API pull (read-only; no app cursor)."""
        with self._lock:
            require(not self._closed, "sync mode")
            status, body = self._routes.exchange(["pull", {"last_sync_at": None}])
            require(status == 200, "API snapshot")
            return body["changes"]

    def assert_public(self, note, shortcut):
        """Assert public JSON + HTML for the exact two original tokens."""
        with self._lock:
            require(not self._closed and self._routes.exchange(
                ["public", {"note": note, "shortcut": shortcut}]) == {"public": True}, "public content")


@contextmanager
def mcp_sync_mode(tmp, fixture, seed, permitted):
    require(fixture.tls_identity is not None and fixture.mcp_sync is None
            and seed["account"] == fixture.account and seed["key"] == fixture.key
            and all(fixture.note not in ids for ids in permitted.values())
            and all(r["uuid"] != fixture.note for rows in seed["rows"].values() for r in rows), "sync fixture")
    with isolated_routes(tmp, seed) as routes:
        mode = SyncMode(fixture, routes, permitted)
        fixture.mcp_sync = mode
        try:
            yield mode
        finally:
            mode.close()
            fixture.mcp_sync = None
