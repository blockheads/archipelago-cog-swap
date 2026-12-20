"""Rehearse an offline join using trusted local files and isolated Linux folders.

Run with the three-game fixture described in vps/desktop-swap-plan.md.
The two desktop transfers use local copies. MultiServer and ACS player sync
use the installed executables on loopback. This never operates a real room.
"""

import argparse
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import zlib
from contextlib import contextmanager
from pathlib import Path

from acs_engine.state import extract_slot_info, load_apsave, load_multidata
from websockets.sync.client import connect

WORLD, SAVE, META = "current.archipelago", "current.apsave", "session_meta.json"
NEW_GAME = "Simpsons Hit and Run"


def env(folder):
    values = {"PATH": os.environ["PATH"], "LANG": "C.UTF-8", "PYTHONNOUSERSITE": "1"}
    values.update(HOME=str(folder), ACS_CONFIG_DIR=str(folder), TMPDIR=str(folder))
    return values


def runtime(root, dest, exe):
    dest.mkdir(parents=True)
    for name in ("lib", "data", "share"):
        (dest / name).symlink_to(root / name, target_is_directory=True)
    for name in (exe, "icon.png", "manifest.json"):
        shutil.copy2(root / name, dest / name)


def desktop(args, dest, room_inputs):
    runtime(args.ap, dest, "ArchipelagoGenerate")
    # Restrict this experiment to the room’s approved dependencies. No account
    # files, cache, server config, or original generation archive travel here.
    for name in ("custom_worlds", "sm64hack_jsons"):
        shutil.copytree(room_inputs / name, dest / name)
    for file in room_inputs.glob("*.json"):
        if file.name != "manifest.json":
            shutil.copy2(file, dest)
    (dest / "host.yaml").write_text(
        "sm64hacks_options:\n  auto_update: false\n  ut_update: false\n"
    )
    (dest / "settings.json").write_text(
        json.dumps({"ap_root": str(dest), "python": sys.executable})
    )


def acs(args, dest, action, session, *flags, rejection=None):
    started = time.monotonic()
    r = subprocess.run(
        [
            "/usr/bin/time",
            "-o",
            "rss",
            "-f",
            "%M",
            args.acs,
            "--json",
            action,
            session,
            *flags,
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=120,
        cwd=dest,
        env=env(dest),
    )
    if rejection and r.returncode and rejection in r.stdout:
        print("Correctly rejected:", rejection, flush=True)
        return
    if r.returncode:
        raise RuntimeError((r.stdout or r.stderr)[-1200:])
    if rejection:
        raise AssertionError("A bad candidate passed preview")
    print(
        action,
        flags,
        round(time.monotonic() - started, 2),
        "sec,",
        round(int((dest / "rss").read_text()) / 1024, 1),
        "MiB max RSS",
        flush=True,
    )
    return json.loads(r.stdout)


@contextmanager
def server(root, game):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    (root / "host.yaml").write_text(f"server_options:\n  host: 127.0.0.1\n  port: {port}\n")
    log = root / "server.log"
    with log.open("w") as f:
        proc = subprocess.Popen(
            [
                root / "ArchipelagoServer",
                game / WORLD,
                "--savefile",
                game / SAVE,
                "--host",
                "127.0.0.1",
                "--port",
                str(port),
            ],
            cwd=root,
            stdin=subprocess.PIPE,
            stdout=f,
            stderr=subprocess.STDOUT,
            env=env(root),
        )
        try:
            url = f"ws://127.0.0.1:{port}"
            for _ in range(160):
                if proc.poll() is not None:
                    raise RuntimeError(log.read_text()[-1000:])
                try:
                    with connect(url, proxy=None, open_timeout=2) as ws:
                        assert json.loads(ws.recv(timeout=4))[0]["cmd"] == "RoomInfo"
                    break
                except ConnectionRefusedError:
                    time.sleep(0.1)
            else:
                raise RuntimeError("Timed out starting isolated MultiServer.")
            yield url, proc
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGINT)
                try:
                    proc.wait(15)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
            if proc.returncode:
                raise RuntimeError(log.read_text()[-1000:])


def player(url, md, slot, checks=()):
    name = next(name for name, s in md["connect_names"].items() if s == (0, slot))
    game = extract_slot_info(md)[slot][1]
    with connect(url, proxy=None, max_size=None) as ws:
        info = json.loads(ws.recv(timeout=10))[0]
        assert info["cmd"] == "RoomInfo" and info["seed_name"] == md["seed_name"]
        ws.send(
            json.dumps(
                [
                    {
                        "cmd": "Connect",
                        "password": None,
                        "game": game,
                        "name": name,
                        "uuid": "test",
                        "version": {
                            "major": 0,
                            "minor": 6,
                            "build": 8,
                            "class": "Version",
                        },
                        "items_handling": 7,
                        "tags": ["AP"],
                        "slot_data": False,
                    }
                ]
            )
        )
        done = set()
        items = []
        connected = False
        barrier = False
        while True:
            for m in json.loads(ws.recv(timeout=10)):
                if m["cmd"] == "ConnectionRefused":
                    raise RuntimeError(m["errors"])
                if m["cmd"] == "Connected":
                    assert m["slot"] == slot
                    connected = True
                    done.update(m["checked_locations"])
                    ws.send(
                        json.dumps(
                            [
                                {"cmd": "LocationChecks", "locations": list(checks)},
                                {"cmd": "Sync"},
                                {"cmd": "Bounce", "slots": [slot]},
                            ]
                        )
                    )
                if m["cmd"] == "RoomUpdate":
                    done.update(m.get("checked_locations", ()))
                if m["cmd"] == "ReceivedItems":
                    items[m["index"] :] = [
                        (r["item"], r["location"], r["player"], r["flags"]) for r in m["items"]
                    ]
                if m["cmd"] == "Bounced" and connected:
                    barrier = True
            if barrier and set(checks) <= done:
                return done, items


def snapshot(src, dest):
    """Model a transfer by copying just the session required for a swap."""
    dest.mkdir()
    for name in (WORLD, SAVE, META):
        shutil.copy2(src / name, dest / name)
    for name in ("Players", "patches"):
        shutil.copytree(src / name, dest / name)


def sync(args, root, game, ap, md):
    # Existing ACS pack protocol. The test host has no Archipelago generator.
    share = root / "sync"
    shutil.copytree(ap / "custom_worlds", share / "custom_worlds")
    (share / "settings.json").write_text(
        json.dumps({"ap_root": str(share), "python": sys.executable})
    )
    with socket.socket(type=socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:" + str(sock.getsockname()[1])
    log = share / "console"
    with log.open("w") as f:
        host = subprocess.Popen(
            [args.acs, "host", game, "--bind", addr, "--no-server"],
            env=env(share),
            cwd=share,
            stdin=subprocess.PIPE,
            stderr=f,
            stdout=f,
        )
        try:
            for _ in range(150):
                match = [
                    line.split("Room Code: ", 1)[1].strip()
                    for line in log.read_text().splitlines()
                    if "Room Code: " in line
                ]
                if match:
                    break
                if host.poll() is not None:
                    raise RuntimeError("ACS sync exited before opening a room")
                time.sleep(0.1)
            else:
                raise RuntimeError("ACS sync startup timed out")
            for slot, (name, _) in extract_slot_info(md).items():
                player_dir = root / f"client-{slot}"
                (player_dir / "custom_worlds").mkdir(parents=True)
                (player_dir / "settings.json").write_text(
                    json.dumps(
                        {
                            "ap_root": str(player_dir),
                            "last_code": match[0],
                            "store": str(player_dir / "objects"),
                        }
                    )
                )
                r = subprocess.run(
                    [
                        args.acs,
                        "--json",
                        "join",
                        "--peer-address",
                        addr,
                        "--slot",
                        name,
                    ],
                    check=False,
                    capture_output=True,
                    env=env(player_dir),
                    cwd=player_dir,
                    text=True,
                    timeout=60,
                )
                if r.returncode:
                    raise RuntimeError(r.stdout[-500:])
                assert json.loads(r.stdout)["epoch"] == 2
                actual = {
                    p.name: p.read_bytes()
                    for p in (player_dir / "acs_patches").glob("*")
                    if p.is_file()
                }
                expected = {p.name: p.read_bytes() for p in (game / "patches").glob(f"*_P{slot}_*")}
                assert actual == expected
                print(f"Offline return for slot {slot} received {len(actual)} patches")
        finally:
            if host.poll() is None:
                try:
                    host.communicate(b"/quit\n", timeout=10)
                except subprocess.TimeoutExpired:
                    host.kill()
                    host.wait()
                    raise


def run(args, root):
    ap = args.snapshot / "acs/ap"
    assert json.loads((args.ap / "manifest.json").read_text())["version"] == [0, 6, 8]
    assert json.loads((ap / "manifest.json").read_text())["version"] == [0, 6, 8]
    first = root / "desktop-A"
    second = root / "desktop-B"
    game = root / "game"
    print(f"Testing seed {args.seed}", flush=True)
    host = root / "server"
    runtime(args.ap, host, "ArchipelagoServer")
    desktop(args, first, ap)
    seed = first / "session"
    (seed / "Players").mkdir(parents=True)
    for yaml in (args.snapshot / "game/Players").glob("*.yaml"):
        shutil.copy2(yaml, seed / "Players")
    acs(args, first, "generate", seed, "--seed", str(args.seed))
    snapshot(seed, game)
    shutil.rmtree(first)
    md = load_multidata(game / WORLD)[1]
    slots = list(extract_slot_info(md))
    assert len(slots) == 3 and list((game / "patches").glob("*.appxd")), (
        "This probe expects three slots, including Pokémon XD."
    )
    desktop(args, second, ap)
    with server(host, game) as (url, proc):
        # Use locations reachable at the start. Save a final extra one for the race.
        checks = {s: sorted(md["spheres"][0][s]) for s in slots}
        assert all(len(x) >= 9 for x in checks.values())
        for slot in slots:
            player(url, md, slot, checks[slot][:8])
        proc.stdin.write(b"/save\n")
        proc.stdin.flush()
        for _ in range(100):
            try:
                sv = load_apsave(game / SAVE, md)
                if sum(map(len, sv["location_checks"].values())) == 24:
                    break
            except (OSError, ValueError, zlib.error):
                pass
            time.sleep(0.1)
        else:
            raise RuntimeError("missing /save")
        new_player = game / "Players" / "probe-newcomer.yaml"
        assert not new_player.exists()
        new_player.write_text(f"name: Dave\ngame: {NEW_GAME}\n{NEW_GAME}: {{}}\n")
        preview = second / "preview"
        snapshot(game, preview)
        before = acs(args, second, "cog-swap", preview, "--dry-run")
        assert before["joining"] == ["Dave"]
        if args.negative:
            # The earlier desktop has left. If the server omitted patches, a
            # successful generation alone could no longer prove compatibility.
            shutil.rmtree(preview / "patches")
            acs(
                args,
                second,
                "cog-swap",
                preview,
                "--dry-run",
                rejection="Cannot safely reuse the running game",
            )
        late = checks[1][8]
        player(url, md, 1, [late])
        progress = {s: player(url, md, s) for s in slots}
        print(
            "Slot, checks, received items",
            [(s, len(done), len(items)) for s, (done, items) in progress.items()],
            flush=True,
        )
        stopped = time.monotonic()
    saved = load_apsave(game / SAVE, md)
    assert late not in sv["location_checks"][0, 1] and late in saved["location_checks"][0, 1]
    # Every WebSocket is closed and no previous desktop is running.
    work = second / "final"
    snapshot(game, work)
    result = acs(args, second, "cog-swap", work)
    assert result["joining"] == ["Dave"] and result["epoch"] == 2
    assert not result["departing"] and not result["swapped"]
    assert before["open_locations"] == result["open_locations"] + 1
    changed = load_multidata(work / WORLD)[1]
    migrated = load_apsave(work / SAVE, changed)
    assert len(changed["slot_info"]) == 4
    print(
        "Newcomer progression-flagged items in other worlds",
        sum(
            1
            for s in slots
            for _, recipient, flags in changed["locations"][s].values()
            if recipient == 4 and flags & 1
        ),
    )
    for s in slots:
        for flag in (True, False):
            key = (0, s, flag)
            assert saved["received_items"].get(key, []) == migrated["received_items"].get(key, [])
        assert saved["location_checks"][0, s] == migrated["location_checks"][0, s]
        for loc in saved["location_checks"][0, s]:
            assert md["locations"][s][loc] == changed["locations"][s][loc]
    for p in (game / "patches").iterdir():
        assert p.read_bytes() == (work / "patches" / p.name).read_bytes()
    assert list((work / "patches").glob("*.apshar"))
    deployed = root / "after"
    snapshot(work, deployed)
    shutil.rmtree(second)
    with server(host, deployed) as (url, proc):
        print(
            "Stop through new RoomInfo on loopback",
            round(time.monotonic() - stopped, 2),
            "sec",
        )
        assert not player(url, changed, 4)[0]
        assert len(changed["spheres"][0].get(4, [])) > 0
        first_check = min(changed["spheres"][0][4])
        for s in slots:
            assert progress[s] == player(url, changed, s)
        # Check an actual newcomer location only after comparing everyone’s
        # previous inventory, since that reward may go to a returning player.
        player(url, changed, 4, [first_check])
        assert first_check in player(url, changed, 4)[0]
        print("Newcomer checked a location and all players kept checks and item streams.")
    print("Game files", sum(p.stat().st_size for p in deployed.rglob("*") if p.is_file()))
    assert first_check in load_apsave(deployed / SAVE, changed)["location_checks"][0, 4]
    sync(args, root, deployed, ap, changed)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Run without -O to enable safety assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("ap", "acs", "snapshot"):
        parser.add_argument("--" + arg, type=lambda p: Path(p).resolve(strict=True), required=True)
    parser.add_argument("--seed", type=int, default=1234)
    parser.add_argument(
        "--negative",
        action="store_true",
        help="Also verify a missing prior patch blocks the preview",
    )
    with tempfile.TemporaryDirectory(prefix="acs-desktop-test-") as temp:
        run(parser.parse_args(), Path(temp))
