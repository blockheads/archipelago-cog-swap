"""Linux integration test. Only the AP binaries are simulated."""

import json
import os
import runpy
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
FAKE_MULTISERVER = f"""#!{sys.executable}
import asyncio, json, signal, sys
from websockets.asyncio.server import serve

async def handle(ws):
    await ws.send(json.dumps([{{"cmd": "RoomInfo", "seed_name": "S123"}}]))
    await ws.wait_closed()

async def main():
    end = asyncio.Event()
    asyncio.get_running_loop().add_signal_handler(signal.SIGINT, end.set)
    port = int(sys.argv[sys.argv.index('--port')+1])
    async with serve(handle, "127.0.0.1", port):
        await end.wait()

asyncio.run(main())
"""


def address(kind):
    with socket.socket(type=kind) as sock:
        sock.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{sock.getsockname()[1]}"


def check_tunnel(binary, pc, bind, seed):
    from websockets.sync.client import connect

    host, port = address(socket.SOCK_STREAM).split(":")
    proc = subprocess.Popen(
        [binary / "acs", "tunnel", "--peer-address", bind, "--port", port],
        cwd=pc,
        env={**os.environ, "ACS_CONFIG_DIR": str(pc)},
    )
    try:
        for _ in range(150):
            assert proc.poll() is None
            try:
                with connect(
                    f"ws://{host}:{port}", proxy=None, open_timeout=3
                ) as client:
                    assert json.loads(client.recv(timeout=3))[0]["seed_name"] == seed
                    return
            except ConnectionRefusedError:
                time.sleep(0.05)
        pytest.fail("The local game tunnel never opened")
    finally:
        proc.terminate()
        proc.wait(timeout=10)


@pytest.mark.parametrize("tunnel", [False, True])
@pytest.mark.skipif(
    not os.getenv("ACS_TEST_BIN_DIR"), reason="Requires both compiled binaries"
)
def test_dedicated_protocol(tmp_path, tunnel):
    binary = Path(os.environ["ACS_TEST_BIN_DIR"]).resolve()
    room, first, second = [tmp_path / n for n in ("room", "one", "two")]
    world = tmp_path / "ArchipelagoServer"
    world.write_text(FAKE_MULTISERVER)
    world.chmod(0o700)
    generator = runpy.run_path(str(ROOT / "engine/tests/test_frozen_cog_swap.py"))[
        "FAKE_GENERATOR"
    ]
    bind, game = address(socket.SOCK_DGRAM), address(socket.SOCK_STREAM)
    room.mkdir(mode=0o700)

    def cli(pc, *args, error=None):
        p = subprocess.run(
            [binary / "acs", "--json", *args, "--peer-address", bind],
            env={**os.environ, "ACS_CONFIG_DIR": str(pc)},
            cwd=pc,
            check=False,
            capture_output=True,
            text=True,
            timeout=45,
        )
        result = json.loads(p.stdout)
        if error:
            assert p.returncode and result["error"]["code"] == error, result
        else:
            assert p.returncode == 0, result
        return result

    proc = subprocess.Popen(
        [
            sys.executable,
            ROOT / "vps/dedicated.py",
            "--room",
            room,
            "--transport",
            binary / "acs-dedicated",
            "--bind",
            bind,
            "--server",
            world,
            *(["--tunnel"] if tunnel else ["--listen", game, "--address", game]),
        ],
    )
    try:
        for _ in range(200):
            assert proc.poll() is None
            if (room / "code").exists():
                break
            time.sleep(0.05)
        code = (room / "code").read_text().strip()
        for player, pc in (("Alice", first), ("Bob", second)):
            pc.mkdir()
            (pc / "manifest.json").write_text('{"version":[0,6,8]}')
            (pc / "settings.json").write_text(
                json.dumps(
                    {"ap_root": str(pc), "last_code": code, "python": sys.executable}
                )
            )
            (pc / "Generate.py").write_text(generator)
            (pc / f"{player}.yaml").write_text(
                f"name: {player}\ngame: Simpsons Hit and Run\n"
            )
        cli(
            first,
            "room",
            "--code",
            code[:-1] + ("a" if code[-1] != "a" else "b"),
            error="bad_token",
        )
        cli(first, "push-yaml", "Alice.yaml")
        cli(first, "push-yaml", "Alice.yaml")
        assert cli(first, "room")["revision"] == 1
        initial = cli(first, "room", "generate", "--seed", "123", "--revision", "1")
        assert initial["tunnel_enabled"] is tunnel
        if tunnel:
            check_tunnel(binary, first, bind, "S123")
        shutil.rmtree(first)
        cli(second, "push-yaml", "Bob.yaml")
        cli(
            second,
            "room",
            "swap",
            "--revision",
            "3",
            "--confirm",
            "SWAP",
            error="preview_required",
        )
        assert cli(second, "room", "preview", "--revision", "3")["preview"][
            "joining"
        ] == ["Bob"]
        cli(second, "room", "undo", "pending/Players/Bob.yaml", "--revision", "3")
        cli(
            second,
            "room",
            "swap",
            "--revision",
            "3",
            "--confirm",
            "SWAP",
            error="stale",
        )
        cli(second, "push-yaml", "Bob.yaml")
        cli(second, "room", "preview", "--revision", "5")
        swapped = cli(second, "room", "swap", "--revision", "5", "--confirm", "SWAP")
        assert swapped["version"] == 2 and swapped["revision"] == 6
        assert cli(second, "room", "lookup")["receipt"] == swapped["receipt"]
        # Playing with no generator or Python must still deploy one slot.
        (second / "Generate.py").unlink()
        (second / "settings.json").write_text(
            json.dumps(
                {
                    "ap_root": str(second),
                    "last_code": code,
                    "python": str(second / "missing"),
                }
            )
        )
        joined = cli(second, "join", "--slot", "Bob")
        (patch,) = list((second / "acs_patches").iterdir())
        assert "_P2_Bob_" in patch.name
        assert {"action": "installed", "path": str(patch.resolve())} in joined["deploy"]["files"]
        repeated = cli(second, "join", "--slot", "Bob")
        assert {"action": "unchanged", "path": str(patch.resolve())} in repeated["deploy"]["files"]
        # Seed S124 is rejected by the game probe. Restore S123 and leave
        # both counters alone, with a backup of the final save.
        (second / "Generate.py").write_text(generator)
        (second / "settings.json").write_text(
            json.dumps(
                {"ap_root": str(second), "last_code": code, "python": sys.executable}
            )
        )
        cli(
            second,
            "room",
            "generate",
            "--seed",
            "124",
            "--revision",
            "6",
            "--confirm",
            "NEW",
            error="wrong_seed",
        )
        assert cli(second, "room")["revision"] == 6
        restored = cli(
            second,
            "room",
            "restore",
            swapped["backups"][0],
            "--revision",
            "6",
            "--confirm",
            "RESTORE",
        )
        assert restored["version"] == 3 and len(restored["slots"]) == 1
        # Undo proposals that were already in the restored backup. Selecting
        # that same archive on the server would leave Bob pending.
        assert "pending/Players/Bob.yaml" in restored["pending"]
        revision = str(restored["revision"])
        cli(second, "room", "reset", "--revision", revision, error="confirm")
        reset = cli(
            second, "room", "reset", "--revision", revision, "--confirm", "RESET"
        )
        assert not reset["pending"] and set(reset["roster"]) == {"Alice.yaml"}
        assert reset["version"] == 3 and reset["active"] == restored["active"]
        assert reset["revision"] == restored["revision"] + 1
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(30)
