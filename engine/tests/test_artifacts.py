"""Player output routing must agree during extraction, inspection and swaps."""

import io
import json
import stat
import zipfile
from pathlib import Path

import pytest
from acs_engine.artifacts import extract_player_files, player_files
from acs_engine.rebalance import _check_patches

SLOTS = {
    1: ("Blue Fox", "Civilization VI"),
    2: ("Steel", "Factorio"),
    3: ("Hearts", "Kingdom Hearts"),
    4: ("Sora", "Kingdom Hearts 2"),
}


def container(slot, payload=b"game data"):
    stream = io.BytesIO()
    with zipfile.ZipFile(stream, "w") as z:
        name, game = SLOTS[slot]
        z.writestr("archipelago.json", json.dumps({"player": slot, "player_name": name, "game": game}))
        z.writestr("data", payload)
    return stream.getvalue()


def test_artifact_routing_preserves_directories_and_only_owned_files(tmp_path):
    expected = {
        "AP_99_P1_Blue_Fox.apcivvi": (1, container(1)),
        "AP-99-P2-Steel_0.6.8.zip": (2, container(2)),
        "AP-99-P3-Hearts_0.6.8.zip": (3, container(3)),
        "AP-99-P4-Sora-20Dec2026-000810_0.6.8.zip": (4, container(4)),
        "more/unusual-name.zip": (2, container(2)),
        "P1/settings/hints.txt": (1, b"slot-specific hints"),
        "P2/settings/hints.txt": (2, b"different hints"),
        "Blue_Fox/options.yaml": (1, b"option: true"),
        "Blue Fox/layout.json": (1, b"{}"),
        "AP_99_P3_Hearts/settings.yml": (3, b"settings: true"),
    }
    archive = tmp_path / "seed.zip"
    with zipfile.ZipFile(archive, "w") as z:
        for rel, (_, data) in expected.items():
            z.writestr(rel, data)
        for rel in [
            "AP_99_Spoiler.txt",
            "P1/Spoiler.txt",
            "P2/logs/events.json",
            "host.yaml",
            "P1/archipelago.json",
            "P1/full.sfc",
            "P1/world.apworld",
            "P1/current.apsave",
            "P1/game.iso",
            "P1/run.exe",
            "P1/tools.py",
            "P1/run.application",
            "P1/desktop.ini",
            "P1/server.archipelago",
            "P2/datapackage.json",
            "README.txt",
            "unrelated.zip",
            "unrelated.json",
            "random.aptest",
            "P100/other.txt",
            "../P1/bad.txt",
            "P1/../../bad.txt",
            "C:/P1/bad.txt",
            r"P1\bad.txt",
            "/P1/bad.txt",
            "P1/NUL.txt",
        ]:
            z.writestr(rel, b"ignored")
        symlink = zipfile.ZipInfo("P1/link.json")
        symlink.external_attr = (stat.S_IFLNK | 0o777) << 16
        z.writestr(symlink, b"../../host.yaml")
    directory = tmp_path / "patches"
    result = extract_player_files(archive, directory, SLOTS)
    assert {row["file"]: Path(row["path"]).read_bytes() for row in result} == {
        key: data for key, (_, data) in expected.items()
    }
    assert not (tmp_path / "bad.txt").exists()
    # Stray files manually added to a legacy session are also ignored on refresh.
    (directory / "unrelated.zip").write_bytes(b"ignored")
    (directory / "P1" / "game.gba").touch()
    assert player_files(directory, SLOTS) == {key: n for key, (n, _) in expected.items()}


@pytest.mark.parametrize("conflict", ["ambiguous", "duplicate", "wrong-game"])
def test_invalid_files_fail_before_publication(tmp_path, conflict):
    archive = tmp_path / "seed.zip"
    slots = dict(SLOTS)
    with zipfile.ZipFile(archive, "w") as z:
        if conflict == "ambiguous":
            z.writestr("AP_99_P1_Blue_Fox.apcivvi", container(2))
        elif conflict == "wrong-game":
            slots[1] = ("Blue Fox", "Hollow Knight")
            z.writestr("player.apcivvi", container(1))
        else:
            z.writestr("P2/hints.txt", "first")
            z.writestr("P2/HINTS.txt", "second")
    with pytest.raises(ValueError, match="Conflicting|Duplicate|Wrong game"):
        extract_player_files(archive, tmp_path / "patches", slots)


def test_joining_zips_do_not_bypass_continuing_patch_checks(tmp_path):
    before, after = tmp_path / "original", tmp_path / "new"
    for folder in (before, after):
        (folder / "P1").mkdir(parents=True)
        (folder / "P1/hints.txt").write_text("keep")
    mod = after / "AP-99-P2-Steel_0.6.8.zip"
    mod.write_bytes(container(2))
    (after / "AP-99-P3-Hearts_0.6.8.zip").write_bytes(container(3))
    (after / "AP-99-P4-Sora-20Dec2026-000810_0.6.8.zip").write_bytes(container(4))
    md = {"slot_info": SLOTS}
    _check_patches(before, after, {"slot_info": {1: SLOTS[1]}}, md, {1: 1})
    (before / mod.name).write_bytes(container(2, b"changed"))
    with pytest.raises(ValueError, match="patch for Steel changed"):
        _check_patches(before, after, md, md, {1: 1, 2: 2})
    (after / "P1/hints.txt").write_text("modified")
    with pytest.raises(ValueError, match="patch for Blue Fox changed"):
        _check_patches(before, after, md, md, {1: 1})


def test_legacy_zip_needs_both_a_slot_and_a_game_payload(tmp_path):
    for name in ("AP-99-P2-Steel_0.5.zip", "unrelated.zip", "AP-99-P2-extra.zip"):
        with zipfile.ZipFile(tmp_path / name, "w") as z:
            z.writestr("top/info.json", "{}")
            if "extra" not in name:
                z.writestr("top/control.lua", "-- game")
    assert player_files(tmp_path, SLOTS) == {"AP-99-P2-Steel_0.5.zip": 2}
