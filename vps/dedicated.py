"""ACS Dedicated. Opaque room storage and supervised, gated MultiServer on Linux."""

import argparse
import asyncio
import contextlib
import fcntl
import hashlib
import json
import os
import re
import secrets
import shutil
import signal
import socket
import sys
import tempfile
import time
from pathlib import Path

from room import SAVE, WORLD, sync_dir, write

ZIP = "session.zip"
LIMITS = {WORLD: 512 << 20, SAVE: 512 << 20, ZIP: 1 << 30}
CHUNK = 256 << 10
HEARTBEAT_SECONDS = 5


class Reject(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


def require(ok, message="Invalid room operation.", code="invalid_request"):
    if not ok:
        raise Reject(code, message)


def digest(value):
    return isinstance(value, str) and re.fullmatch("[0-9a-f]{64}", value)


def tag():
    return secrets.token_hex(16)


def inventory(path):
    """Hash a fixed-name regular file. Detect both renames and in-place writes."""
    require(
        path.name in LIMITS and not path.is_symlink() and path.is_file(),
        "Incomplete room files.",
        "incomplete",
    )
    before = path.stat()
    require(0 < before.st_size <= LIMITS[path.name], "Invalid file length.")
    h = hashlib.sha256()
    with path.open("rb") as src:
        while chunk := src.read(CHUNK):
            h.update(chunk)
    after = path.stat()
    require(
        (before.st_ino, before.st_size, before.st_mtime_ns)
        == (after.st_ino, after.st_size, after.st_mtime_ns),
        "Save changed during snapshot.",
        "retry",
    )
    return {"size": after.st_size, "sha256": h.hexdigest()}


def snapshot(src, dst):
    """Verify a complete, consistent copy, including when an autosave overlaps it."""
    for attempt in range(5):
        try:
            stamp = inventory(src)
            shutil.copyfile(src, dst)
            with dst.open("rb") as f:
                os.fsync(f.fileno())
            if stamp == inventory(dst) == inventory(src):
                return stamp
        except (FileNotFoundError, Reject):
            if attempt == 4 or src.name != SAVE:
                raise
        time.sleep(0.1)
    raise Reject("retry", "Save changed during snapshot. Retry shortly.")


class Game:
    """Clients only reach the public listener. Each child has a fresh private port."""

    def __init__(self, binary, lock):
        self.binary = binary.resolve(strict=True)
        self.lock = lock
        self.child = self.target = self.port = None
        self.last_disconnect = None

    def running(self):
        return self.child is not None and self.child.returncode is None

    def admit(self):
        require(self.running(), "MultiServer exited during startup.", "startup")
        self.target = self.port

    async def relay(self, reader, writer, token=None):
        async def pump(src, dst):
            while data := await src.read(65536):
                dst.write(data)
                await dst.drain()

        other = None
        tasks = []
        try:
            if token is not None:
                try:
                    header = await asyncio.wait_for(reader.readline(), 10)
                except (asyncio.TimeoutError, ValueError):
                    return
                if not secrets.compare_digest(header, b"tunnel " + token + b"\n"):
                    return
            target = self.target
            if not target:
                return
            upstream, other = await asyncio.open_connection("127.0.0.1", target)
            if target != self.target:
                return
            if token is not None:
                writer.write(b"1")
                await writer.drain()
            tasks = [
                asyncio.create_task(pump(reader, other)),
                asyncio.create_task(pump(upstream, writer)),
            ]
            await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        except OSError:
            pass
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
            writer.close()
            if other:
                self.last_disconnect = time.monotonic()
                other.close()

    async def start(self, folder, seed):
        from websockets.asyncio.client import connect
        from websockets.exceptions import WebSocketException

        require(not self.running(), "Game is still running.")
        self.target = None
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        # Inherit the controller lock through the last save, even after SIGKILL
        # of the controller. A replacement process cannot race the old child.
        self.child = await asyncio.create_subprocess_exec(
            "setpriv",
            "--pdeathsig",
            "SIGINT",
            "--",
            self.binary,
            folder / WORLD,
            "--savefile",
            folder / SAVE,
            "--host",
            "127.0.0.1",
            "--port",
            str(self.port),
            pass_fds=(self.lock.fileno(),),
            cwd=self.binary.parent,
            stdin=asyncio.subprocess.PIPE,
            start_new_session=True,
        )
        end = time.monotonic() + 45
        while self.running() and time.monotonic() < end:
            try:
                async with connect(
                    f"ws://127.0.0.1:{self.port}",
                    open_timeout=2,
                    proxy=None,
                    close_timeout=1,
                ) as ws:
                    info = json.loads(await asyncio.wait_for(ws.recv(), 3))[0]
                    require(
                        info.get("cmd") == "RoomInfo" and info.get("seed_name") == seed,
                        "Candidate reported a different seed.",
                        "wrong_seed",
                    )
                await asyncio.sleep(0.25)
                if self.running():
                    return
            except (OSError, WebSocketException, asyncio.TimeoutError):
                await asyncio.sleep(0.2)
        raise Reject("startup", "MultiServer did not start with the expected game.")

    async def stop(self, rollback=False):
        self.target = None
        if not self.running():
            require(
                rollback, "MultiServer stopped before flushing progress.", "shutdown"
            )
            return
        self.child.send_signal(signal.SIGINT)
        try:
            result = await asyncio.wait_for(self.child.wait(), 60)
        except asyncio.TimeoutError:
            self.child.kill()
            result = await self.child.wait()
        require(
            rollback or result == 0,
            "MultiServer did not shut down cleanly.",
            "shutdown",
        )


class Room:
    def __init__(self, root, game, address, ttl=600):
        self.root, self.game, self.address, self.ttl = root, game, address, ttl
        self.pointer = root / "state.json"
        self.journal = root / ".acs-transaction.json"
        self.versions = root / "versions"
        self.backups = root / "backups"
        self.incoming = root / "incoming"
        self.receipts = root / "receipts"
        self.writer = asyncio.Lock()
        for folder in (self.versions, self.backups, self.incoming, self.receipts):
            folder.mkdir(exist_ok=True)
        if not self.pointer.exists():
            require(
                not any(self.versions.iterdir())
                and not self.journal.exists()
                and not (root / WORLD).exists(),
                "Use an empty, separate Dedicated room.",
            )
            write(
                self.pointer,
                {
                    "revision": 0,
                    "version": 0,
                    "active": "",
                    "seed": "",
                    "live": None,
                    "archive": None,
                    "previous": None,
                    "receipt": None,
                },
            )
        self.state = json.loads(self.pointer.read_text())
        self.job = None

    def current(self, name):
        if name == ZIP and self.state["archive"] is None:
            # A prebuilt Desktop draft. Even initialization needs no ZIP reader.
            return Path(__file__).parent / "draft" / ZIP
        key = "archive" if name == ZIP else "live"
        require(name in LIMITS and self.state[key], "No such room file.", "missing")
        return self.versions / self.state[key] / name

    def publish(self, **changes):
        state = {**self.state, **changes, "revision": self.state["revision"] + 1}
        try:
            write(self.pointer, state)
        finally:
            # If directory fsync failed after rename, recovery must follow the
            # actual pointer. Never roll back a published and receipted version.
            self.state = json.loads(self.pointer.read_text())

    def status(self):
        return {k: self.state[k] for k in ("revision", "version", "active", "seed")} | {
            "address": self.address or "127.0.0.1:38281",
            "tunnel_enabled": self.address is None,
            "draft": self.state["live"] is None,
            "busy": self.job is not None and not self.staging(),
            "backups": sorted(
                (p.name for p in self.backups.iterdir() if not p.name.startswith(".")),
                reverse=True,
            )[:100],
        }

    def check(self, req, *, job=False):
        require(
            type(req.get("revision")) is int
            and req["revision"] == self.state["revision"],
            "The room changed. Refresh and review the new revision.",
            "stale",
        )
        if job:
            require(
                self.job
                and self.job["id"] == req.get("job")
                and self.job["revision"] == req["revision"]
                and time.time() < self.job["deadline"],
                "Job expired or unknown.",
                "expired",
            )
        elif req["op"] == "read":
            return
        elif self.staging() and req["op"] in ("edit", "reset", "backup"):
            # The upload slot is not a reservation. Editing the roster
            # invalidates an in-flight fresh game before it can interrupt play.
            return
        else:
            require(
                not self.job and not self.journal.exists(),
                "Another job is in progress.",
                "busy",
            )

    def staging(self):
        return self.job and self.job["kind"] == "generate" and not self.job["stopping"]

    def lookup(self, job):
        require(isinstance(job, str) and re.fullmatch("[a-f0-9]{32}", job))
        if self.state["live"] == job:
            return self.state["receipt"]
        path = self.receipts / job
        if path.is_file():
            return json.loads(path.read_text())
        if self.job and job == self.job["id"]:
            return {"id": job, "status": "pending", "deadline": self.job["deadline"]}
        return {"id": job, "status": "unknown"}

    def backup(self):
        ident = time.strftime("%Y%m%d-%H%M%S", time.gmtime()) + "-" + tag()[:8]
        dest = self.backups / ident
        with tempfile.TemporaryDirectory(dir=self.backups, prefix=".copy-") as tmp:
            folder = Path(tmp)
            hashes = {n: snapshot(self.current(n), folder / n) for n in LIMITS}
            write(
                folder / "info.json",
                {
                    "files": hashes,
                    "active": self.state["active"],
                    "seed": self.state["seed"],
                },
            )
            folder.rename(dest)
            sync_dir(self.backups)
        return ident, hashes[SAVE]["sha256"]

    def restore_files(self, ident, dest):
        require(
            isinstance(ident, str) and re.fullmatch(r"\d{8}-\d{6}-[a-f0-9]{8}", ident)
        )
        source = self.backups / ident
        require(source.is_dir() and not source.is_symlink(), "Unknown backup.")
        info = json.loads((source / "info.json").read_text())
        for name in LIMITS:
            require(
                snapshot(source / name, dest / name) == info["files"][name],
                "Backup integrity check failed.",
                "corrupt",
            )
        return info

    def collect(self):
        keep = {self.state[k] for k in ("live", "archive", "previous")}
        if self.job:
            keep.add(self.job["id"])
        for folder in self.versions.iterdir():
            if folder.name not in keep:
                shutil.rmtree(folder)

    def finish(self):
        receipt = self.state.get("receipt")
        if receipt and not (self.receipts / receipt["id"]).exists():
            write(self.receipts / receipt["id"], receipt)
        self.journal.unlink(missing_ok=True)
        sync_dir(self.root)
        self.job = None
        self.collect()

    async def recover(self, restart=False):
        # The old trio is never overwritten. The sole durable pointer and its
        # receipt choose which version to reopen, at every crash boundary.
        self.state = json.loads(self.pointer.read_text())
        if restart:
            for item in self.incoming.iterdir():
                if item.is_dir():
                    shutil.rmtree(item)
                else:
                    item.unlink()
        if self.journal.exists():
            self.job = json.loads(self.journal.read_text())
        if self.job and self.job.get("stopping"):
            await self.game.stop(rollback=True)
        if self.state["live"] and not self.game.running():
            await self.game.start(self.current(WORLD).parent, self.state["seed"])
        if self.state["live"]:
            self.game.admit()
        self.finish()

    async def tick(self):
        async with self.writer:
            if (
                self.job
                and time.time() >= self.job["deadline"]
                or not self.job
                and self.state["live"]
                and not self.game.running()
            ):
                await self.recover()

    async def stop_and_backup(self):
        if self.state["live"]:
            require(self.game.running(), "The current game is offline.", "offline")
            needed = sum(self.current(name).stat().st_size for name in LIMITS) + (
                8 << 20
            )
            require(
                shutil.disk_usage(self.root).free >= needed,
                "Free space for a backup before stopping the game.",
                "disk_full",
            )
        self.job["stopping"] = True
        write(self.journal, self.job)
        if self.state["live"]:
            self.job["closed_at"] = time.monotonic()
            await self.game.stop()
            backup, final = await asyncio.to_thread(self.backup)
            self.job.update(backup=backup, final=final)
            write(self.journal, self.job)

    async def reserve(self, req):
        kind = req["kind"]
        require(kind in ("generate", "swap", "restore"))
        require(kind != "swap" or self.state["live"], "There is no live world to swap.")
        if self.state["live"] or kind == "restore":
            require(
                req.get("confirm")
                == {"generate": "NEW", "restore": "RESTORE", "swap": "SWAP"}[kind],
                "Confirm replacement first.",
            )
        ident = tag()
        folder = self.versions / ident
        folder.mkdir()
        self.job = {
            "id": ident,
            "kind": kind,
            "deadline": int(time.time()) + self.ttl,
            "revision": req["revision"],
            "files": {},
            "stopping": False,
        }
        try:
            if kind != "generate":
                write(self.journal, self.job)
            if kind == "swap":
                await self.stop_and_backup()
            elif kind == "restore":
                info = await asyncio.to_thread(
                    self.restore_files, req.get("backup"), folder
                )
                self.job.update(info)
            return {
                k: self.job[k] for k in ("id", "deadline", "final") if k in self.job
            }
        except BaseException:
            await self.recover()
            raise

    async def commit(self, req):
        job = self.job
        ident = job["id"]
        folder = self.versions / ident
        require(
            set(job["files"]) == set(LIMITS),
            "Stage all three files first.",
            "incomplete",
        )
        if job["kind"] == "restore":
            active, seed = job["active"], job["seed"]
        else:
            active, seed = req.get("active"), req.get("seed")
            require(digest(active) and isinstance(seed, str) and 0 < len(seed) <= 128)
        if job["kind"] == "swap":
            require(
                req.get("final") == job["final"] and seed == self.state["seed"],
                "The final save or seed does not match the reservation.",
                "stale_save",
            )
        try:
            for name, stamp in job["files"].items():
                require(
                    await asyncio.to_thread(inventory, folder / name) == stamp,
                    "Invalid staged file.",
                    "corrupt",
                )
            sync_dir(folder)
            sync_dir(self.versions)
            self.check(req, job=True)
            if not job["stopping"]:
                # A replacement seed stays online throughout generation and transfer.
                await self.stop_and_backup()
            await self.game.start(folder, seed)
            self.check(req, job=True)
            version = self.state["version"] + 1
            receipt = {
                "id": ident,
                "status": "committed",
                "version": version,
                "revision": self.state["revision"] + 1,
            }
            self.publish(
                live=ident,
                archive=ident,
                previous=None,
                version=version,
                seed=seed,
                active=active,
                receipt=receipt,
            )
            self.finish()
            self.game.admit()
            if "closed_at" in job:
                print(
                    f"Game gate closed for {time.monotonic() - job['closed_at']:.2f} s during {job['kind']}",
                    flush=True,
                )
            return receipt
        except BaseException:
            await self.recover()
            raise

    async def operate(self, req, path=None):
        op = req["op"]
        async with self.writer:
            if op == "status":
                return self.status()
            if op == "version":
                return {"version": self.state["version"]}
            if op == "lookup":
                return self.lookup(req["job"])
            if op == "read":
                name = req["name"]
                require(name in LIMITS)
                self.check(req, job="job" in req)
                if "job" in req:
                    require(name == SAVE and self.job["kind"] == "swap")
                stamp = await asyncio.to_thread(snapshot, self.current(name), path)
                if "job" in req:
                    require(self.job["final"] == stamp["sha256"], "Final save changed.")
                return stamp
            self.check(req, job=op in ("stage", "commit", "abort"))
            if op == "edit":
                ident = tag()
                folder = self.versions / ident
                folder.mkdir()
                path.replace(folder / ZIP)
                sync_dir(folder)
                sync_dir(self.versions)
                self.publish(archive=ident, previous=self.state["archive"])
                self.job = None
                self.collect()
                return self.status()
            if op == "reset":
                require(
                    req.get("confirm") == "RESET", "Confirm discarding pending changes."
                )
                self.publish(archive=self.state["live"], previous=self.state["archive"])
                self.job = None
                self.collect()
                return self.status()
            if op == "backup":
                require(self.state["live"], "No active game.")
                backup, _ = await asyncio.to_thread(self.backup)
                return {"backup": backup}
            if op == "reserve":
                return await self.reserve(req)
            if op == "stage":
                require(self.job["kind"] != "restore")
                name = req["name"]
                stamp = {k: req[k] for k in ("size", "sha256")}
                require(
                    self.job["files"].get(name, stamp) == stamp,
                    "A different file is already staged.",
                    "conflict",
                )
                path.replace(self.versions / self.job["id"] / name)
                self.job["files"][name] = stamp
                return {"staged": name}
            if op == "commit":
                return await self.commit(req)
            if op == "abort":
                await self.recover()
                return {"status": "aborted"}
            raise Reject("invalid_request", "Unknown operation.")


async def receive(reader, path, req):
    size = req["size"]
    require(
        type(size) is int and 0 < size <= LIMITS[req["name"]] and digest(req["sha256"]),
        "Invalid size or digest.",
        "invalid_transfer",
    )
    require(
        shutil.disk_usage(path.parent).free >= size + (8 << 20),
        "Insufficient storage for transfer.",
        "disk_full",
    )
    h = hashlib.sha256()
    with path.open("xb") as dst:
        while size:
            data = await asyncio.wait_for(reader.read(min(size, CHUNK)), 30)
            require(data, "Truncated transfer.", "invalid_transfer")
            dst.write(data)
            h.update(data)
            size -= len(data)
        require(
            not await asyncio.wait_for(reader.read(1), 10)
            and h.hexdigest() == req["sha256"],
            "Transfer length or digest mismatch.",
            "invalid_transfer",
        )
        dst.flush()
        await asyncio.to_thread(os.fsync, dst.fileno())


async def dispatch(room, req, path, reader):
    op = req["op"]
    if op in ("edit", "stage"):
        require(op != "edit" or req["name"] == ZIP)
        async with room.writer:
            room.check(req, job=op == "stage")
        start = time.monotonic()
        await receive(reader, path, req)
        if op == "stage":
            print(
                f"Staged {req['name']} · {req['size']} bytes in {time.monotonic() - start:.3f} s",
                flush=True,
            )
    else:
        require(not await asyncio.wait_for(reader.read(1), 10))
    return await room.operate(req, path)


async def request(room, token, reader, writer):
    sent = False

    async def reply(message):
        writer.write(json.dumps(message).encode() + b"\n")
        await writer.drain()

    try:
        req = json.loads(await asyncio.wait_for(reader.readline(), 15))
        require(
            isinstance(req, dict)
            and isinstance(req.get("token"), str)
            and secrets.compare_digest(token, req.pop("token").encode()),
            "Invalid room code.",
            "bad_token",
        )
        op = req["op"]
        name = req.get("name", ZIP)
        require(
            isinstance(name, str)
            and name in LIMITS
            and (op not in ("edit", "stage", "read") or "name" in req)
        )
        with tempfile.TemporaryDirectory(dir=room.incoming) as tmp:
            path = Path(tmp) / name
            # Desktop listens for conflicts while sending. Heartbeats also
            # cover slow uploads so its idle timeout only detects stalls.
            # Disconnects must not cancel a transaction that is already running.
            task = asyncio.create_task(dispatch(room, req, path, reader))
            while not task.done():
                done, _ = await asyncio.wait([task], timeout=HEARTBEAT_SECONDS)
                if not done:
                    with contextlib.suppress(OSError):
                        writer.write(b"\n")
                        await writer.drain()
            result = task.result()
            await reply({"ok": result})
            sent = True
            if op == "read":
                with path.open("rb") as f:
                    while chunk := f.read(CHUNK):
                        writer.write(chunk)
                        await asyncio.wait_for(writer.drain(), 30)
    except (
        Reject,
        OSError,
        KeyError,
        ValueError,
        TypeError,
        asyncio.TimeoutError,
        RuntimeError,
    ) as exc:
        if isinstance(exc, Reject):
            code, message = exc.code, str(exc)
        elif isinstance(exc, (KeyError, ValueError, TypeError, asyncio.TimeoutError)):
            code, message = "invalid_request", "Malformed or incomplete request."
        else:
            code, message = (
                "service_error",
                "Room operation failed. Check status and service logs.",
            )
            print(
                f"Room operation failed ({type(exc).__name__}): {exc}", file=sys.stderr
            )
        if not sent:
            with contextlib.suppress(OSError):
                await reply({"error": {"code": code, "message": message}})
    finally:
        writer.close()


class Maintenance:
    """Local to the service account. No update operation is exposed over iroh."""

    def __init__(self, runtime):
        self.runtime = runtime
        self.app = Path(__file__).resolve().parent

    @contextlib.contextmanager
    def shared_lock(self):
        # One independent descriptor per stream. The updater must hold the
        # exclusive lock from its final idle check through startup or rollback.
        with (self.runtime / "update.lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                yield False
                return
            yield True

    @contextlib.contextmanager
    def admission(self):
        if not self.runtime:
            yield True
            return
        with self.shared_lock() as locked:
            yield locked and self.committed()

    def committed(self):
        base = self.runtime.parent
        current = base / "current"
        return self.app == (current.resolve() if current.is_symlink() else base)

    def check_trial(self):
        if self.runtime and not self.committed():
            # If the updater died mid-trial, exit without ever admitting a
            # player. The service manager will start the last committed build.
            with self.shared_lock() as locked:
                if locked:
                    require(self.committed(), "Abandoned update trial.")

    @contextlib.asynccontextmanager
    async def probe(self, room, relay):
        if not self.runtime:
            yield
            return

        async def report(reader, writer):
            game = room.game
            live = room.state["live"] is not None
            status = {
                "app": str(self.app),
                "pid": os.getpid(),
                "revision": room.state["revision"],
                "version": room.state["version"],
                "ready": relay.returncode is None
                and (not live or (game.running() and game.target == game.port)),
                "idle": not room.writer.locked()
                and room.job is None
                and not room.journal.exists()
                and (
                    game.last_disconnect is None
                    or time.monotonic() - game.last_disconnect >= 300
                ),
            }
            writer.write(json.dumps(status).encode() + b"\n")
            writer.close()

        async with await asyncio.start_unix_server(report, self.runtime / "health"):
            yield


async def run(args, lock):
    root = args.room
    key, token = root / "key", root / "token"
    if not (root / "state.json").exists():
        require(
            not any(p.name != ".acs-job.lock" for p in root.iterdir()),
            "Dedicated requires a separate empty directory.",
        )
        key.write_bytes(secrets.token_bytes(32))
        token.write_text("d1-" + secrets.token_hex(32))
    secret = token.read_bytes().strip()
    require(re.fullmatch(b"d1-[a-f0-9]{64}", secret), "Invalid Dedicated token file.")
    game = Game(args.server, lock)
    room = Room(root, game, args.address, args.ttl)
    maintenance = Maintenance(args.update_dir)
    closing = asyncio.Event()
    for sig in (signal.SIGINT, signal.SIGTERM):
        asyncio.get_running_loop().add_signal_handler(sig, closing.set)

    async def handle(reader, writer):
        with maintenance.admission() as admitted:
            if admitted:
                await request(room, secret, reader, writer)
            else:
                writer.close()

    async def tunnel(reader, writer):
        with maintenance.admission() as admitted:
            if admitted:
                await game.relay(reader, writer, secret if args.tunnel else None)
            else:
                writer.close()

    relay = None
    try:
        await room.recover(restart=True)
        with tempfile.TemporaryDirectory(prefix="acs-") as tmp:
            sock = Path(tmp) / "controller"
            if args.tunnel:
                gate = await asyncio.start_unix_server(
                    tunnel, Path(tmp) / "game", limit=128
                )
            else:
                host, port = args.listen.rsplit(":", 1)
                gate = await asyncio.start_server(tunnel, host, int(port))
            service = await asyncio.start_unix_server(handle, sock, limit=8192)
            async with service, gate:
                relay = await asyncio.create_subprocess_exec(
                    args.transport,
                    sock,
                    key,
                    *([args.bind] if args.bind else []),
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                )
                endpoint = (await asyncio.wait_for(relay.stdout.readline(), 30)).strip()
                require(
                    re.fullmatch(b"[a-f0-9]{64}", endpoint), "Transport did not start."
                )
                (root / "code").write_bytes(endpoint + b":" + secret + b"\n")
                print(
                    "Dedicated ready. Read the private code file in the room directory.",
                    flush=True,
                )
                async with maintenance.probe(room, relay):
                    while not closing.is_set():
                        maintenance.check_trial()
                        require(relay.returncode is None, "Transport stopped.")
                        await room.tick()
                        with contextlib.suppress(asyncio.TimeoutError):
                            await asyncio.wait_for(closing.wait(), 0.5)
    finally:
        if relay and relay.returncode is None:
            relay.stdin.close()
            await relay.wait()
        async with room.writer:
            if game.running():
                await game.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--room", type=Path, required=True)
    parser.add_argument(
        "--server", type=Path, required=True, help="Isolated ArchipelagoServer binary"
    )
    parser.add_argument("--transport", default="acs-dedicated")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--address", help="Game address advertised to clients")
    mode.add_argument(
        "--tunnel",
        action="store_true",
        help="Only accept game connections through authenticated ACS Desktop tunnels",
    )
    parser.add_argument("--listen", help="Public game listener in address mode")
    parser.add_argument("--bind", help="Direct-only iroh UDP socket for local tests")
    parser.add_argument(
        "--update-dir", type=Path, help="Private service runtime for the local updater"
    )
    parser.add_argument("--ttl", type=int, default=600)
    args = parser.parse_args()
    if args.tunnel and args.listen:
        parser.error("--listen is only for use with --address")
    args.listen = args.listen or "127.0.0.1:38282"
    os.umask(0o077)
    args.room = args.room.resolve()
    args.room.mkdir(mode=0o700, parents=True, exist_ok=True)
    require(
        1 <= args.ttl <= 3600 and args.room.stat().st_mode & 0o077 == 0,
        "Use a private room directory (mode 0700) and 1–3600 second job deadline.",
    )
    with (args.room / ".acs-job.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        asyncio.run(run(args, lock))


if __name__ == "__main__":
    main()
