"""Tests run against files in a temporary directory, with no system service calls."""

import json

import pytest
import room


@pytest.fixture
def controller(tmp_path, monkeypatch):
    monkeypatch.setattr(room, "BASE", tmp_path)
    game = tmp_path / "game"
    (game / "Players").mkdir(parents=True)
    (game / "patches").mkdir()
    (game / room.WORLD).write_bytes(b"world")
    (game / room.SAVE).write_bytes(b"old")
    (game / room.META).write_text('{"epoch":9}')
    (game / "Players/one.yaml").write_text("name: one")
    (game / "patches/one.patch").write_text("patch")
    (game / "access.json").write_text("private")

    class Fake(room.Room):
        online = True
        fail_next = False
        stops = 0

        def running(self):
            return self.online

        def service(self, action, *, rollback=False):
            if action == "start" and self.fail_next:
                self.fail_next = False
                raise RuntimeError("startup failed")
            if action == "stop":
                self.stops += 1
                if not rollback:
                    (self.game / room.SAVE).write_bytes(b"final")
            self.online = action == "start"

    def job(stage, action, mib):
        assert not (stage / "access.json").exists()
        if action == "swap":
            assert (stage / room.SAVE).read_bytes() == b"final"
        if action != "preview":
            (stage / room.WORLD).write_bytes(b"new world")
            (stage / room.SAVE).write_bytes(b"new save")
            (stage / room.META).write_text('{"epoch":1}')
            (stage / "patches").mkdir(exist_ok=True)
            (stage / "patches/one.patch").write_bytes(b"new patch")
        return f"{mib}"

    monkeypatch.setattr(room, "run_job", job)
    return Fake(game)


def test_preview_does_not_interrupt_play(controller):
    assert controller.operate("preview") == "0"
    (controller.game / "memory.json").write_text("256")
    assert controller.operate("preview") == "256"
    assert controller.stops == 0
    assert not controller.backups.exists()


@pytest.mark.parametrize("action", ["generate", "swap"])
def test_restart_and_restore(controller, action):
    c = controller
    c.operate(action)
    (backup,) = c.backups.iterdir()
    assert (backup / room.SAVE).read_bytes() == b"final"
    assert not (backup / "access.json").exists()
    assert json.loads((c.game / room.META).read_text())["epoch"] == 10
    assert c.online and not c.journal.exists()
    c.operate("restore", backup.name)
    assert json.loads((c.game / room.META).read_text())["epoch"] == 11
    assert (c.game / room.SAVE).read_bytes() == b"final"
    assert (c.game / "patches/one.patch").read_text() == "patch"
    assert (c.game / "access.json").read_text() == "private"
    assert c.online


def test_failed_start_restores_final_save_and_patch(controller):
    c = controller
    c.fail_next = True
    with pytest.raises(RuntimeError, match="Previous session preserved"):
        c.operate("swap")
    assert c.online and not c.journal.exists()
    assert (c.game / room.WORLD).read_bytes() == b"world"
    assert (c.game / room.SAVE).read_bytes() == b"final"
    assert (c.game / "patches/one.patch").read_text() == "patch"


def test_worker_failure_and_interrupted_publication(controller, monkeypatch):
    c = controller

    def fail(*_):
        raise RuntimeError("worker failed")

    monkeypatch.setattr(room, "run_job", fail)
    with pytest.raises(RuntimeError, match="worker failed"):
        c.operate("swap")
    assert c.online and not c.journal.exists()
    (backup,) = c.backups.iterdir()
    room.write(c.journal, {"backup": backup.name, "restart": True})
    (c.game / room.WORLD).unlink()
    c.operate("recover")
    assert (c.game / room.WORLD).read_bytes() == b"world"
    assert c.online and not c.journal.exists()


@pytest.mark.parametrize("mib,high", [(0, "infinity"), (192, "192M"), (768, "768M")])
def test_job_uses_soft_target_and_allows_paging(tmp_path, monkeypatch, mib, high):
    monkeypatch.setattr(room, "BASE", tmp_path)
    (room.BASE / "ap").mkdir()
    stage = room.BASE / "work/session"
    stage.mkdir(parents=True)

    def invoke(cmd, **kwargs):
        assert "MemoryHigh=" + high in cmd
        assert "MemoryMax=infinity" in cmd and "MemorySwapMax=infinity" in cmd
        assert "--dry-run" in cmd
        kwargs["stdout"].write(
            json.dumps(
                {
                    "continuing": [],
                    "joining": [],
                    "swapped": [],
                    "departing": [],
                    "warnings": [],
                    "open_locations": 2,
                }
            ).encode()
        )
        return room.subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(room.subprocess, "run", invoke)
    assert room.run_job(stage, "preview", mib) == "2 open locations"
