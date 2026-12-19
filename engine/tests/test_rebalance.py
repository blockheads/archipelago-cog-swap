from __future__ import annotations

from collections import Counter
from pathlib import Path

import pytest

from acs_engine.ap_loader import FallbackHint, FallbackNetworkItem, FallbackNetworkSlot
from acs_engine.rebalance import (
    FLAG_FILLER,
    FLAG_PROGRESSION,
    FLAG_TRAP,
    FLAG_USEFUL,
    AbstractWorld,
    BalanceItem,
    balance_pool,
    diff_roster,
    load_player_yamls,
    rebalance_abstract_worlds,
)
from acs_engine.state import empty_apsave


def _verify_beatable(
    multidata: dict,
    savedata: dict,
    worlds_by_slot: dict[int, AbstractWorld],
) -> None:
    """Independent sphere-sweep verifier proving every active player can finish their goal."""
    state: dict[int, Counter[int]] = {s: Counter() for s in worlds_by_slot}
    for s, w in worlds_by_slot.items():
        for pre in w.precollected:
            state[s][pre] += 1
        for net_item in savedata["received_items"].get(
            (0, s, True), savedata["received_items"].get((0, s), [])
        ):
            state[s][int(net_item[0])] += 1

    checked = {s: set(savedata["location_checks"][(0, s)]) for s in worlds_by_slot}
    locs = multidata["locations"]

    changed = True
    while changed:
        changed = False
        for s, w in worlds_by_slot.items():
            for loc_id, reqs in w.locations.items():
                if loc_id in checked[s]:
                    continue
                if all(state[s][req] > 0 for req in reqs):
                    checked[s].add(loc_id)
                    item_id, target_slot, _flags = locs[s][loc_id]
                    state[target_slot][item_id] += 1
                    changed = True

    for s, w in worlds_by_slot.items():
        for goal_item in w.goal_items:
            assert state[s][goal_item] > 0, f"Player {w.name} cannot reach goal item {goal_item}"


def test_load_yamls_and_diff_roster(tmp_path: Path) -> None:
    players = tmp_path / "Players"
    players.mkdir()
    (players / "alice.yaml").write_text("name: Alice\ngame: Hollow Knight\n", encoding="utf-8")
    (players / "bob.yaml").write_text("name: Bob\ngame: Factorio\n", encoding="utf-8")
    (players / "dave.yaml").write_text(
        "name: Dave\ngame:\n  Terraria: 10\n  Minecraft: 1\n", encoding="utf-8"
    )

    specs = load_player_yamls(players)
    assert [(s.name, s.game) for s in specs] == [
        ("Alice", "Hollow Knight"),
        ("Bob", "Factorio"),
        ("Dave", "Terraria"),
    ]

    old_md = {
        "slot_info": {
            1: FallbackNetworkSlot("Alice", "Hollow Knight"),
            2: FallbackNetworkSlot("Bob", "Stardew Valley"),  # swapped game!
            3: FallbackNetworkSlot("Charlie", "Celeste"),  # departing!
        }
    }
    diff = diff_roster(old_md, specs)
    assert [s.name for s in diff.continuing] == ["Alice"]
    assert [s.name for s in diff.swapped] == ["Bob"]
    assert [s.name for s in diff.joining] == ["Dave"]
    assert diff.departing == [(3, "Charlie", "Celeste")]


def test_balance_pool_padding_trimming_and_overflow() -> None:
    filler = lambda slot: BalanceItem(item_id=999, player=slot, flags=FLAG_FILLER, name="Junk")

    # 1. Surplus open locations -> pads evenly across active slots
    base = [BalanceItem(1, 1, FLAG_PROGRESSION), BalanceItem(2, 2, FLAG_PROGRESSION)]
    res_pad = balance_pool(base, open_location_count=5, active_slots=[1, 2], filler_factory=filler)
    assert len(res_pad.items) == 5
    assert res_pad.filler_added == 3
    assert res_pad.overflow_granted == []

    # 2. Surplus items -> trims filler first, then traps, then useful, preserving progression
    mixed = [
        BalanceItem(10, 1, FLAG_PROGRESSION),
        BalanceItem(11, 2, FLAG_PROGRESSION),
        BalanceItem(20, 1, FLAG_USEFUL),
        BalanceItem(30, 1, FLAG_TRAP),
        BalanceItem(40, 1, FLAG_FILLER),
        BalanceItem(41, 2, FLAG_FILLER),
    ]
    res_trim = balance_pool(mixed, open_location_count=3, active_slots=[1, 2], filler_factory=filler)
    assert len(res_trim.items) == 3
    assert res_trim.filler_trimmed == 2
    assert res_trim.traps_trimmed == 1
    assert res_trim.useful_trimmed == 0
    assert res_trim.overflow_granted == []
    assert {it.item_id for it in res_trim.items} == {10, 11, 20}

    # 3. Extreme overflow -> only progression left; excess moves to overflow_granted instead of deleted
    only_prog = [
        BalanceItem(100, 1, FLAG_PROGRESSION),
        BalanceItem(101, 1, FLAG_PROGRESSION),
        BalanceItem(102, 2, FLAG_PROGRESSION),
    ]
    res_ov = balance_pool(only_prog, open_location_count=1, active_slots=[1, 2], filler_factory=filler)
    assert len(res_ov.items) == 1
    assert len(res_ov.overflow_granted) == 2


def test_cog_swap_leave_and_join_preserves_progress_and_beatability() -> None:
    # Original 2-player multiworld: Alice + Bob.
    # Alice's progression chain: Key1 (1001) -> unlocks Loc 3 -> needs Key2 (1002) for Goal.
    # Bob had Alice's Key2 (1002) sitting in Bob's UNCHECKED location 202 when Bob leaves!
    alice_world = AbstractWorld(
        name="Alice",
        game="Hollow Knight",
        locations={
            101: set(),
            102: set(),
            103: {1001},
            104: {1001},
            105: {1001, 1002},
        },
        items=[
            (1001, FLAG_PROGRESSION),
            (1002, FLAG_PROGRESSION),
            (1010, FLAG_USEFUL),
            (1099, FLAG_FILLER),
            (1099, FLAG_FILLER),
        ],
        filler_item_id=1099,
        goal_items={1001, 1002},
        slot_data={"spawn": "Crossroads", "shade_skip": False},
    )

    old_md = {
        "seed_name": "KEEP_THIS_SEED_42",
        "slot_info": {
            1: FallbackNetworkSlot("Alice", "Hollow Knight"),
            2: FallbackNetworkSlot("Bob", "Stardew Valley"),
        },
        "connect_names": {"Alice": (0, 1), "Bob": (0, 2)},
        "locations": {
            1: {
                101: (2001, 2, FLAG_PROGRESSION),  # Alice already checked this -> sent item to Bob
                102: (1010, 1, FLAG_USEFUL),       # Alice already checked this -> got useful
                103: (2099, 2, FLAG_FILLER),
                104: (1099, 1, FLAG_FILLER),
                105: (2002, 2, FLAG_PROGRESSION),
            },
            2: {
                201: (1001, 1, FLAG_PROGRESSION),  # Bob already checked this -> sent Key1 to Alice!
                202: (1002, 1, FLAG_PROGRESSION),  # UNCHECKED by Bob! Alice still needs Key2!
                203: (1099, 1, FLAG_FILLER),
            },
        },
        "slot_data": {1: {"spawn": "Crossroads", "shade_skip": False}, 2: {"farm": 0}},
        "precollected_items": {1: [], 2: []},
    }

    old_save = empty_apsave(old_md)
    # Alice checked 101 & 102; received Key1 (from Bob slot 2) and Useful (from Alice slot 1).
    old_save["location_checks"][(0, 1)] = {101, 102}
    old_save["received_items"][(0, 1)] = [
        FallbackNetworkItem(1001, 201, 2, FLAG_PROGRESSION),
        FallbackNetworkItem(1010, 102, 1, FLAG_USEFUL),
    ]
    # Add one found hint (should survive) and one unfound hint (should be pruned).
    old_save["hints"][(0, 1)] = {
        FallbackHint(1, 1, 102, 1010, True),
        FallbackHint(1, 2, 202, 1002, False),
    }
    old_save["hints_used"][(0, 1)] = 2

    # Now Bob LEAVES and Dave JOINS with Factorio!
    dave_world = AbstractWorld(
        name="Dave",
        game="Factorio",
        locations={
            301: set(),
            302: set(),
            303: {3001},
            304: {3001},
        },
        items=[
            (3001, FLAG_PROGRESSION),
            (3002, FLAG_PROGRESSION),
            (3099, FLAG_FILLER),
            (3099, FLAG_FILLER),
        ],
        filler_item_id=3099,
        goal_items={3001, 3002},
        slot_data={"tech_cost": 1},
    )

    new_md, new_save, report = rebalance_abstract_worlds(
        old_multidata=old_md,
        old_save=old_save,
        active_worlds=[alice_world, dave_world],
        seed=1337,
    )

    # 1. Roster classification & metadata preserved
    assert report["continuing"] == ["Alice"]
    assert report["departing"] == ["Bob"]
    assert report["joining"] == ["Dave"]
    assert new_md["seed_name"] == "KEEP_THIS_SEED_42"
    assert new_md["slot_data"][1] == {"spawn": "Crossroads", "shade_skip": False}
    assert new_save["connect_names"] == new_md["connect_names"]

    # 2. Alice's checked locations preserved, and received_items is strictly prefix-identical
    #    with Bob's departed sender slot (2) remapped to Server (0).
    assert new_save["location_checks"][(0, 1)] == {101, 102}
    alice_recv = new_save["received_items"][(0, 1)]
    assert len(alice_recv) >= 2
    assert (alice_recv[0].item, alice_recv[0].location, alice_recv[0].player) == (1001, 201, 0)
    assert (alice_recv[1].item, alice_recv[1].location, alice_recv[1].player) == (1010, 102, 1)

    # 3. Stale unchecked hint pruned, found hint preserved
    assert len(new_save["hints"][(0, 1)]) == 1
    assert next(iter(new_save["hints"][(0, 1)])).found is True
    assert new_save["hints_used"][(0, 1)] == 2

    # 4. Alice's missing Key2 (1002) MUST now live in an UNCHECKED location of Alice or Dave
    unchecked_items = []
    for slot, locs in new_md["locations"].items():
        for loc_id, (item_id, target, _flags) in locs.items():
            if loc_id not in new_save["location_checks"][(0, slot)]:
                unchecked_items.append((target, item_id))
    assert (1, 1002) in unchecked_items

    # 5. Full independent sphere sweep proves both Alice and Dave can beat their games!
    _verify_beatable(new_md, new_save, {1: alice_world, 2: dave_world})


def test_cog_swap_game_swap_and_extreme_overflow() -> None:
    # Alice already checked 3 of 4 locations (only 1 open location left),
    # has received 0 of her 2 progression items (both were in Bob's world), and Bob leaves!
    # Now Alice is solo with 1 open location and 2 remaining progression items -> 1 must overflow-grant!
    alice_world = AbstractWorld(
        name="Alice",
        game="SoloTest",
        locations={1: set(), 2: set(), 3: set(), 4: {10}},
        items=[
            (10, FLAG_PROGRESSION),
            (11, FLAG_PROGRESSION),
            (99, FLAG_FILLER),
            (99, FLAG_FILLER),
        ],
        filler_item_id=99,
        goal_items={10, 11},
    )
    old_md = {
        "seed_name": "OV_SEED",
        "slot_info": {
            1: FallbackNetworkSlot("Alice", "SoloTest"),
            2: FallbackNetworkSlot("Bob", "OtherGame"),
        },
        "connect_names": {"Alice": (0, 1), "Bob": (0, 2)},
        "locations": {
            1: {1: (99, 2, 0), 2: (99, 2, 0), 3: (99, 2, 0), 4: (99, 1, 0)},
            2: {1: (10, 1, 1), 2: (11, 1, 1)},
        },
        "slot_data": {1: {}, 2: {}},
        "precollected_items": {1: [], 2: []},
    }
    old_save = empty_apsave(old_md)
    old_save["location_checks"][(0, 1)] = {1, 2, 3}
    old_save["received_items"][(0, 1)] = [FallbackNetworkItem(99, 999, 2, 0)]

    new_md, new_save, report = rebalance_abstract_worlds(
        old_multidata=old_md,
        old_save=old_save,
        active_worlds=[alice_world],
        seed=7,
    )
    assert report["overflow_granted"] == 1
    assert report["filler_trimmed"] == 1  # 1 of 2 fillers was already received; 1 remaining trimmed
    # Prefix item stays at index 0; unblocking key (10) appended at index 1 with sender 0
    assert new_save["received_items"][(0, 1)][0].item == 99
    assert new_save["received_items"][(0, 1)][0].player == 0
    assert new_save["received_items"][(0, 1)][1].item == 10
    assert new_save["received_items"][(0, 1)][1].player == 0
    _verify_beatable(new_md, new_save, {1: alice_world})


def test_cog_swap_unblocks_sphere_zero_when_departed_held_only_key() -> None:
    # Alice checked ALL her Sphere-0 locations (1, 2); her remaining 3 locations (3, 4, 5)
    # all require Key1 (10), which was sitting in departing Bob's world!
    # Even though cardinality is NOT overflowing (3 open locs >= 2 prog items),
    # /cog-swap must promote Key1 to immediate grant so Alice isn't softlocked!
    alice_world = AbstractWorld(
        name="Alice",
        game="GatedGame",
        locations={1: set(), 2: set(), 3: {10}, 4: {10}, 5: {10, 11}},
        items=[
            (10, FLAG_PROGRESSION),
            (11, FLAG_PROGRESSION),
            (99, FLAG_FILLER),
            (99, FLAG_FILLER),
            (99, FLAG_FILLER),
        ],
        filler_item_id=99,
        goal_items={10, 11},
    )
    old_md = {
        "seed_name": "SPHERE0_SEED",
        "slot_info": {
            1: FallbackNetworkSlot("Alice", "GatedGame"),
            2: FallbackNetworkSlot("Bob", "OtherGame"),
        },
        "connect_names": {"Alice": (0, 1), "Bob": (0, 2)},
        "locations": {
            1: {1: (99, 2, 0), 2: (99, 2, 0), 3: (99, 1, 0), 4: (99, 1, 0), 5: (99, 1, 0)},
            2: {1: (10, 1, 1), 2: (11, 1, 1)},
        },
        "slot_data": {1: {}, 2: {}},
        "precollected_items": {1: [], 2: []},
    }
    old_save = empty_apsave(old_md)
    old_save["location_checks"][(0, 1)] = {1, 2}
    old_save["received_items"][(0, 1)] = []

    new_md, new_save, report = rebalance_abstract_worlds(
        old_multidata=old_md,
        old_save=old_save,
        active_worlds=[alice_world],
        seed=99,
    )
    assert report["overflow_granted"] == 1
    assert any("unblock Sphere-0" in w for w in report["warnings"])
    assert new_save["received_items"][(0, 1)][0].item == 10
    _verify_beatable(new_md, new_save, {1: alice_world})



def test_slot_file_key_matches_archipelago_output_names() -> None:
    from acs_engine.rebalance import _slot_file_key

    # Archipelago writes "John Mon" as AP_<seed>_P1_John_Mon.<ext>
    assert _slot_file_key("John Mon") == _slot_file_key("John_Mon")
    assert _slot_file_key("Who? Me") == _slot_file_key("Who_Me")
    assert _slot_file_key("Alice") != _slot_file_key("Bob")
