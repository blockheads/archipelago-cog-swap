"""Exercise real transaction files, substituting only MultiServer and its gate."""

import asyncio
import hashlib
import json
import time
from pathlib import Path

import dedicated
import pytest
from dedicated import LIMITS, SAVE, WORLD, ZIP, Reject, Room


class Game:
    online = False
    gate = False
    stops = 0
    fail = False
    on_start = None

    def running(self):
        return self.online

    def admit(self):
        assert self.online
        self.gate = True

    async def start(self, folder, seed):
        assert not self.gate and not self.online
        self.folder = folder
        self.online = True
        if self.on_start:
            self.on_start()
        if self.fail:
            self.fail = False
            raise Reject("wrong_seed", "bad startup")
        assert seed == "123"

    async def stop(self, rollback=False):
        if not rollback:
            assert self.online
            self.stops += 1
            (self.folder / SAVE).write_bytes(b"last check")
        self.gate = self.online = False


def call(room, op, path=None, **kw):
    return asyncio.run(
        room.operate({"op": op, "revision": room.state["revision"], **kw}, path)
    )


def upload(room, op, name, data, **kw):
    path = room.incoming / name
    path.write_bytes(data)
    return call(
        room,
        op,
        path,
        name=name,
        size=len(data),
        sha256=hashlib.sha256(data).hexdigest(),
        **kw,
    )


def reserve(room, kind="swap", **kw):
    return call(
        room,
        "reserve",
        kind=kind,
        confirm={"swap": "SWAP", "generate": "NEW", "restore": "RESTORE"}[kind],
        **kw,
    )


def stage(room, job, names=LIMITS):
    for name in names:
        upload(room, "stage", name, b"candidate " + name.encode(), job=job["id"])


def commit(room, job):
    return call(
        room,
        "commit",
        job=job["id"],
        final=job.get("final"),
        seed="123",
        active="b" * 64,
    )


@pytest.fixture
def draft(tmp_path):
    room = Room(tmp_path, Game(), "example:38282")
    upload(room, "edit", ZIP, b"opaque draft")
    return room


def test_heartbeat_during_slow_upload(draft, monkeypatch):
    monkeypatch.setattr(dedicated, "HEARTBEAT_SECONDS", 0.01)
    data = b"pending changes"
    req = {
        "token": "test",
        "op": "edit",
        "name": ZIP,
        "revision": draft.state["revision"],
        "size": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    }

    async def test():
        async def handle(reader, writer):
            await dedicated.request(draft, b"test", reader, writer)

        async with await asyncio.start_server(handle, "127.0.0.1", 0) as server:
            reader, writer = await asyncio.open_connection(
                *server.sockets[0].getsockname()
            )
            writer.write(json.dumps(req).encode() + b"\n" + data[:1])
            try:
                assert await asyncio.wait_for(reader.readline(), 2) == b"\n"
                writer.write(data[1:])
                writer.write_eof()
                result = json.loads(await asyncio.wait_for(reader.read(), 2))
                assert result["ok"]["revision"] == req["revision"] + 1
                assert draft.current(ZIP).read_bytes() == data
            finally:
                writer.close()
                await writer.wait_closed()

    asyncio.run(test())


def test_game_tunnel_checks_token_and_gate():
    async def test():
        game = dedicated.Game(Path(__file__), None)

        async def handle(reader, writer):
            await game.relay(reader, writer, b"valid")

        async def exchange(server, token):
            reader, writer = await asyncio.open_connection(
                *server.sockets[0].getsockname()
            )
            writer.write(b"tunnel " + token + b"\n")
            data = await asyncio.wait_for(reader.read(), 2)
            writer.close()
            return data

        async def upstream(reader, writer):
            writer.write(b"game")
            writer.close()

        async with await asyncio.start_server(handle, "127.0.0.1", 0) as server:
            assert await exchange(server, b"valid") == b""
            async with await asyncio.start_server(upstream, "127.0.0.1", 0) as live:
                game.target = live.sockets[0].getsockname()[1]
                assert await exchange(server, b"invalid") == b""
                assert await exchange(server, b"valid") == b"1game"

    asyncio.run(test())


@pytest.fixture
def live(draft):
    job = reserve(draft, "generate")
    stage(draft, job)
    commit(draft, job)
    assert draft.game.gate and draft.state["version"] == 1
    return draft


def assert_preserved(room, original):
    assert room.game.gate and room.state == original
    assert room.current(SAVE).read_bytes() == b"last check"
    assert room.current(WORLD).read_bytes() == b"candidate current.archipelago"
    assert not room.journal.exists()


def test_revisions_and_one_writer(live):
    state = live.state
    archive = live.current(ZIP)
    upload(live, "edit", ZIP, b"edited")
    assert live.state["active"] == state["active"] and live.state["version"] == 1
    assert archive.read_bytes() != live.current(ZIP).read_bytes()
    with pytest.raises(Reject, match="room changed"):
        reserve(live, revision=state["revision"])
    assert live.game.stops == 0
    before = live.state
    job = reserve(live)
    assert job["final"] == hashlib.sha256(b"last check").hexdigest()
    assert not live.game.gate
    with pytest.raises(Reject, match="Another job"):
        reserve(live)
    with pytest.raises(Reject, match="Another job"):
        upload(live, "edit", ZIP, b"concurrent")
    with pytest.raises(Reject, match="Stage all three"):
        commit(live, job)
    stage(live, job)
    with pytest.raises(Reject, match="final save"):
        commit(live, {**job, "final": "0" * 64})
    call(live, "abort", job=job["id"])
    assert_preserved(live, before)
    with pytest.raises(Reject, match="expired"):
        commit(live, job)


def test_bad_first_start_and_failed_new_seed(draft):
    before = draft.state
    job = reserve(draft, "generate")
    stage(draft, job)
    draft.game.fail = True
    with pytest.raises(Reject, match="startup"):
        commit(draft, job)
    assert draft.state == before
    assert not draft.game.running() and not draft.game.gate
    assert draft.current(ZIP).read_bytes() == b"opaque draft"


@pytest.mark.parametrize("kind", ["swap", "generate"])
def test_candidate_gated_and_previous_restarted(live, kind):
    original = live.state
    job = reserve(live, kind)
    stage(live, job)
    assert live.game.gate == (kind == "generate")
    live.game.fail = True
    with pytest.raises(Reject, match="startup"):
        commit(live, job)
    assert_preserved(live, original)


@pytest.mark.parametrize("count", [0, 1, 2, 3])
@pytest.mark.parametrize("restart", [False, True])
def test_disconnect_at_every_stage(live, count, restart):
    original = live.state
    job = reserve(live)
    stage(live, job, list(LIMITS)[:count])
    if restart:
        live = Room(live.root, Game(), live.address)
        asyncio.run(live.recover(restart=True))
    else:
        live.job["deadline"] = time.time() - 1
        with pytest.raises(Reject, match="expired"):
            stage(live, job, [SAVE])
        asyncio.run(live.tick())
    assert_preserved(live, original)


def test_full_disk_during_backup_or_commit(live, monkeypatch):
    before = live.state
    with monkeypatch.context() as ctx:

        def full(*_):
            raise OSError(28, "disk full")

        ctx.setattr(live, "backup", full)
        with pytest.raises(OSError, match="disk full"):
            reserve(live)
    assert_preserved(live, before)
    job = reserve(live)
    stage(live, job)

    def fail_write(path, value):
        if path == live.pointer:
            raise OSError(28, "disk full")
        original(path, value)

    original = dedicated.write
    monkeypatch.setattr(dedicated, "write", fail_write)
    with pytest.raises(OSError, match="disk full"):
        commit(live, job)
    assert_preserved(live, before)


def test_lost_receipt_restore_and_corrupt_backup(live):
    job = reserve(live)
    stage(live, job)
    receipt = commit(live, job)
    backup = live.status()["backups"][0]
    fresh = Room(live.root, Game(), live.address)
    asyncio.run(fresh.recover(restart=True))
    assert call(fresh, "lookup", job=job["id"]) == receipt
    restored = reserve(fresh, "restore", backup=backup)
    assert commit(fresh, restored)["version"] == 3
    assert fresh.current(SAVE).read_bytes() == b"last check"
    assert call(fresh, "lookup", job=job["id"]) == receipt
    (fresh.backups / backup / ZIP).write_bytes(b"damaged")
    with pytest.raises(Reject, match="integrity"):
        reserve(fresh, "restore", backup=backup)
    assert fresh.game.gate and fresh.game.stops == 1


def test_interrupted_durable_publish_reopens_receipted_version(live, monkeypatch):
    job = reserve(live)
    stage(live, job)
    monkeypatch.setattr(
        live, "finish", lambda: (_ for _ in ()).throw(OSError("interrupted"))
    )
    with pytest.raises(OSError):
        commit(live, job)
    restart = Room(live.root, Game(), live.address)
    asyncio.run(restart.recover(restart=True))
    assert restart.game.gate and restart.state["live"] == job["id"]
    assert restart.lookup(job["id"])["version"] == 2
    assert not restart.journal.exists()


def test_autosave_overlaps_snapshot(live, monkeypatch):
    original = dedicated.shutil.copyfile
    count = 0

    def copy(src, dest):
        nonlocal count
        original(src, dest)
        count += 1
        if count == 1:
            src.write_bytes(b"new save")

    monkeypatch.setattr(dedicated.shutil, "copyfile", copy)
    old = live.state.copy()
    dest = live.incoming / SAVE
    stamp = call(live, "read", dest, name=SAVE)
    assert count == 2 and stamp["sha256"] == hashlib.sha256(b"new save").hexdigest()
    assert live.state == old and live.game.gate


@pytest.mark.parametrize("data", [b"short", b"incorrect", b"full body plus more"])
def test_bad_transfer_never_published(draft, data):
    async def test():
        reader = asyncio.StreamReader()
        reader.feed_data(data)
        reader.feed_eof()
        with pytest.raises(Reject, match="transfer|Transfer"):
            await dedicated.receive(
                reader,
                draft.incoming / ZIP,
                {
                    "size": 9,
                    "name": ZIP,
                    "sha256": hashlib.sha256(b"full body").hexdigest(),
                },
            )

    asyncio.run(test())
    assert draft.current(ZIP).read_bytes() == b"opaque draft"


def test_fresh_upload_invalidated_without_stopping_the_game(live):
    job = reserve(live, "generate")
    stage(live, job)
    assert not live.journal.exists()
    upload(live, "edit", ZIP, b"updated roster")
    with pytest.raises(Reject, match="expired"):
        commit(live, job)
    assert live.game.gate and live.game.stops == 0
    assert live.current(ZIP).read_bytes() == b"updated roster"
