"""Rehearse a fresh, private Linux room using the production transport and MultiServer."""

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
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from acs_engine.state import extract_slot_info, load_apsave, load_multidata
from validate_desktop_swap import NEW_GAME, SAVE, WORLD, desktop, env, player, runtime

ROOT = Path(__file__).resolve().parents[1]


def address(kind):
    with socket.socket(type=kind) as sock:
        sock.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{sock.getsockname()[1]}"


def run(args, work):
    room, server, first, second = [work / p for p in ("room", "server", "one", "two")]
    room.mkdir(mode=0o700)
    runtime(args.ap, server, "ArchipelagoServer")
    (server / "host.yaml").write_text("server_options:\n  host: 127.0.0.1\n")
    inputs = args.snapshot / "acs/ap"
    desktop(args, first, inputs)
    runtime(args.ap, second, "ArchipelagoGenerate")
    peer, gate = address(socket.SOCK_DGRAM), address(socket.SOCK_STREAM)
    game = "ws://" + gate
    code = room / "code"

    def setup(pc):
        (pc / "settings.json").write_text(
            json.dumps(
                {
                    "ap_root": str(pc),
                    "python": sys.executable,
                    "last_code": code.read_text().strip(),
                }
            )
        )

    def cli(pc, *command, error=None):
        result = subprocess.run(
            [args.acs, "--json", *command, "--peer-address", peer],
            capture_output=True,
            check=False,
            text=True,
            timeout=150,
            cwd=pc,
            env=env(pc),
        )
        if error:
            assert (
                result.returncode
                and json.loads(result.stdout)["error"]["code"] == error
            ), result.stdout
            return
        if result.returncode:
            raise RuntimeError((result.stdout or result.stderr)[-1400:])
        return json.loads(result.stdout)

    def approve(pc):
        state = cli(pc, "room")
        for digest in set(state["worlds"].values()) - set(state["approved"]):
            # This isolated test only sends the operator-specified trusted fixture.
            state = cli(
                pc,
                "room",
                "approve",
                digest,
                "--revision",
                str(state["revision"]),
                "--confirm",
                "TRUST",
            )
        return state

    def live():
        state = json.loads((room / "state.json").read_text())
        return room / "versions" / state["live"]

    with (work / "server.log").open("w") as log:

        def launch():
            code.unlink(missing_ok=True)
            return subprocess.Popen(
                [
                    sys.executable,
                    ROOT / "vps/dedicated.py",
                    "--room",
                    room,
                    "--transport",
                    args.transport,
                    "--bind",
                    peer,
                    "--listen",
                    gate,
                    "--address",
                    gate,
                    "--server",
                    server / "ArchipelagoServer",
                ],
                stdout=log,
                stderr=log,
                cwd=work,
            )

        def ready(proc):
            for _ in range(400):
                if code.is_file():
                    break
                if proc.poll() is not None:
                    raise RuntimeError((work / "server.log").read_text()[-1000:])
                time.sleep(0.05)
            assert code.is_file()

        proc = launch()
        try:
            ready(proc)
            setup(first)
            setup(second)
            invalid = code.read_text().split(":")[0] + ":d1-" + "0" * 64
            cli(first, "room", "--code", invalid, error="bad_token")
            assert cli(first, "room")["version"] == 0
            files = list((args.snapshot / "game/Players").glob("*.yaml"))
            with ThreadPoolExecutor(max_workers=2) as pool:
                list(pool.map(lambda p: cli(first, "push-yaml", p), files))
            data = next((first / "sm64hack_jsons").rglob("starRevenge4.9.json"))
            cli(first, "push-file", data)
            state = approve(first)
            assert len(state["roster"]) == 3
            print("Wrong code rejected. Concurrent submissions retained.", flush=True)
            before = time.monotonic()
            state = cli(
                first,
                "room",
                "generate",
                "--seed",
                str(args.seed),
                "--revision",
                str(state["revision"]),
            )
            assert state["version"] == 1 and not state["pending"]
            print(
                "Generation through RoomInfo",
                round(time.monotonic() - before, 2),
                "s",
                flush=True,
            )
            shutil.rmtree(first)
            md = load_multidata(live() / WORLD)[1]
            slots = list(extract_slot_info(md))
            checks = {s: sorted(md["spheres"][0][s]) for s in slots}
            for slot in slots:
                player(game, md, slot, checks[slot][:8])
            with zipfile.ZipFile(live() / "session.zip") as package:
                prior = {
                    n: package.read(n)
                    for n in package.namelist()
                    if n.startswith("patches/")
                }
            assert prior
            newcomer = second / "new.yaml"
            newcomer.write_text(f"name: Dave\ngame: {NEW_GAME}\n{NEW_GAME}: {{}}\n")
            cli(second, "push-file", inputs / "custom_worlds/simpsonshitnrun.apworld")
            cli(second, "push-yaml", newcomer, "--yaml-only")
            cli(
                second,
                "join",
                "--slot",
                extract_slot_info(md)[1][0],
                error="consent_required",
            )
            state = approve(second)
            revision = str(state["revision"])
            assert state["version"] == 1
            result = cli(second, "room", "preview", "--revision", revision)
            assert result["preview"]["joining"] == ["Dave"]
            late = checks[1][8]
            player(game, md, 1, [late])
            progress = {s: player(game, md, s) for s in slots}
            if args.interrupt:
                # Deliberately abandon an actual remote transaction once the
                # old server flushed its last check, before any commit packet.
                interrupted = subprocess.Popen(
                    [
                        args.acs,
                        "--json",
                        "room",
                        "swap",
                        "--revision",
                        revision,
                        "--confirm",
                        "SWAP",
                        "--peer-address",
                        peer,
                    ],
                    cwd=second,
                    env=env(second),
                    start_new_session=True,
                    stdout=log,
                    stderr=log,
                )
                try:
                    for _ in range(1200):
                        journal = room / ".acs-transaction.json"
                        if journal.exists() and json.loads(journal.read_text()).get(
                            "final"
                        ):
                            break
                        if interrupted.poll() is not None:
                            raise RuntimeError("Swap exited before interruption")
                        time.sleep(0.05)
                    else:
                        raise RuntimeError("Timed out waiting for final save")
                finally:
                    if interrupted.poll() is None:
                        os.killpg(interrupted.pid, signal.SIGTERM)
                    interrupted.wait(10)
                proc.kill()
                proc.wait(15)
                proc = launch()
                ready(proc)
                assert all(player(game, md, s) == progress[s] for s in slots)
                assert cli(second, "room")["version"] == 1
                cli(second, "room", "preview", "--revision", revision)
                print(
                    "Recovery after interrupted desktop and controller preserved final progress.",
                    flush=True,
                )
            start = time.monotonic()
            result = cli(
                second, "room", "swap", "--revision", revision, "--confirm", "SWAP"
            )
            print(
                "Preflight, final swap and transfer",
                round(time.monotonic() - start, 2),
                "s",
                flush=True,
            )
            assert result["version"] == 2
            assert cli(second, "room", "lookup")["receipt"] == result["receipt"]
            changed = load_multidata(live() / WORLD)[1]
            saved = load_apsave(live() / SAVE, changed)
            for s in slots:
                assert player(game, changed, s) == progress[s]
                assert progress[s][0] == saved["location_checks"][0, s]
                for loc in progress[s][0]:
                    assert md["locations"][s][loc] == changed["locations"][s][loc]
            assert sum(len(p[0]) for p in progress.values()) == 25
            new_location = min(changed["spheres"][0][4])
            player(game, changed, 4, [new_location])
            assert new_location in player(game, changed, 4)[0]
            shutil.rmtree(second)
            with zipfile.ZipFile(live() / "session.zip") as package:
                assert all(package.read(n) == b for n, b in prior.items())
                owners = json.loads(package.read("manifest.json"))["patch_owners"]
                for slot, (name, _) in extract_slot_info(changed).items():
                    client = work / f"player-{slot}"
                    client.mkdir()
                    setup(client)
                    approve(client)
                    assert cli(client, "join", "--slot", name)["epoch"] == 2
                    actual = {
                        p.relative_to(client / "acs_patches").as_posix(): p.read_bytes()
                        for p in (client / "acs_patches").rglob("*")
                        if p.is_file()
                    }
                    assert actual == {
                        n: package.read("patches/" + n)
                        for n, s in owners.items()
                        if s == slot
                    }
            print(
                "25 checks retained, newcomer reconnected, four slot installs verified.",
                flush=True,
            )
            backup = result["backups"][0]
            if args.successive:
                third = work / "third"
                runtime(args.ap, third, "ArchipelagoGenerate")
                setup(third)
                fifth = third / "fifth.yaml"
                fifth.write_text("name: Eve\ngame: ChecksFinder\nChecksFinder: {}\n")
                cli(third, "push-yaml", fifth, "--yaml-only")
                state = approve(third)
                rev = str(state["revision"])
                preview = cli(third, "room", "preview", "--revision", rev)
                assert preview["preview"]["joining"] == ["Eve"]
                before = {
                    s: player(game, changed, s) for s in extract_slot_info(changed)
                }
                result = cli(
                    third, "room", "swap", "--revision", rev, "--confirm", "SWAP"
                )
                assert result["version"] == 3
                latest = load_multidata(live() / WORLD)[1]
                assert all(player(game, latest, s) == p for s, p in before.items())
                assert not player(game, latest, 5)[0]
                print(
                    "Fresh desktop performed a second swap to five players.", flush=True
                )
            restored = cli(
                client,
                "room",
                "restore",
                backup,
                "--confirm",
                "RESTORE",
                "--revision",
                str(result["revision"]),
            )
            assert restored["version"] == result["version"] + 1
            assert all(player(game, md, s) == progress[s] for s in slots)
            print(
                "Restore drill passed. Backup bytes",
                sum(
                    p.stat().st_size
                    for p in (room / "backups").rglob("*")
                    if p.is_file()
                ),
                flush=True,
            )
            for line in (work / "server.log").read_text().splitlines():
                if line.startswith(("Staged ", "Game gate")):
                    print(line)
            for pid in [
                str(proc.pid),
                *Path(f"/proc/{proc.pid}/task/{proc.pid}/children").read_text().split(),
            ]:
                status = Path(f"/proc/{pid}/status").read_text().splitlines()
                print(status[0], next(s for s in status if s.startswith("VmHWM:")))
        except BaseException:
            print((work / "server.log").read_text()[-1100:], file=sys.stderr)
            raise
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(75)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Assertions are required.")
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("ap", "acs", "snapshot", "transport"):
        parser.add_argument(
            "--" + arg, type=lambda p: Path(p).resolve(strict=True), required=True
        )
    parser.add_argument("--interrupt", action="store_true")
    parser.add_argument("--successive", action="store_true")
    parser.add_argument("--seed", type=int, default=1234)
    with tempfile.TemporaryDirectory(prefix="acs-test-") as directory:
        run(parser.parse_args(), Path(directory))
