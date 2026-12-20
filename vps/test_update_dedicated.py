import asyncio
import hashlib
import io
import json
import os
import tarfile
import time
from pathlib import Path
from types import SimpleNamespace

import dedicated
import pytest
import update_dedicated as updater


def bundle(tag="v0.2.12", extra=None, version=None):
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as tar:
        for name in updater.FILES:
            payload = (version or tag[1:]).encode() if name == "VERSION" else b"pass"
            info = tarfile.TarInfo("./" + name)
            info.size = len(payload)
            tar.addfile(info, io.BytesIO(payload))
        if extra:
            tar.addfile(extra)
    return stream.getvalue()


def metadata(data, tag="v0.2.12"):
    return {
        "tag_name": tag,
        "draft": False,
        "prerelease": False,
        "assets": [
            {
                "name": updater.BUNDLE,
                "size": len(data),
                "digest": "sha256:" + hashlib.sha256(data).hexdigest(),
                "browser_download_url": f"https://github.com/{updater.REPO}/releases/download/{tag}/{updater.BUNDLE}",
            }
        ],
    }


def test_stable_upgrades_only():
    installed = "0.2.12-vps.1"
    for tag in (
        "v0.2.11",
        "v0.2.12-rc.2",
        "v0.3.0+test",
        "v1.0",
        "v0.02.13",
        "snapshot",
    ):
        assert updater.select(metadata(b"x", tag), installed) is None
    release = metadata(b"x")
    assert updater.select(release, installed)[0] == "v0.2.12"
    assert updater.select(release, "0.2.12") is None
    assert updater.select(metadata(b"x", "v0.10.0"), installed)
    for flag in ("draft", "prerelease"):
        assert updater.select({**release, flag: True}, installed) is None
    for assets in ([], release["assets"] * 2):
        with pytest.raises(ValueError):
            updater.select({**release, "assets": assets}, installed)


@pytest.mark.parametrize(
    "key,bad",
    [
        ("digest", None),
        ("digest", "sha256:1234"),
        ("size", True),
        ("size", 0),
        ("size", 1 << 30),
        ("browser_download_url", "https://example.org/other"),
    ],
)
def test_bad_release_metadata(key, bad):
    release = metadata(b"package")
    release["assets"][0][key] = bad
    with pytest.raises(ValueError):
        updater.select(release, "0.1.0")


@pytest.mark.parametrize(
    "name", ["../escape", "draft/../../escape", "/absolute", "./room.py", "symlink"]
)
def test_archive_does_not_escape(tmp_path, name):
    info = tarfile.TarInfo(name)
    if name == "symlink":
        info.type = tarfile.SYMTYPE
        info.linkname = "../escape"
    data = bundle(extra=info)
    dest = tmp_path / "new"
    dest.mkdir()
    with pytest.raises(ValueError):
        updater.unpack(io.BytesIO(data), dest, updater.select(metadata(data), "0.1.0"))
    assert not (tmp_path / "escape").exists()


@pytest.mark.parametrize("mode", ["bad_digest", "too_big", "short", "wrong_version"])
def test_invalid_package(tmp_path, mode):
    data = bundle(version="0.2.10" if mode == "wrong_version" else None)
    asset = updater.select(metadata(data), "0.1.0")
    if mode == "bad_digest":
        data = bytes(len(data))
    if mode == "short":
        data = data[:-1]
    if mode == "too_big":
        data += b"!"
    with pytest.raises(ValueError):
        updater.unpack(io.BytesIO(data), tmp_path, asset)


@pytest.fixture
def install(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    (tmp_path / "run").mkdir()
    (tmp_path / "VERSION").write_text("0.2.12-vps.1")
    state = {"app": str(tmp_path), "idle": True, "ready": True}
    monkeypatch.setattr(updater, "health", lambda base: state.copy())

    def prepare(tag="v0.2.12"):
        data = bundle(tag)
        meta = json.dumps(metadata(data, tag)).encode()
        monkeypatch.setattr(
            updater,
            "fetch",
            lambda url: io.BytesIO(meta if url == updater.LATEST else data),
        )

    prepare()
    return state, prepare


def test_update_rechecks_activity_after_download(tmp_path, install, monkeypatch):
    state, _ = install

    def unexpected(*args):
        pytest.fail("should not restart")

    monkeypatch.setattr(updater, "restart", unexpected)
    state["idle"] = False
    assert updater.update(tmp_path, "acs-test.service").startswith("Deferred")
    state["idle"] = True
    with dedicated.Maintenance(tmp_path / "run").shared_lock():
        assert updater.update(tmp_path, "acs-test.service").startswith("Deferred")
    orig = updater.unpack

    def unpack(*args):
        orig(*args)
        state["idle"] = False

    monkeypatch.setattr(updater, "unpack", unpack)
    assert updater.update(tmp_path, "acs-test.service").startswith("Deferred")
    assert not (tmp_path / "current").exists()


def test_install_rollback_and_next_release(tmp_path, install, monkeypatch):
    state, prepare = install
    unit = "acs-test.service"
    attempts = []
    guard = dedicated.Maintenance(tmp_path / "run")
    guard.app = tmp_path

    def restart(base, svc, app, before):
        assert svc == unit
        with guard.admission() as admitted:
            assert not admitted
        attempts.append(app.name)
        if app.name == "v0.2.13":
            raise RuntimeError("bad startup")
        state["app"] = str(app)
        guard.app = app

    monkeypatch.setattr(updater, "restart", restart)
    assert "Available" in updater.update(tmp_path, unit, True)
    assert not attempts
    assert updater.update(tmp_path, unit) == "Installed v0.2.12"
    assert "No newer" in updater.update(tmp_path, unit)
    active = tmp_path / "current"
    assert os.access(active / "acs-dedicated", os.X_OK)
    assert guard.committed()
    prepare("v0.2.13")
    with pytest.raises(RuntimeError, match="bad startup"):
        updater.update(tmp_path, unit)
    assert active.resolve().name == "v0.2.12" and guard.committed()
    assert not (tmp_path / "trial").exists()
    assert "Skipping" in updater.update(tmp_path, unit)
    assert attempts == ["v0.2.12", "v0.2.13", "v0.2.12"]
    prepare("v0.2.14")
    assert updater.update(tmp_path, unit) == "Installed v0.2.14"
    assert active.resolve().name == "v0.2.14"
    assert (tmp_path / "releases/v0.2.12").is_dir()
    assert not (tmp_path / "releases/v0.2.13").exists()


def test_admission_and_abandoned_trial(tmp_path, install):
    guard = dedicated.Maintenance(tmp_path / "run")
    guard.app = tmp_path
    lock = tmp_path / "run/update.lock"
    with guard.admission() as one, guard.admission() as two:
        assert one and two
        with updater.exclusive(lock) as locked:
            assert not locked
    with updater.exclusive(lock) as locked:
        assert locked
        guard.app = tmp_path / "releases/v1"
        guard.check_trial()
        with guard.admission() as admitted:
            assert not admitted
    with pytest.raises(dedicated.Reject, match="Abandoned"):
        guard.check_trial()
    with guard.admission() as admitted:
        assert not admitted


def test_private_probe_tracks_staging_disconnect_and_readiness(tmp_path, monkeypatch):
    # Unix socket path limits also apply under long CI checkout paths.
    monkeypatch.chdir(tmp_path)
    tmp_path = Path(".")

    async def test():
        runtime = tmp_path / "run"
        runtime.mkdir()
        guard = dedicated.Maintenance(runtime)
        relay = SimpleNamespace(returncode=None)
        game = dedicated.Game(Path(__file__), None)
        room = dedicated.Room(tmp_path, game, None)
        async with guard.probe(room, relay):

            async def status():
                return await asyncio.to_thread(updater.health, tmp_path)

            assert (await status())["idle"]
            room.job = {"kind": "generate", "stopping": False}
            assert not (await status())["idle"]
            room.job = None
            game.last_disconnect = time.monotonic()
            assert not (await status())["idle"]
            game.last_disconnect -= 301
            assert (await status())["idle"]
            room.journal.touch()
            assert not (await status())["idle"]
            room.journal.unlink()
            async with room.writer:
                assert not (await status())["idle"]
            assert (await status())["ready"]
            room.state["live"] = "active"
            assert not (await status())["ready"]
            game.child = SimpleNamespace(returncode=None)
            game.port = game.target = 1234
            assert (await status())["ready"]
            relay.returncode = 1
            assert not (await status())["ready"]

    asyncio.run(test())
