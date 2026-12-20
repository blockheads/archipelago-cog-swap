import hashlib
import json
from pathlib import Path

import pull_backup
import pytest


def test_private_download_validates_every_file_and_preserves_last_good_copy(
    tmp_path, monkeypatch
):
    (tmp_path / "vps.json").write_text(
        json.dumps({"ssh": ["ssh", "test"], "remote_dir": "/example/game"})
    )
    body = {p: p.encode() for p in pull_backup.CORE}
    body["game/Players/player one.yaml"] = b"name: player one"
    body["acs/ap/custom_worlds/test.apworld"] = b"test"
    manifest = {p: hashlib.sha256(b).hexdigest() for p, b in body.items()}

    def inventory(*args, **kwargs):
        return json.dumps(manifest).encode()

    def transfer(args, **kwargs):
        for path in kwargs["input"].decode().split("\0")[:-1]:
            file = Path(args[-1]) / path
            file.parent.mkdir(exist_ok=True, parents=True)
            file.write_bytes(body[path])

    monkeypatch.setattr(pull_backup.subprocess, "check_output", inventory)
    monkeypatch.setattr(pull_backup.subprocess, "run", transfer)
    previous, count = pull_backup.backup(tmp_path)
    assert count == len(body)
    body["game/current.apsave"] = b"changed"
    with pytest.raises(ValueError, match="Room changed"):
        pull_backup.backup(tmp_path)
    assert (tmp_path / "vps-backups/latest").resolve() == previous
    assert (previous / "game/current.apsave").read_bytes() == b"game/current.apsave"
    for name in [
        "../secret",
        "game/key",
        "game/access.json",
        "game/Players/../../key",
        "/etc/passwd",
        "game/.acs-inbox/file",
    ]:
        assert not pull_backup.allowed(name)


def test_dedicated_export_exactly_the_pointer_selected_trio(tmp_path, monkeypatch):
    import shutil
    import subprocess
    import sys

    root = tmp_path / "dedicated"
    first, latest = "a" * 32, "b" * 32
    for ident in (first, latest):
        path = root / "versions" / ident
        path.mkdir(parents=True)
        for name in pull_backup.TRIO:
            (path / name).write_text(ident)
        (path / "token").write_text("private")
    (root / "state.json").write_text(json.dumps({"live": first, "archive": latest}))
    (tmp_path / "vps.json").write_text(
        json.dumps({"dedicated": True, "remote_dir": str(root), "ssh": ["ssh", "test"]})
    )
    command = subprocess.run

    def inventory(*args, **kw):
        return command(
            [sys.executable, "-", str(root)],
            input=kw["input"],
            capture_output=True,
            check=True,
        ).stdout

    def copy(args, **kw):
        for name in kw["input"].decode().strip("\0").split("\0"):
            dest = Path(args[-1]) / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(root / name, dest)

    monkeypatch.setattr(pull_backup.subprocess, "check_output", inventory)
    monkeypatch.setattr(pull_backup.subprocess, "run", copy)
    out, count = pull_backup.backup(tmp_path)
    assert count == 3
    assert {p.name: p.read_text() for p in (out / "game").iterdir()} == {
        "current.archipelago": first,
        "current.apsave": first,
        "session.zip": latest,
    }
    assert not (out / "versions").exists()
    assert not pull_backup.dedicated_files({"versions/../session.zip": "x"})
    (root / ".acs-transaction.json").write_text("{}")
    with pytest.raises(subprocess.CalledProcessError):
        pull_backup.backup(tmp_path)
    assert (out.parent / "latest").resolve() == out
