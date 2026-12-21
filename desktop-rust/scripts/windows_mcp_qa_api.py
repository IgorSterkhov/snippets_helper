"""Private pipe worker; run only with Python -I -B. No server app or config."""

import asyncio
from datetime import datetime
import json
import logging
from pathlib import Path
import secrets
import sys
from types import ModuleType
from uuid import UUID


def need(condition):
    if not condition:
        raise RuntimeError("Isolated QA API contract failed")


def publish(result):
    print(json.dumps(result, ensure_ascii=True, separators=(",", ":")), flush=True)


async def serve(blocked):
    from fastapi import FastAPI
    import httpx
    from sqlalchemy import event, select
    from sqlalchemy.ext.asyncio import AsyncSession
    from sqlalchemy.orm import Session

    from api.database import engine, async_session, get_db
    from api.models import Base, ShareLink, TABLE_MODELS, TelegraphPage, User
    from api.routes import share_links, sync

    # PostgreSQL's native GUID adaptation is not available in SQLite. Keep
    # this hook in the child process and let the unchanged routes do the push,
    # commit, auth, serialization and public content rendering.
    @event.listens_for(Session, "before_flush")
    def translate_fixture_uuids(session, *_):
        need(session.get_bind().dialect.name == "sqlite")
        for item in session.dirty | session.new:
            for name in ("folder_uuid", "category_uuid", "status_uuid", "task_uuid", "parent_uuid"):
                value = getattr(item, name, None)
                if isinstance(value, str):
                    setattr(item, name, UUID(value))

    app = FastAPI()
    app.include_router(sync.router, prefix="/v1")
    app.include_router(share_links.public_router)

    async def atomic_push(client, data, headers):
        # The unchanged route may commit a subset and return per-row conflicts.
        # Its commit (and the auth dependency's last-seen commit) may flush, but
        # must not commit this outer QA transaction before we see the real ACK.
        # The private worker serves one request at a time.
        expected = sorted((table, row["uuid"]) for table, rows in data["changes"].items() for row in rows)
        async with engine.connect() as conn, conn.begin() as transaction:
            async with AsyncSession(bind=conn, join_transaction_mode="rollback_only", expire_on_commit=False) as session:
                async def qa_session():
                    yield session

                app.dependency_overrides[get_db] = qa_session
                try:
                    request = await client.post("/v1/sync/push", json=data, headers=headers)
                finally:
                    del app.dependency_overrides[get_db]
            if request.status_code != 200:
                await transaction.rollback()
                return [request.status_code, {}]
            payload = request.json()
            accepted = sorted((table, identifier) for table, ids in payload["accepted_uuids"].items()
                              for identifier in ids)
            if (payload["status"] != "ok" or payload["accepted"] != len(expected) or accepted != expected
                    or payload["conflicts"] or payload["rejected_uuids"]):
                await transaction.rollback()
                return [409, {}]
            await transaction.commit()
            return [200, payload]

    try:
        seed = json.loads(sys.stdin.buffer.readline(1024 * 1024))
        user = UUID(seed["account"])
        public = {kind: UUID(seed[kind]) for kind in ("note", "shortcut")}
        tokens = {kind: secrets.token_urlsafe(32) for kind in public}
        unseen = secrets.token_urlsafe(32)
        async with engine.begin() as conn:
            await conn.run_sync(Base.metadata.create_all)
        async with async_session() as db:
            db.add(User(id=user, api_key=seed["key"]))
            for table, rows in seed["rows"].items():
                need(table in {"notes", "note_folders", "shortcuts", "tasks", "task_checkboxes", "task_links"})
                for row in rows:
                    fields = {k: (datetime.fromisoformat(v) if k in {"created_at", "updated_at"}
                                  else UUID(v) if k == "uuid" else v) for k, v in row.items()}
                    db.add(TABLE_MODELS[table](user_id=user, **fields))
            db.add_all(ShareLink(token=tokens[kind], user_id=user, item_type=kind, item_uuid=identifier)
                       for kind, identifier in public.items())
            await db.commit()
        need(not blocked)
        publish({"ready": True})

        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app),
                                     base_url="https://127.0.0.1", trust_env=False) as client:
            for line in iter(lambda: sys.stdin.buffer.readline(1100 * 1024), b""):
                op, data = json.loads(line)
                if op == "push":
                    result = await atomic_push(client, data, {"Authorization": "Bearer " + seed["key"]})
                elif op == "pull":
                    request = await client.post("/v1/sync/pull", json=data,
                                                headers={"Authorization": "Bearer " + seed["key"]})
                    # FastAPI error data can contain part of an input. Don't
                    # propagate it to the TLS client or diagnostics.
                    result = [request.status_code, request.json() if request.status_code == 200 else {}]
                elif op == "public":
                    for kind, field in (("note", "content"), ("shortcut", "value")):
                        payload = await client.get(f"/v1/public/share/{tokens[kind]}")
                        page = await client.get(f"/share/{tokens[kind]}")
                        need(payload.status_code == page.status_code == 200
                             and payload.json().get(field) == data[kind]
                             and data[kind] in page.text
                             and seed["private_text"] not in page.text)
                    need((await client.get(f"/v1/public/share/{unseen}")).status_code == 404
                         and (await client.get(f"/share/{unseen}")).status_code == 404)
                    async with async_session() as db:
                        links = (await db.execute(select(ShareLink))).scalars().all()
                        need(len(links) == 2 and all(r.is_active and r.user_id == user
                             and public.get(r.item_type) == r.item_uuid
                             and tokens[r.item_type] == r.token for r in links))
                        need(not (await db.execute(select(TelegraphPage.id))).first())
                    result = {"public": True}
                elif op == "stop":
                    need(not blocked)
                    publish({"stopped": True})
                    return
                else:
                    raise RuntimeError("Unexpected QA operation")
                need(not blocked)
                publish(result)
    finally:
        await engine.dispose()


def main():
    need(sys.flags.isolated and sys.flags.dont_write_bytecode and "api.config" not in sys.modules)
    # On Windows the event loop may create its internal self-wakeup pair over
    # loopback. Do this before allowing any API or third-party imports.
    loop = asyncio.new_event_loop()
    blocked = []

    def deny(event, args):
        prohibited = (event in {"socket.connect", "socket.bind", "socket.sendto", "socket.getaddrinfo", "socket.getnameinfo",
                                "socket.gethostbyname", "socket.gethostbyaddr", "subprocess.Popen", "os.system",
                                "os.exec", "os.spawn", "os.posix_spawn", "os.startfile"}
                      or (event == "sqlite3.connect" and args[0] != ":memory:")
                      or (event == "open" and isinstance(args[0], (str, bytes))
                          and Path(args[0] if isinstance(args[0], str) else args[0].decode(errors="replace")).name.lower().startswith(".env")))
        if prohibited:
            blocked.append(event)
            raise PermissionError("I/O disabled for the isolated QA API")

    sys.addaudithook(deny)
    logging.disable(logging.CRITICAL)
    config = ModuleType("api.config")
    config.DATABASE_URL = "sqlite+aiosqlite:///:memory:"
    sys.modules["api.config"] = config
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
    try:
        loop.run_until_complete(serve(blocked))
    finally:
        loop.close()


if __name__ == "__main__":
    try:
        main()
    except Exception:
        # Never emit response bodies, inputs, public tokens or tracebacks.
        raise SystemExit(1) from None
