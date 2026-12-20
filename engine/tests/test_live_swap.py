"""Exercise the real swap path, independent of the AbstractWorld test model."""

from __future__ import annotations

import os
import runpy
import sys
import zipfile
from collections import namedtuple
from pathlib import Path
from types import SimpleNamespace

import pytest
import yaml
from acs_engine import generation, rebalance
from acs_engine.ap_loader import FallbackNetworkItem, FallbackNetworkSlot
from acs_engine.generation import HELPER_GAME, HELPER_NAME
from acs_engine.state import (
    empty_apsave,
    load_apsave,
    load_multidata,
    save_apsave,
    save_meta,
    save_multidata,
)

FM = "Yu-Gi-Oh! Forbidden Memories"
VICTORY = 0x4B1DDEFFFFFF
FINAL = 0x4B1DDE001026
SHAR = "Simpsons Hit and Run"
XD = "Pokemon XD Gale of Darkness"


def _snapshot(folder):
    return {p.relative_to(folder): p.read_bytes() for p in folder.rglob("*") if p.is_file()}


def test_generator_reports_fill_failure_without_spoilers(tmp_path, monkeypatch):
    (tmp_path / "ArchipelagoGenerate").touch()
    result = SimpleNamespace(
        returncode=255,
        stderr="Fill.FillError: No more spots.\n" + "Secret placement\n" * 20 + "EOFError: EOF",
    )
    monkeypatch.setattr(generation.subprocess, "run", lambda *args, **kwargs: result)
    with pytest.raises(RuntimeError) as exc:
        generation.run_generator(tmp_path, tmp_path, tmp_path, 1234)
    assert str(exc.value) == "ArchipelagoGenerate failed. No more spots."


def test_swap_stages_world_data_without_copying_player_files(tmp_path, monkeypatch):
    root, stage = tmp_path / "ap", tmp_path / "stage"
    resources = ["map.json", "packs/index.json", "packs/extra/level.JSON", "packs/hints.txt", "packs/area.csv", "packs/mod.xml"]
    excluded = ["Players/config.json", "logs/test.json", "output/seed.json", "packs/data.apsave", "acs_patches/secret.txt"]
    for name in resources + excluded:
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text("original")
    (root / "packs/empty").mkdir()
    (root / "ArchipelagoGenerate").touch()
    stage.mkdir()

    def generate(runtime, players, output, seed):
        assert (runtime / "packs/empty").is_dir()
        for name in resources:
            assert (runtime / name).read_text() == "original"
            (runtime / name).write_text("updated")
        assert all(not (runtime / name).exists() for name in excluded)
        return output / "result.zip"

    monkeypatch.setattr(generation, "run_generator", generate)
    generation.generate_swap(root, stage, [], {}, 1234)
    assert all((root / name).read_text() == "original" for name in resources)


@pytest.fixture
def session(tmp_path, monkeypatch):
    previous = {
        "seed_name": "same-seed",
        "slot_info": {1: FallbackNetworkSlot("Homer", SHAR), 2: FallbackNetworkSlot("Bob", "Gone")},
        "connect_names": {"Homer": (0, 1), "Bob": (0, 2)},
        "locations": {1: {10: (30, 1, 1), 11: (90, 2, 0), 12: (32, 1, 1)}, 2: {20: (31, 1, 1)}},
        "slot_data": {1: {"card_locations": (10, 11, 12), "ingamehints": {}}, 2: {}},
        "precollected_items": {1: [31], 2: []},
    }
    save = empty_apsave(previous)
    save["location_checks"] = {(0, 1): {10, 11}, (0, 2): {20}}
    remote = FallbackNetworkItem(31, 20, 2, 1)
    save["received_items"] = {
        (0, 1, True): [remote, FallbackNetworkItem(30, 10, 1, 1)],
        (0, 1, False): [remote],
        (0, 2, True): [FallbackNetworkItem(90, 11, 1, 0)],
        (0, 2, False): [FallbackNetworkItem(90, 11, 1, 0)],
    }
    folder = tmp_path / "session"
    players = folder / "Players"
    players.mkdir(parents=True)
    for name, game in (("Homer", SHAR), ("Alice", FM)):
        (players / f"{name}.yaml").write_text(yaml.safe_dump({"name": name, "game": game}))
    md, sv, meta = (
        folder / "current.archipelago",
        folder / "current.apsave",
        folder / "session_meta.json",
    )
    save_multidata(md, previous)
    save_apsave(sv, save)
    save_meta(meta, {"epoch": 1, "seed": 555})
    patch = "AP_same-seed_P1_Homer_SHAR_0.6.8.apshar"
    (folder / "patches").mkdir()
    (folder / "patches" / patch).write_bytes(b"original")
    generated = {
        "seed_name": "same-seed",
        "slot_info": {
            1: previous["slot_info"][1],
            2: FallbackNetworkSlot("Alice", FM),
            3: FallbackNetworkSlot(HELPER_NAME, HELPER_GAME),
        },
        "connect_names": {"Homer": (0, 1), "Alice": (0, 2), HELPER_NAME: (0, 3)},
        "locations": {
            1: {10: (30, 1, 1), 11: (41, 2, 0), 12: (32, 1, 1)},
            2: {23: (42, 2, 0), FINAL: (VICTORY, 2, 1)},
            3: {},
        },
        "slot_data": {
            1: {"card_locations": (10, 11, 12), "ingamehints": {32: (12, 1)}},
            2: {"f": (33, 34, 35, 36, 37, 38)},
            3: {"extra": {"1": [31]}, "filler_added": 1},
        },
        "precollected_items": {1: [31, 31], 2: [], 3: []},
        "datapackage": {HELPER_GAME: {}, FM: {}, SHAR: {}},
        "minimum_versions": {"clients": {1: (), 2: (), 3: ()}},
        "spheres": [{1: {10, 11, 12}, 2: {23}}, {2: {FINAL}}],
    }
    generated["slot_data"][3]["placements"] = [
        (slot, address, reward)
        for slot, table in generated["locations"].items()
        for address, reward in table.items()
    ]
    patches = {patch: b"original", "AP_same-seed_P2_Alice.aptest": b"new"}

    def generate(root, staging, documents, plan, seed):
        assert seed == 555
        assert [d["name"] for d in documents] == ["Homer", "Alice"]
        assert plan["continuing"][0]["extra"] == [[31, 1, 1]]
        save_multidata(staging / "test.archipelago", generated)
        path = staging / "test.zip"
        with zipfile.ZipFile(path, "w") as z:
            z.write(staging / "test.archipelago", "test.archipelago")
            for filename, contents in patches.items():
                z.writestr(filename, contents)
        return path

    monkeypatch.setattr(rebalance, "generate_swap", generate)
    return SimpleNamespace(
        root=folder,
        generated=generated,
        patch=patch,
        patches=patches,
        run=lambda dry_run: rebalance.run_cog_swap(tmp_path, md, sv, players, folder, meta, dry_run),
    )


def test_publishes_generator_placements_without_shuffling(session):
    before = _snapshot(session.root)
    assert session.run(True)["open_locations"] == 3
    assert before == _snapshot(session.root)
    report = session.run(False)
    assert report["joining"] == ["Alice"] and report["departing"] == ["Bob"]
    _, md = load_multidata(session.root / "current.archipelago")
    save = load_apsave(session.root / "current.apsave", md)
    assert md["locations"] == {p: session.generated["locations"][p] for p in (1, 2)}
    assert md["locations"][2][FINAL] == (VICTORY, 2, 1)
    assert md["spheres"] == session.generated["spheres"]
    assert md["precollected_items"] == {1: [31], 2: []}
    assert save["location_checks"] == {(0, 1): {10, 11}, (0, 2): set()}
    assert save["received_items"][0, 1, True] == [(31, 20, 0, 1), (30, 10, 1, 1)]
    assert save["received_items"][0, 1, False] == [(31, 20, 0, 1)]
    for own in (False, True):
        assert save["received_items"][0, 2, own] == [(41, 11, 1, 0)]
    assert save["connect_names"] == md["connect_names"] == {"Homer": (0, 1), "Alice": (0, 2)}
    assert HELPER_GAME not in md["datapackage"]
    assert _snapshot(session.root / "patches") == {Path(k): v for k, v in session.patches.items()}
    assert (
        _snapshot(Path(report["backup_dir"]))[Path("current.apsave")] == before[Path("current.apsave")]
    )


@pytest.mark.parametrize("problem", ["checks", "cards", "victory", "patch", "history", "start", "proof"])
@pytest.mark.parametrize("dry_run", [True, False])
def test_rejects_unsafe_archive_before_publication(session, problem, dry_run):
    md = session.generated
    if problem == "checks":
        md["locations"][1][999] = md["locations"][1].pop(12)  # Same count, different ID.
        md["slot_data"][3]["placements"][2] = (1, 999, (32, 1, 1))
    elif problem == "cards":
        md["slot_data"][1]["card_locations"] = (10, 11, 999)
    elif problem == "victory":
        md["locations"][2][FINAL], md["locations"][2][23] = (
            md["locations"][2][23],
            md["locations"][2][FINAL],
        )
    elif problem == "patch":
        session.patches[session.patch] = b"different world"
    elif problem == "history":
        md["locations"][1][10] = (41, 2, 0)
        md["slot_data"][3]["placements"][0] = (1, 10, (41, 2, 0))
    elif problem == "start":
        md["precollected_items"][1].append(99)
    elif problem == "proof":
        md["slot_data"][3] = {}
    before = _snapshot(session.root)
    with pytest.raises(ValueError):
        session.run(dry_run)
    assert before == _snapshot(session.root)


def test_changed_remaining_item_is_rejected(session):
    session.generated["locations"][1][12] = (9999, 1, 1)
    session.generated["slot_data"][3]["placements"][2] = (1, 12, (9999, 1, 1))
    session.generated["slot_data"][1]["ingamehints"] = {}
    with pytest.raises(ValueError, match="remaining items"):
        session.run(False)


def test_inconsistent_save_is_rejected_before_generation(session):
    md = load_multidata(session.root / "current.archipelago")[1]
    path = session.root / "current.apsave"
    save = load_apsave(path, md)
    save["received_items"][0, 1, True].pop()
    save_apsave(path, save)
    before = _snapshot(session.root)
    with pytest.raises(ValueError, match=r"delivered items disagree for Homer .*1 unmatched checks, 1 local"):
        session.run(False)
    assert _snapshot(session.root) == before


def test_failed_publication_restores_session(session, monkeypatch):
    before = _snapshot(session.root)
    replace = Path.replace

    def fail_last_write(source, destination):
        if source.name == "meta" and destination.name == "session_meta.json":
            raise OSError("injected write failure")
        return replace(source, destination)

    monkeypatch.setattr(Path, "replace", fail_last_write)
    with pytest.raises(OSError, match="injected"):
        session.run(False)
    after = _snapshot(session.root)
    assert {k: v for k, v in after.items() if k.parts[0] != "backups"} == before


@pytest.fixture
def swap_world(monkeypatch):
    # Load the packaged hook without caching the fake AP classes in sys.modules.
    class State:
        def __init__(self, mw):
            self.collected = []

        def collect(self, item, prevent_sweep, loc):
            self.collected.append(loc.address)

    monkeypatch.setitem(
        sys.modules, "BaseClasses", SimpleNamespace(CollectionState=State, Region=object)
    )
    monkeypatch.setitem(sys.modules, "worlds.AutoWorld", SimpleNamespace(World=object))
    monkeypatch.setitem(sys.modules, "worlds.generic.Rules", SimpleNamespace(add_item_rule=None))
    module = runpy.run_path(str(Path(rebalance.__file__).with_name("swap_world.py")))
    return module["SwapWorld"]()


def test_remote_checks_leave_room_for_outgoing_items(swap_world):
    Location = namedtuple("Location", ["player", "address"])
    remote = [Location(1, n) for n in range(3)]
    flexible = [Location(2, n) for n in range(4)]
    locations = flexible + remote
    outgoing = [SimpleNamespace(player=1) for _ in range(3)]
    other = [SimpleNamespace(player=2) for _ in range(4)]
    swap_world.remote_only = set(remote)
    swap_world.fill_hook([outgoing[0], *other], [outgoing[1]], [outgoing[2]], locations)
    # AP can still choose a local check first. The three items that cannot go
    # home have room even if AP places all four of the other items first.
    assert locations == flexible[:1] + remote + flexible[1:]
    swap_world.multiworld = SimpleNamespace(player_name={1: "Alice"})
    with pytest.raises(ValueError, match="Alice's patch requires remote rewards"):
        swap_world.fill_hook([], [], outgoing, remote)


def test_world_hook_preserves_numbered_victory_and_disallows_unbeatable_fill(swap_world):
    class Location:
        def __init__(self, address, item):
            self.name, self.address, self.item, self.player = str(address), address, item, 1

        def place_locked_item(self, item):
            assert self.item is None
            self.item = item

        def can_fill(self, *args, **kwargs):
            return True

    victory = SimpleNamespace(code=VICTORY, player=1, flags=1)
    key = SimpleNamespace(code=22, player=1, flags=1)
    filler = SimpleNamespace(code=12, player=1, flags=0)
    boss = Location(FINAL, victory)
    cleared = Location(10, None)
    open_check = Location(11, None)
    locations = [boss, cleared, open_check]
    helper = swap_world
    helper.plan = {
        "fill_seed": None,
        "continuing": [
            {
                "slot": 1,
                "game": FM,
                "locations": {
                    str(FINAL): [VICTORY, 1, 1],
                    "10": [22, 1, 1],
                    "11": [12, 1, 0],
                },
                "checked": [10],
                "extra": [],
            }
        ],
    }
    mw = helper.multiworld = SimpleNamespace(
        player_name={1: "Alice"},
        itempool=[key, filler],
        state=object(),
        get_locations=lambda player: locations,
        get_filled_locations=lambda: [loc for loc in locations if loc.item],
        can_beat_game=lambda starting_state: False,
    )
    helper.prepare_fill()
    assert boss.item is victory and cleared.item is key and mw.itempool == [filler]
    open_check.item = filler
    with pytest.raises(ValueError, match="every goal"):
        helper.pre_output()
    mw.can_beat_game = lambda starting_state: starting_state.collected == [10]
    helper.pre_output()
    assert [1, FINAL, [VICTORY, 1, 1]] in helper.fill_slot_data()["placements"]
    boss.item = filler
    with pytest.raises(ValueError, match="protected"):
        helper.pre_output()
    with pytest.raises(ValueError, match="fixed placement"):
        helper.prepare_fill()


@pytest.mark.skipif(not os.getenv("ACS_TEST_AP_ROOT"), reason="Requires an AP install with fm.apworld")
def test_real_archipelago_join(tmp_path):
    ap = Path(os.environ["ACS_TEST_AP_ROOT"])
    players = tmp_path / "Players"
    players.mkdir()
    meta = tmp_path / "session_meta.json"
    (players / "first.yaml").write_text(
        yaml.safe_dump({"name": "First", "game": "ChecksFinder", "ChecksFinder": {}})
    )
    report = rebalance.generate_initial_seed(ap, players, tmp_path, meta, seed=1234)
    path, sv = Path(report["multidata"]), Path(report["save"])
    before = load_multidata(path)[1]
    save = empty_apsave(before)
    loc = min(before["spheres"][0][1])
    code, _, flags = before["locations"][1][loc]
    save["location_checks"][0, 1].add(loc)
    save["received_items"][0, 1, True] = [FallbackNetworkItem(code, loc, 1, flags)]
    save_apsave(sv, save)
    (players / "second.yaml").write_text(
        yaml.safe_dump(
            {
                "name": "Egypt",
                "game": FM,
                FM: {
                    "final6_progression": "fixed",
                    "final6_sequence": "all_6_shuffled",
                    "item_mode": "cards",
                },
            }
        )
    )
    # Get the expected boss from a normal AP generation with no swap helper.
    control = tmp_path / "control"
    normal = rebalance.generate_initial_seed(
        ap, players, control, control / "session_meta.json", seed=1234
    )
    baseline = load_multidata(Path(normal["multidata"]))[1]
    victory = baseline["datapackage"][FM]["item_name_to_id"]["Egypt saved"]
    (boss,) = [loc for loc, reward in baseline["locations"][2].items() if reward[0] == victory]
    assert boss != FINAL  # This seed finishes on a different duelist.
    rebalance.run_cog_swap(ap, path, sv, players, tmp_path, meta)
    joined = load_multidata(path)[1]
    assert set(joined["locations"][1]) == set(before["locations"][1])
    assert joined["locations"][1][loc] == before["locations"][1][loc]
    assert joined["slot_data"][1] == before["slot_data"][1]
    assert joined["locations"][2].keys() == baseline["locations"][2].keys()
    assert joined["locations"][2][boss] == (victory, 2, 1)
    assert (
        sum(reward[0] == victory for table in joined["locations"].values() for reward in table.values())
        == 1
    )
    rebalance.run_cog_swap(ap, path, sv, players, tmp_path, meta, seed=7)
    after = load_multidata(path)[1]
    assert after["locations"][2][boss] == (victory, 2, 1)
    assert after["slot_data"][2] == joined["slot_data"][2]


@pytest.mark.skipif(not os.getenv("ACS_TEST_AP_ROOT"), reason="Requires a local AP install")
def test_real_departure_then_return_with_different_game(tmp_path):
    ap = Path(os.environ["ACS_TEST_AP_ROOT"])
    for world in ("pokemon_xd", "simpsonshitnrun", "fm", "checksmate"):
        if not (ap / "custom_worlds" / f"{world}.apworld").is_file():
            pytest.skip(f"Requires {world}.apworld")
    players = tmp_path / "Players"
    players.mkdir()
    meta = tmp_path / "session_meta.json"

    def write_player(slot, name, game):
        options = {"final6_sequence": "all_6_shuffled", "item_mode": "cards"} if game == FM else {}
        (players / f"{slot}.yaml").write_text(
            yaml.safe_dump({"name": name, "game": game, game: options})
        )

    write_player(1, "Alice", XD)
    write_player(2, "Bob", SHAR)
    write_player(3, "Casey", FM)
    report = rebalance.generate_initial_seed(ap, players, tmp_path, meta, seed=1234)
    path, sv = Path(report["multidata"]), Path(report["save"])
    args = ap, path, sv, players, tmp_path, meta
    original = load_multidata(path)[1]
    patches = _snapshot(tmp_path / "patches")

    def play(md, count):
        save = load_apsave(sv, md)
        for player, locations in md["locations"].items():
            done = save["location_checks"][0, player]
            available = [
                loc
                for sphere in md["spheres"][:2]
                for loc in sorted(sphere.get(player, ()))
                if loc not in done
            ]
            for loc in available[:count]:
                done.add(loc)
                code, recipient, flags = locations[loc]
                item = FallbackNetworkItem(code, loc, player, flags)
                save["received_items"].setdefault((0, recipient, True), []).append(item)
                if recipient != player:
                    save["received_items"].setdefault((0, recipient, False), []).append(item)
        save_apsave(sv, save)
        return save

    before = play(original, 20)
    (players / "3.yaml").unlink()
    # Leaving XD alone would require changing the local items in its patch.
    (players / "2.yaml").unlink()
    snapshot = _snapshot(tmp_path)
    with pytest.raises(RuntimeError, match="patch requires remote rewards"):
        rebalance.run_cog_swap(*args)
    assert _snapshot(tmp_path) == snapshot
    write_player(2, "Bob", SHAR)
    leave = rebalance.run_cog_swap(*args)
    assert leave["departing"] == ["Casey"]
    replacements = len(before["received_items"][0, 3, False])
    assert leave["overflow_granted"] == replacements > 0
    between = load_multidata(path)[1]
    left = load_apsave(sv, between)
    assert set(between["locations"]) == {1, 2}
    for p in (1, 2):
        assert left["location_checks"][0, p] == before["location_checks"][0, p]
        prior = before["received_items"][0, p, True]
        assert left["received_items"][0, p, True][: len(prior)] == [
            item._replace(player=0) if item.player == 3 else item for item in prior
        ]
    assert (
        sum(
            len(left["received_items"][0, p, True]) - len(before["received_items"][0, p, True])
            for p in (1, 2)
        )
        == replacements
    )

    continued = play(between, 5)
    write_player(3, "Casey", "ChecksMate")
    assert rebalance.run_cog_swap(*args)["joining"] == ["Casey"]
    final = load_multidata(path)[1]
    save = load_apsave(sv, final)
    assert final["slot_info"][3].game == "ChecksMate"
    assert not save["location_checks"][0, 3]
    assert save["received_items"] == continued["received_items"]
    for p in (1, 2):
        assert save["location_checks"][0, p] == continued["location_checks"][0, p]
        assert final["locations"][p].keys() == original["locations"][p].keys()
    for loc, reward in original["locations"][1].items():
        if reward[1] == 1:
            assert final["locations"][1][loc] == reward
        else:
            assert final["locations"][1][loc][1] != 1
    assert any(r[1] == 3 for p in (1, 2) for r in final["locations"][p].values())
    assert any(r[1] != 3 for r in final["locations"][3].values())
    for filename, payload in patches.items():
        if "_P1_" in filename.name or "_P2_" in filename.name:
            assert (tmp_path / "patches" / filename).read_bytes() == payload
