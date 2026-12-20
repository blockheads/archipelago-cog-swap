"""Cog-swap through a frozen generator binary: continuing players keep their own world."""

from __future__ import annotations

import os
import stat
import sys
from pathlib import Path

import pytest

from acs_engine.ap_loader import FallbackNetworkItem
from acs_engine.artifacts import player_files
from acs_engine.rebalance import generate_initial_seed, run_cog_swap
from acs_engine.state import load_apsave, load_multidata, save_apsave

ENGINE_DIR = Path(__file__).resolve().parents[1]

# Stand-in for `ArchipelagoGenerate`. Like Simpsons Hit and Run, each player's world bakes
# per-seed choices into several outputs at once: which 6 of 40 possible location ids exist,
# a `VerifyID` + `card_locations` in slot_data, and a patch file carrying the same ID whose
# name has a world suffix after the player name.
FAKE_GENERATOR = f"""#!{sys.executable}
import random, sys, zipfile
from pathlib import Path
sys.path.insert(0, {str(ENGINE_DIR)!r})
import yaml
from acs_engine.ap_loader import FallbackNetworkSlot
from acs_engine.state import save_multidata
a = dict(zip(sys.argv[1::2], sys.argv[2::2]))
seed = a["--seed"]
docs = []
for p in sorted(Path(a["--player_files_path"]).glob("*.yaml")):
    docs.extend(d for d in yaml.safe_load_all(p.read_text()) if isinstance(d, dict))
md = {{"seed_name": "S" + seed, "slot_info": {{}}, "connect_names": {{}}, "locations": {{}},
      "slot_data": {{}}, "precollected_items": {{}}, "spheres": []}}
patches = {{}}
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
    rng = random.Random(seed + d["name"])
    base = 1000 * slot
    locs = sorted(rng.sample(range(base, base + 40), 6))
    vid = "AP-S%s-P%d-%s" % (seed, slot, d["name"].replace(" ", "_"))
    md["slot_info"][slot] = FallbackNetworkSlot(d["name"], d["game"])
    md["connect_names"][d["name"]] = (0, slot)
    # every item is progression for its own player, so nothing is trimmed
    md["locations"][slot] = {{loc: (500000 + loc, slot, 1) for loc in locs}}
    md["slot_data"][slot] = {{"VerifyID": vid, "card_locations": tuple(locs)}}
    md["precollected_items"][slot] = [rng.randint(1, 9)]
    patches["AP_S%s_P%d_%s_SHAR_0.6.8.apshar" % (seed, slot, d["name"].replace(" ", "_"))] = vid
out = Path(a["--outputpath"])
save_multidata(out / "tmp.archipelago", md)
with zipfile.ZipFile(out / ("AP_S" + seed + ".zip"), "w") as zf:
    zf.write(out / "tmp.archipelago", "AP_S" + seed + ".archipelago")
    for name, vid in patches.items():
        zf.writestr(name, vid)
(out / "tmp.archipelago").unlink()
"""


def _yaml(players: Path, name: str, game: str = "Simpsons Hit and Run") -> None:
    (players / f"{name}.yaml").write_text(f"name: {name}\ngame: {game}\n")


@pytest.mark.skipif(os.name == "nt", reason="fake generator is a shebang script")
def test_continuing_player_keeps_locations_slot_data_inventory_and_patch(tmp_path: Path) -> None:
    ap_root = tmp_path / "Archipelago"
    ap_root.mkdir()
    gen = ap_root / "ArchipelagoGenerate"
    gen.write_text(FAKE_GENERATOR)
    gen.chmod(gen.stat().st_mode | stat.S_IXUSR)

    sess = tmp_path / "sess"
    players = sess / "Players"
    players.mkdir(parents=True)
    _yaml(players, "big hass")
    _yaml(players, "plumber")
    meta = sess / "session_meta.json"
    generate_initial_seed(ap_root, players, sess, meta, seed=1)
    md_path, save_path = sess / "current.archipelago", sess / "current.apsave"

    _v, old_md = load_multidata(md_path)
    old_locs = old_md["locations"][1]
    old_patch = sess / "patches" / "AP_S1_P1_big_hass_SHAR_0.6.8.apshar"
    assert old_patch.read_text() == old_md["slot_data"][1]["VerifyID"] == "AP-S1-P1-big_hass"

    # "big hass" checks one location (which sends that item), then John joins.
    checked = sorted(old_locs)[0]
    save = load_apsave(save_path, old_md)
    save["location_checks"][(0, 1)] = {checked}
    save["received_items"][(0, 1, True)] = [FallbackNetworkItem(old_locs[checked][0], checked, 1, 1)]
    save_apsave(save_path, save)
    _yaml(players, "A John", "Pokemon XD")  # sorts first, but existing slots stay fixed
    report = run_cog_swap(ap_root, md_path, save_path, players, sess, meta, seed=2)
    assert report["continuing"] == ["big hass", "plumber"] and report["joining"] == ["A John"]

    _v, md = load_multidata(md_path)
    slot = md["connect_names"]["big hass"][1]
    assert slot == 1
    # Same world as before: location ids, slot_data, start inventory...
    assert set(md["locations"][slot]) == set(old_locs)
    assert md["slot_data"][slot] == old_md["slot_data"][1]
    assert set(md["slot_data"][slot]["card_locations"]) == set(md["locations"][slot])
    assert md["precollected_items"][slot] == old_md["precollected_items"][1]
    # ...and the patch that goes with it, not the freshly generated one.
    mine = sorted(p.name for p in (sess / "patches").iterdir() if "big_hass" in p.name)
    assert mine == ["AP_S1_P1_big_hass_SHAR_0.6.8.apshar"]
    assert old_patch.read_text() == "AP-S1-P1-big_hass"
    assert (sess / "patches" / "AP_S1_P3_A_John_SHAR_0.6.8.apshar").is_file()

    # Progress: the check is kept, and exactly the items not yet sent are still placed.
    new_save = load_apsave(save_path, md)
    assert new_save["location_checks"][(0, slot)] == {checked}
    assert md["locations"][slot][checked][0] == old_locs[checked][0]
    waiting = sorted(
        item
        for s, locs in md["locations"].items()
        for loc, (item, dest, _f) in locs.items()
        if dest == slot and not (s == slot and loc == checked)
    )
    assert waiting == sorted(item for loc, (item, _d, _f) in old_locs.items() if loc != checked)

    # A second swap (nobody changes) must still leave the world untouched.
    run_cog_swap(ap_root, md_path, save_path, players, sess, meta, seed=3)
    _v, md3 = load_multidata(md_path)
    assert set(md3["locations"][slot]) == set(old_locs)
    assert md3["slot_data"][slot]["VerifyID"] == "AP-S1-P1-big_hass"
    assert sorted(p.name for p in (sess / "patches").iterdir()) == [
        "AP_S1_P1_big_hass_SHAR_0.6.8.apshar",
        "AP_S1_P2_plumber_SHAR_0.6.8.apshar",
        "AP_S1_P3_A_John_SHAR_0.6.8.apshar",
    ]


def test_patch_owner_handles_world_suffixes_spaces_and_similar_names(tmp_path):
    slots = {i: (name, "Game") for i, name in enumerate(["John Mon", "bighass", "bob_2", "bob"], 1)}
    expected = {
        "AP_636_P2_bighass_SHAR_0.6.8.apshar": 2,
        "AP_636_P1_John_Mon.appxd": 1,
        "AP_636_P3_bob_2.apmc": 3,
        "AP_636_P4_bob.apmc": 4,
    }
    for name in [*expected, "AP_636_P5_bobby.apmc", "readme.txt"]:
        (tmp_path / name).write_bytes(b"patch")
    assert player_files(tmp_path, slots) == expected
