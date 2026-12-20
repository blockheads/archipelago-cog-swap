"""Importing a game generated outside acs, then cog-swapping it through a source checkout."""

from __future__ import annotations

import hashlib
import zipfile
from pathlib import Path

import pytest

from acs_engine.ap_loader import FallbackNetworkItem, FallbackNetworkSlot
from acs_engine.generation import _generator
from acs_engine.rebalance import import_existing_game, run_cog_swap
from acs_engine.state import (
    empty_apsave,
    load_apsave,
    load_meta,
    load_multidata,
    save_apsave,
    save_multidata,
)

ENGINE_DIR = Path(__file__).resolve().parents[1]
GAMES = {"Hollow Knight": 1000, "Stardew Valley": 2000}

# Stand-in for a source checkout's Generate.py: run the same way (`python Generate.py
# --player_files_path ... --outputpath ... --seed N`), it writes an AP_<seed>.zip in which every
# player gets four locations holding two of their own progression items and two filler items.
FAKE_GENERATE = f"""
import sys, zipfile
from pathlib import Path
sys.path.insert(0, {str(ENGINE_DIR)!r})
import yaml
from acs_engine.ap_loader import FallbackNetworkSlot
from acs_engine.state import save_multidata
GAMES = {GAMES!r}
a = dict(zip(sys.argv[1::2], sys.argv[2::2]))
docs = []
for p in sorted(Path(a["--player_files_path"]).glob("*.yaml")):
    docs.extend(d for d in yaml.safe_load_all(p.read_text()) if isinstance(d, dict))
assert int(a["--seed"]) == 54321
md = {{"seed_name": "424242", "slot_info": {{}}, "connect_names": {{}},
      "locations": {{}}, "slot_data": {{}}, "precollected_items": {{}}}}
for slot, d in enumerate(docs, 1):
    if d["game"] == "ACS Swap":
        md["slot_info"][slot] = FallbackNetworkSlot(d["name"], d["game"])
        md["connect_names"][d["name"]] = (0, slot)
        md["locations"][slot] = {{}}
        md["precollected_items"][slot] = []
        md["datapackage"] = {{"ACS Swap": {{}}}}
        md["minimum_versions"] = {{"clients": {{slot: ()}}}}
        md["slot_data"][slot] = {{"extra": {{}}, "filler_added": 0,
            "placements": [(s, a, r) for s, locs in md["locations"].items() for a, r in locs.items()]}}
        continue
    base = GAMES[d["game"]]
    md["slot_info"][slot] = FallbackNetworkSlot(d["name"], d["game"])
    md["connect_names"][d["name"]] = (0, slot)
    md["locations"][slot] = {{base + i: (base + 100 + i, slot, 1 if i < 2 else 0) for i in range(4)}}
    if slot <= 2:
        md["locations"][slot] = {{base+i: (base+100+i if i%2 else 3100-base+i, slot if i%2 else 3-slot, 1 if i<2 else 0) for i in range(4)}}
    md["slot_data"][slot] = {{"original": d["name"].lower()}}
    md["precollected_items"][slot] = []
out = Path(a["--outputpath"])
save_multidata(out / "tmp.archipelago", md)
with zipfile.ZipFile(out / ("AP_" + a["--seed"] + ".zip"), "w") as zf:
    zf.write(out / "tmp.archipelago", "AP_" + a["--seed"] + ".archipelago")
    zf.writestr("AP_424242_P2_Bob.apsv", b"bob patch")
(out / "tmp.archipelago").unlink()
"""


def _external_game(dir_: Path) -> tuple[Path, Path]:
    """An AP_*.zip plus a partly played .apsave, as stock Archipelago leaves them."""
    md = {
        "seed_name": "424242",
        "slot_info": {
            1: FallbackNetworkSlot("Alice", "Hollow Knight"),
            2: FallbackNetworkSlot("Bob", "Stardew Valley"),
        },
        "connect_names": {"Alice": (0, 1), "Bob": (0, 2)},
        "locations": {
            1: {
                1000 + i: (1100 + i if i % 2 else 2100 + i, 1 if i % 2 else 2, 1 if i < 2 else 0)
                for i in range(4)
            },
            2: {
                2000 + i: (2100 + i if i % 2 else 1100 + i, 2 if i % 2 else 1, 1 if i < 2 else 0)
                for i in range(4)
            },
        },
        "slot_data": {1: {"original": "alice"}, 2: {"original": "bob"}},
        "precollected_items": {1: [], 2: []},
    }
    dir_.mkdir(parents=True, exist_ok=True)
    raw = dir_ / "raw.archipelago"
    save_multidata(raw, md)
    zip_path = dir_ / "AP_424242.zip"
    with zipfile.ZipFile(zip_path, "w") as zf:
        zf.write(raw, "AP_424242.archipelago")
        zf.writestr("AP_424242_Spoiler.txt", "Archipelago Version 0.6.7  -  Seed: 54321\nPrivate")
        zf.writestr("AP_424242_P2_Bob.apsv", b"bob patch")
    raw.unlink()
    save = empty_apsave(md)
    save["seed_name"] = "424242"
    save["location_checks"][(0, 1)] = {1000, 1001}
    save["location_checks"][(0, 2)] = {2000}
    save["received_items"][(0, 1, True)] = [
        FallbackNetworkItem(1101, 1001, 1, 1),
        FallbackNetworkItem(1100, 2000, 2, 1),
    ]
    save["received_items"][(0, 2, True)] = [FallbackNetworkItem(2100, 1000, 1, 1)]
    save_apsave(zip_path.with_suffix(".apsave"), save)
    players = dir_ / "Players"
    players.mkdir()
    (players / "alice.yaml").write_text("name: Alice\ngame: Hollow Knight\nHollow Knight: {}\n")
    (players / "bob.yaml").write_text("name: Bob\ngame: Stardew Valley\nStardew Valley: {}\n")
    return zip_path, players


def _digests(dir_: Path) -> dict[str, str]:
    return {
        str(p.relative_to(dir_)): hashlib.sha256(p.read_bytes()).hexdigest()
        for p in dir_.rglob("*")
        if p.is_file()
    }


def test_import_requires_original_yamls(tmp_path: Path) -> None:
    zip_path, _players = _external_game(tmp_path / "ext")
    sess = tmp_path / "sess"
    with pytest.raises(ValueError, match=r"Missing: Alice \(Hollow Knight\), Bob \(Stardew Valley\)"):
        import_existing_game(zip_path, None, [], sess / "Players", sess, sess / "session_meta.json")
    assert not (sess / "current.archipelago").exists()


def test_import_rejects_save_from_another_seed(tmp_path: Path) -> None:
    zip_path, players = _external_game(tmp_path / "ext")
    other = tmp_path / "other.apsave"
    _v, md = load_multidata(zip_path)
    bad = empty_apsave(md)
    bad["seed_name"] = "999"
    save_apsave(other, bad)
    sess = tmp_path / "sess"
    with pytest.raises(ValueError, match="belongs to seed 999"):
        import_existing_game(
            zip_path, other, [players], sess / "Players", sess, sess / "session_meta.json"
        )


def test_import_then_cog_swap_via_source_checkout_keeps_progress(tmp_path: Path) -> None:
    ext = tmp_path / "ext"
    zip_path, players = _external_game(ext)
    before = _digests(ext)
    ap_root = tmp_path / "Archipelago"
    ap_root.mkdir()
    (ap_root / "Generate.py").write_text(FAKE_GENERATE)
    assert _generator(ap_root) == ap_root / "Generate.py"

    sess = tmp_path / "sess"
    meta_path = sess / "session_meta.json"
    res = import_existing_game(zip_path, None, [players], sess / "Players", sess, meta_path)
    assert [p["name"] for p in res["players"]] == ["Alice", "Bob"]
    assert [p["file"] for p in res["patches"]] == ["AP_424242_P2_Bob.apsv"]
    assert (sess / "current.apsave").read_bytes() == zip_path.with_suffix(".apsave").read_bytes()
    assert sorted(p.name for p in (sess / "Players").iterdir()) == ["Alice.yaml", "Bob.yaml"]
    assert load_meta(meta_path)["history"][0]["event"] == "import"
    assert load_meta(meta_path)["seed"] == 54321

    # Carol joins mid-run.
    (sess / "Players" / "carol.yaml").write_text(
        "name: Carol\ngame: Stardew Valley\nStardew Valley: {}\n"
    )
    report = run_cog_swap(
        ap_root,
        sess / "current.archipelago",
        sess / "current.apsave",
        sess / "Players",
        sess,
        meta_path,
        seed=7,
    )
    assert report["continuing"] == ["Alice", "Bob"] and report["joining"] == ["Carol"]

    _v, md = load_multidata(sess / "current.archipelago")
    save = load_apsave(sess / "current.apsave", md)
    assert md["seed_name"] == "424242"
    assert md["connect_names"]["Alice"] == (0, 1) and md["connect_names"]["Bob"] == (0, 2)
    assert md["connect_names"]["Carol"] == (0, 3)
    assert save["location_checks"][(0, 1)] == {1000, 1001}
    assert save["location_checks"][(0, 2)] == {2000}
    assert [tuple(i)[:3] for i in save["received_items"][(0, 1, True)]] == [
        (1101, 1001, 1),
        (1100, 2000, 2),
    ]
    assert [tuple(i)[:3] for i in save["received_items"][(0, 2, True)]] == [(2100, 1000, 1)]
    assert md["slot_data"][1] == {"original": "alice"}
    assert (sess / "patches" / "AP_424242_P2_Bob.apsv").read_bytes() == b"bob patch"

    # The host's original game files are never modified.
    assert _digests(ext) == before


def test_import_raw_world_and_explicit_seed(tmp_path):
    archive, players = _external_game(tmp_path / "ext")
    raw = archive.with_suffix(".archipelago")
    with zipfile.ZipFile(archive) as z:
        raw.write_bytes(z.read(raw.name))
    before = _digests(raw.parent)
    out = tmp_path / "session"
    meta = out / "session_meta.json"
    args = raw, None, [players], out / "Players", out, meta
    assert import_existing_game(*args)["warnings"]
    assert (out / "current.archipelago").read_bytes() == raw.read_bytes()
    with pytest.raises(ValueError, match="original generation seed"):
        run_cog_swap(
            tmp_path, out / "current.archipelago", out / "current.apsave", out / "Players", out, meta
        )
    assert not import_existing_game(*args, seed=54321)["warnings"]
    assert load_meta(meta)["seed"] == 54321
    assert _digests(raw.parent) == before


def test_failed_import_does_not_replace_session(tmp_path):
    archive, players = _external_game(tmp_path / "ext")
    out = tmp_path / "session"
    out.mkdir()
    (out / "current.archipelago").write_bytes(b"original")
    with zipfile.ZipFile(archive, "a") as z:
        z.writestr("P1/help.txt", "first")
        z.writestr("P1/HELP.txt", "second")
    with pytest.raises(ValueError, match="Duplicate player output"):
        import_existing_game(archive, None, [players], out / "Players", out, out / "session_meta.json")
    assert _digests(out) == {"current.archipelago": hashlib.sha256(b"original").hexdigest()}
