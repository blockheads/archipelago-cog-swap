"""Core /cog-swap rebalancing algorithm, cardinality balancing, and .apsave migration.

Supports:
1. Full Archipelago / MultiworldGG native MultiWorld re-solving when `ap_root` provides Archipelago.
2. Deterministic, logic-aware pure-Python rebalance primitives (`balance_pool`, `migrate_apsave`,
   `rebalance_abstract_worlds`) used both internally and for thorough verification.
"""

from __future__ import annotations

import copy
import random
import shutil
import subprocess
import sys
import tempfile
import time
import zipfile
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

import yaml

from .ap_loader import ArchipelagoEnv, make_network_item, make_network_slot
from .state import (
    backup_session_files,
    empty_apsave,
    extract_slot_info,
    load_apsave,
    load_meta,
    load_multidata,
    save_apsave,
    save_meta,
    save_multidata,
)

# Standard Archipelago item classification bitmask (matches BaseClasses.ItemClassification).
FLAG_FILLER = 0b0000
FLAG_PROGRESSION = 0b0001
FLAG_USEFUL = 0b0010
FLAG_TRAP = 0b0100


@dataclass
class PlayerYamlSpec:
    name: str
    game: str
    yaml_path: Path
    raw_doc: dict[str, Any]


@dataclass
class RosterDiff:
    continuing: list[PlayerYamlSpec] = field(default_factory=list)
    swapped: list[PlayerYamlSpec] = field(default_factory=list)
    joining: list[PlayerYamlSpec] = field(default_factory=list)
    departing: list[tuple[int, str, str]] = field(default_factory=list)  # (old_slot, name, game)

    @property
    def active(self) -> list[PlayerYamlSpec]:
        return self.continuing + self.swapped + self.joining


@dataclass
class BalanceItem:
    """Lightweight representation of an unplaced item during cardinality balancing."""

    item_id: int
    player: int  # receiving slot (new slot id)
    flags: int
    name: str = ""
    native_obj: Any = None  # optional BaseClasses.Item when running inside Archipelago


@dataclass
class BalanceOutcome:
    items: list[BalanceItem]
    filler_added: int = 0
    filler_trimmed: int = 0
    traps_trimmed: int = 0
    useful_trimmed: int = 0
    overflow_granted: list[BalanceItem] = field(default_factory=list)


def _extract_game_name(doc: dict[str, Any]) -> str:
    game = doc.get("game")
    if isinstance(game, str):
        return game.strip()
    if isinstance(game, dict) and game:
        # Weighted YAML game choice: pick highest-weight entry deterministically.
        chosen = max(game.items(), key=lambda kv: (float(kv[1]), str(kv[0])))[0]
        return str(chosen).strip()
    raise ValueError("Player YAML is missing a valid 'game' field.")


def load_player_yamls(players_dir: Path) -> list[PlayerYamlSpec]:
    """Loads all active `*.yaml`/`*.yml` specs in `players_dir` (ignoring underscore-prefixed dirs)."""
    specs: list[PlayerYamlSpec] = []
    if not players_dir.is_dir():
        return specs

    seen_names: set[str] = set()
    files = sorted(
        p
        for p in players_dir.iterdir()
        if p.is_file() and p.suffix.lower() in (".yaml", ".yml") and not p.name.startswith(".")
    )
    for path in files:
        raw_text = path.read_text(encoding="utf-8")
        for doc in yaml.safe_load_all(raw_text):
            if not isinstance(doc, dict):
                continue
            name = str(doc.get("name", "")).strip()
            if not name:
                raise ValueError(f"YAML {path.name} is missing a 'name' field.")
            if name in seen_names:
                raise ValueError(f"Duplicate player name '{name}' in {players_dir}.")
            seen_names.add(name)
            game = _extract_game_name(doc)
            specs.append(PlayerYamlSpec(name=name, game=game, yaml_path=path, raw_doc=doc))
    return specs


def diff_roster(
    old_multidata: dict[str, Any],
    staged_yamls: list[PlayerYamlSpec],
) -> RosterDiff:
    """Classifies players into continuing, game-swapped, joining, and departing."""
    old_slots = extract_slot_info(old_multidata)
    old_by_name: dict[str, tuple[int, str]] = {
        name: (slot, game) for slot, (name, game) in old_slots.items()
    }
    new_by_name: dict[str, PlayerYamlSpec] = {s.name: s for s in staged_yamls}

    diff = RosterDiff()
    for spec in staged_yamls:
        if spec.name in old_by_name:
            _old_slot, old_game = old_by_name[spec.name]
            if old_game == spec.game:
                diff.continuing.append(spec)
            else:
                diff.swapped.append(spec)
        else:
            diff.joining.append(spec)

    for old_slot in sorted(old_slots.keys()):
        name, game = old_slots[old_slot]
        if name not in new_by_name:
            diff.departing.append((old_slot, name, game))

    return diff


def balance_pool(
    remaining_items: list[BalanceItem],
    open_location_count: int,
    active_slots: list[int],
    filler_factory: Callable[[int], BalanceItem],
    rng: random.Random | None = None,
    overflow_score: Callable[[BalanceItem], int] | None = None,
) -> BalanceOutcome:
    """Guarantees `len(items) == open_location_count` without breaking progression.

    - If open_location_count > len(items): pads evenly with filler items across active_slots.
    - If open_location_count < len(items): trims lowest-priority items first:
        1. Pure filler (flags == 0)
        2. Traps (FLAG_TRAP and not progression)
        3. Useful (FLAG_USEFUL and not progression)
        4. Overflow progression -> moved to `overflow_granted` (immediately received on reconnect)
    """
    if open_location_count < 0:
        raise ValueError("open_location_count cannot be negative")
    if not active_slots:
        raise ValueError("Cannot rebalance with zero active players")

    rng = rng or random.Random(0)
    items = list(remaining_items)
    outcome = BalanceOutcome(items=items)

    delta = open_location_count - len(items)
    if delta > 0:
        for i in range(delta):
            slot = active_slots[i % len(active_slots)]
            items.append(filler_factory(slot))
            outcome.filler_added += 1
        return outcome

    if delta == 0:
        return outcome

    to_remove = -delta

    def _trim_matching(predicate: Callable[[BalanceItem], bool]) -> int:
        nonlocal to_remove
        if to_remove <= 0:
            return 0
        # Group matching indices by player so we trim fairly round-robin from players with surplus.
        by_player: dict[int, list[int]] = {}
        for idx, it in enumerate(items):
            if predicate(it):
                by_player.setdefault(it.player, []).append(idx)
        for idxs in by_player.values():
            rng.shuffle(idxs)

        remove_indices: set[int] = set()
        # Sort players by descending count of matching items each round for fair trimming.
        while to_remove > 0:
            candidates = [p for p, idxs in by_player.items() if idxs]
            if not candidates:
                break
            candidates.sort(key=lambda p: (-len(by_player[p]), p))
            for p in candidates:
                if to_remove <= 0:
                    break
                remove_indices.add(by_player[p].pop())
                to_remove -= 1

        if remove_indices:
            items[:] = [it for i, it in enumerate(items) if i not in remove_indices]
        return len(remove_indices)

    # Priority 1: Pure filler (neither progression nor useful nor trap)
    outcome.filler_trimmed = _trim_matching(
        lambda it: (it.flags & (FLAG_PROGRESSION | FLAG_USEFUL | FLAG_TRAP)) == 0
    )
    # Priority 2: Traps (non-progression)
    outcome.traps_trimmed = _trim_matching(
        lambda it: (it.flags & FLAG_PROGRESSION) == 0 and (it.flags & FLAG_TRAP) != 0
    )
    # Priority 3: Useful (non-progression)
    outcome.useful_trimmed = _trim_matching(
        lambda it: (it.flags & FLAG_PROGRESSION) == 0 and (it.flags & FLAG_USEFUL) != 0
    )

    # Priority 4: Progression overflow -> preferentially grant items that unlock gated open
    # locations (when `overflow_score` is provided), minimizing extra Sphere-0 grants.
    if to_remove > 0:
        rng.shuffle(items)
        if overflow_score is not None:
            items.sort(key=lambda it: overflow_score(it))
        overflow = items[-to_remove:]
        del items[-to_remove:]
        outcome.overflow_granted.extend(overflow)

    assert len(items) == open_location_count
    return outcome


def migrate_apsave(
    old_save: dict[str, Any],
    new_multidata: dict[str, Any],
    old_slot_to_new: dict[int, int],
    continuing_new_slots: set[int],
    overflow_granted: list[BalanceItem],
    env: ArchipelagoEnv | None = None,
) -> dict[str, Any]:
    """Migrates `.apsave` state while keeping `received_items` strictly prefix-identical.

    - Continuing players retain every checked location and every previously received item at
      the exact same list index (sender slots remapped; departed senders become slot 0 = Server).
    - Overflow progression items (if any) are appended after the preserved prefix so clients
      pick them up immediately on reconnect.
    - Stale hints for unchecked locations are pruned; already-found hints are preserved.
    - `connect_names` is synced to `new_multidata['connect_names']`.
    """
    new_save = empty_apsave(new_multidata)
    new_save["version"] = old_save.get("version", new_save["version"])
    new_save["race_mode"] = old_save.get("race_mode", 0)
    new_save["video"] = old_save.get("video", False)

    new_to_old = {new_s: old_s for old_s, new_s in old_slot_to_new.items()}

    old_checks = old_save.get("location_checks", {})
    old_received = old_save.get("received_items", {})
    old_hints_used = old_save.get("hints_used", {})
    old_hints = old_save.get("hints", {})
    old_game_state = old_save.get("client_game_state", {})
    old_aliases = old_save.get("name_aliases", {})

    # Detect whether old_save uses modern 3-tuple `(team, slot, remote_own)` received_items keys.
    uses_3tuple_recv = any(isinstance(k, tuple) and len(k) == 3 for k in old_received)

    def _remap_items(items: list[Any]) -> list[Any]:
        out = []
        for net_item in items:
            item_id = int(net_item[0])
            loc_id = int(net_item[1])
            orig_sender = int(net_item[2])
            flags = int(net_item[3]) if len(net_item) > 3 else 0
            new_sender = old_slot_to_new.get(orig_sender, 0) if orig_sender > 0 else 0
            out.append(make_network_item(env, item_id, loc_id, new_sender, flags))
        return out

    for new_slot in sorted(continuing_new_slots):
        old_slot = new_to_old[new_slot]
        old_key = (0, old_slot)
        new_key = (0, new_slot)

        # 1. Checked locations
        new_save["location_checks"][new_key] = set(old_checks.get(old_key, set()))

        # 2. Prefix-identical received_items with remapped sender player slot (departed -> 0)
        if uses_3tuple_recv:
            for own_flag in (True, False):
                k_old = (0, old_slot, own_flag)
                if k_old in old_received:
                    new_save["received_items"][(0, new_slot, own_flag)] = _remap_items(
                        old_received[k_old]
                    )
        elif old_key in old_received:
            new_save["received_items"][new_key] = _remap_items(old_received[old_key])

        # 3. Hints used & already-found hints only (unchecked hints are invalid after rebalance)
        new_save["hints_used"][new_key] = int(old_hints_used.get(old_key, 0))
        kept_hints = set()
        for h in old_hints.get(old_key, set()):
            found = bool(getattr(h, "found", h[4] if len(h) > 4 else False))
            if not found:
                continue
            recv_p = old_slot_to_new.get(int(h[0]), 0)
            find_p = old_slot_to_new.get(int(h[1]), 0)
            if recv_p == new_slot and find_p > 0:
                kept_hints.add(h._replace(receiving_player=recv_p, finding_player=find_p)
                               if hasattr(h, "_replace") else h)
        new_save["hints"][new_key] = kept_hints

        # 4. Client state & aliases
        if old_key in old_game_state:
            new_save["client_game_state"][new_key] = old_game_state[old_key]
        if old_key in old_aliases:
            new_save["name_aliases"][new_key] = old_aliases[old_key]

    # 5. Append any overflow progression items granted during extreme cardinality compression
    for ov in overflow_granted:
        ni = make_network_item(env, ov.item_id, -2, 0, ov.flags)
        if uses_3tuple_recv:
            new_save["received_items"].setdefault((0, ov.player, True), []).append(ni)
            if (0, ov.player, False) in new_save["received_items"]:
                new_save["received_items"][(0, ov.player, False)].append(ni)
        else:
            new_save["received_items"].setdefault((0, ov.player), []).append(ni)

    # 6. Migrate stored_data (preserve global keys and remap `_read_..._<team>_<slot>` keys)
    old_stored = old_save.get("stored_data", {})
    migrated_stored: dict[str, Any] = {}
    for k, v in old_stored.items():
        if isinstance(k, str) and not k.startswith("_read_"):
            migrated_stored[k] = copy.deepcopy(v)
    new_save["stored_data"] = migrated_stored

    return new_save


# ---------------------------------------------------------------------------
# Pure-Python abstract logic world model (for deterministic verification & testing)
# ---------------------------------------------------------------------------


@dataclass
class AbstractWorld:
    """Self-contained world definition for testing and abstract logic-valid fill."""

    name: str
    game: str
    locations: dict[int, set[int]]  # location_id -> set of required item_ids for this player
    items: list[tuple[int, int]]  # list of (item_id, flags)
    filler_item_id: int
    goal_items: set[int]
    slot_data: dict[str, Any] = field(default_factory=dict)
    precollected: list[int] = field(default_factory=list)


def rebalance_abstract_worlds(
    old_multidata: dict[str, Any],
    old_save: dict[str, Any],
    active_worlds: list[AbstractWorld],
    seed: int = 42,
    env: ArchipelagoEnv | None = None,
) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    """Executes a full logic-valid `/cog-swap` over `AbstractWorld` definitions.

    Guarantees:
    - Continuing players keep all checked locations locked and received_items prefix-identical.
    - All remaining unreceived items (including items once locked inside departed worlds) are
      placed into remaining open locations with full reachability from the group's live inventory.
    - `seed_name` is preserved verbatim.
    """
    rng = random.Random(seed)
    old_slots = extract_slot_info(old_multidata)
    old_by_name = {name: (slot, game) for slot, (name, game) in old_slots.items()}
    old_checks_map = old_save.get("location_checks", {})
    old_recv_map = old_save.get("received_items", {})
    old_locs_map = old_multidata.get("locations", {})
    old_precollected_map = old_multidata.get("precollected_items", {})

    new_slot_by_name: dict[str, int] = {}
    old_slot_to_new: dict[int, int] = {}
    continuing_new_slots: set[int] = set()
    continuing_names: list[str] = []
    swapped_names: list[str] = []
    joining_names: list[str] = []

    for idx, world in enumerate(active_worlds, start=1):
        new_slot_by_name[world.name] = idx
        if world.name in old_by_name:
            old_slot, old_game = old_by_name[world.name]
            if old_game == world.game:
                old_slot_to_new[old_slot] = idx
                continuing_new_slots.add(idx)
                continuing_names.append(world.name)
            else:
                swapped_names.append(world.name)
        else:
            joining_names.append(world.name)

    departing_names = [
        name for _slot, (name, _game) in sorted(old_slots.items()) if name not in new_slot_by_name
    ]

    # Collect open locations, locked checked locations, starting inventory, and remaining items.
    world_by_slot: dict[int, AbstractWorld] = {
        idx: w for idx, w in enumerate(active_worlds, start=1)
    }
    checked_by_slot: dict[int, set[int]] = {}
    inventory: dict[int, Counter[int]] = {s: Counter() for s in world_by_slot}
    open_locations: list[tuple[int, int]] = []  # (slot, loc_id)
    remaining_items: list[BalanceItem] = []

    for new_slot, world in world_by_slot.items():
        for pre in world.precollected:
            inventory[new_slot][pre] += 1

        if new_slot in continuing_new_slots:
            old_slot = old_by_name[world.name][0]
            checked = set(old_checks_map.get((0, old_slot), set()))
            checked_by_slot[new_slot] = checked

            # Count items already received beyond precollected
            pre_counts = Counter(old_precollected_map.get(old_slot, world.precollected))
            received_counts: Counter[int] = Counter()
            for net_item in old_recv_map.get((0, old_slot), []):
                item_id = int(net_item[0])
                inventory[new_slot][item_id] += 1
                if pre_counts[item_id] > 0:
                    pre_counts[item_id] -= 1
                else:
                    received_counts[item_id] += 1

            # Subtract received items from full world pool
            for item_id, flags in world.items:
                if received_counts[item_id] > 0:
                    received_counts[item_id] -= 1
                else:
                    remaining_items.append(
                        BalanceItem(item_id=item_id, player=new_slot, flags=flags)
                    )

            for loc_id in sorted(world.locations.keys()):
                if loc_id not in checked:
                    open_locations.append((new_slot, loc_id))
        else:
            checked_by_slot[new_slot] = set()
            for item_id, flags in world.items:
                remaining_items.append(BalanceItem(item_id=item_id, player=new_slot, flags=flags))
            for loc_id in sorted(world.locations.keys()):
                open_locations.append((new_slot, loc_id))

    active_slots = sorted(world_by_slot.keys())
    filler_factory = lambda s: BalanceItem(
        item_id=world_by_slot[s].filler_item_id,
        player=s,
        flags=FLAG_FILLER,
        name="Filler",
    )

    def _is_reachable(slot: int, loc_id: int, state: dict[int, Counter[int]]) -> bool:
        req = world_by_slot[slot].locations[loc_id]
        return all(state[slot][item_id] > 0 for item_id in req)

    placed: dict[tuple[int, int], BalanceItem] | None = None
    final_balanced: BalanceOutcome | None = None
    extra_overflow: list[BalanceItem] = []
    warnings: list[str] = []

    def _unlock_score(cand: BalanceItem) -> int:
        # Count how many currently-unreachable open locations become reachable if cand is granted.
        if (cand.flags & FLAG_PROGRESSION) == 0:
            return 0
        before = sum(1 for loc in open_locations if _is_reachable(loc[0], loc[1], inventory))
        inventory[cand.player][cand.item_id] += 1
        after = sum(1 for loc in open_locations if _is_reachable(loc[0], loc[1], inventory))
        inventory[cand.player][cand.item_id] -= 1
        return after - before

    for _attempt in range(32):
        trial_balanced = balance_pool(
            remaining_items=remaining_items,
            open_location_count=len(open_locations),
            active_slots=active_slots,
            filler_factory=filler_factory,
            rng=rng,
            overflow_score=_unlock_score,
        )
        trial_state = {s: Counter(c) for s, c in inventory.items()}
        for ov in trial_balanced.overflow_granted:
            trial_state[ov.player][ov.item_id] += 1

        trial_prog = [it for it in trial_balanced.items if (it.flags & FLAG_PROGRESSION) != 0]
        trial_other = [it for it in trial_balanced.items if (it.flags & FLAG_PROGRESSION) == 0]
        rng.shuffle(trial_prog)

        trial_placed: dict[tuple[int, int], BalanceItem] = {}
        trial_extra_ov: list[BalanceItem] = []
        unfilled = list(open_locations)
        rng.shuffle(unfilled)

        # Place progression items iteratively into currently reachable open locations.
        # If no open location is reachable yet (e.g., a departed player held the only Sphere-0 key),
        # promote the minimal unblocking progression item to immediate grant and replace it with filler.
        ok = True
        while trial_prog:
            reachable = [loc for loc in unfilled if _is_reachable(loc[0], loc[1], trial_state)]
            if not reachable:
                # Try promoting a progression item that unlocks at least one open location.
                best_idx = None
                best_gain = 0
                for idx, cand in enumerate(trial_prog):
                    trial_state[cand.player][cand.item_id] += 1
                    gain = sum(
                        1 for loc in unfilled if _is_reachable(loc[0], loc[1], trial_state)
                    )
                    trial_state[cand.player][cand.item_id] -= 1
                    if gain > best_gain:
                        best_gain = gain
                        best_idx = idx
                if best_idx is None:
                    ok = False
                    break
                promoted = trial_prog.pop(best_idx)
                trial_state[promoted.player][promoted.item_id] += 1
                trial_extra_ov.append(promoted)
                trial_other.append(filler_factory(promoted.player))
                continue

            chosen_loc = rng.choice(reachable)
            item = trial_prog.pop()
            trial_placed[chosen_loc] = item
            unfilled.remove(chosen_loc)
            trial_state[item.player][item.item_id] += 1

        if not ok:
            continue

        # Place non-progression items in remaining open locations.
        rng.shuffle(trial_other)
        for loc, item in zip(unfilled, trial_other):
            trial_placed[loc] = item

        # Verify every active player's goal is reachable via full sphere sweep!
        sweep_state = {s: Counter(c) for s, c in inventory.items()}
        for ov in trial_balanced.overflow_granted + trial_extra_ov:
            sweep_state[ov.player][ov.item_id] += 1
        collected_locs: set[tuple[int, int]] = set()
        changed = True
        while changed:
            changed = False
            for loc, item in trial_placed.items():
                if loc in collected_locs:
                    continue
                if _is_reachable(loc[0], loc[1], sweep_state):
                    collected_locs.add(loc)
                    sweep_state[item.player][item.item_id] += 1
                    changed = True

        goals_ok = all(
            all(sweep_state[s][req] > 0 for req in world_by_slot[s].goal_items)
            for s in active_slots
        )
        if goals_ok:
            placed = trial_placed
            final_balanced = trial_balanced
            extra_overflow = trial_extra_ov
            break

    if placed is None or final_balanced is None:
        raise RuntimeError(
            "Could not find a logically beatable placement for the rebalanced multiworld."
        )

    all_overflow = final_balanced.overflow_granted + extra_overflow
    for ov in extra_overflow:
        warnings.append(
            f"Promoted progression item {ov.item_id} to immediate grant for "
            f"{world_by_slot[ov.player].name} to unblock Sphere-0 after departure."
        )

    # Assemble new multidata (preserving original seed_name and continuing slot_data).
    new_locations: dict[int, dict[int, tuple[int, int, int]]] = {s: {} for s in active_slots}
    # Preserve historical checked locations for continuing players.
    for new_slot in continuing_new_slots:
        old_slot = old_by_name[world_by_slot[new_slot].name][0]
        old_player_locs = old_locs_map.get(old_slot, {})
        for loc_id in checked_by_slot[new_slot]:
            if loc_id in old_player_locs:
                orig_item, orig_target, orig_flags = old_player_locs[loc_id]
                remapped_target = old_slot_to_new.get(int(orig_target), new_slot)
                new_locations[new_slot][loc_id] = (int(orig_item), remapped_target, int(orig_flags))
            else:
                new_locations[new_slot][loc_id] = (
                    world_by_slot[new_slot].filler_item_id,
                    new_slot,
                    FLAG_FILLER,
                )

    for (slot, loc_id), item in placed.items():
        new_locations[slot][loc_id] = (item.item_id, item.player, item.flags)

    new_slot_info = {
        s: make_network_slot(env, w.name, w.game) for s, w in world_by_slot.items()
    }
    new_connect_names = {w.name: (0, s) for s, w in world_by_slot.items()}
    new_slot_data = {
        s: (
            copy.deepcopy(old_multidata.get("slot_data", {}).get(old_by_name[w.name][0], w.slot_data))
            if s in continuing_new_slots
            else copy.deepcopy(w.slot_data)
        )
        for s, w in world_by_slot.items()
    }
    new_precollected = {s: list(w.precollected) for s, w in world_by_slot.items()}

    new_multidata = copy.deepcopy(old_multidata)
    new_multidata["slot_info"] = new_slot_info
    new_multidata["connect_names"] = new_connect_names
    new_multidata["locations"] = new_locations
    new_multidata["slot_data"] = new_slot_data
    new_multidata["precollected_items"] = new_precollected
    new_multidata["seed_name"] = old_multidata.get("seed_name", "ACS_SEED")

    new_save = migrate_apsave(
        old_save=old_save,
        new_multidata=new_multidata,
        old_slot_to_new=old_slot_to_new,
        continuing_new_slots=continuing_new_slots,
        overflow_granted=all_overflow,
        env=env,
    )

    report = {
        "continuing": continuing_names,
        "swapped": swapped_names,
        "joining": joining_names,
        "departing": departing_names,
        "open_locations": len(open_locations),
        "filler_added": final_balanced.filler_added + len(extra_overflow),
        "filler_trimmed": final_balanced.filler_trimmed,
        "traps_trimmed": final_balanced.traps_trimmed,
        "useful_trimmed": final_balanced.useful_trimmed,
        "overflow_granted": len(all_overflow),
        "warnings": warnings,
    }
    return new_multidata, new_save, report


# ---------------------------------------------------------------------------
# Native Archipelago MultiWorld generation & /cog-swap orchestration
# ---------------------------------------------------------------------------


def _find_generator_cmd(ap_root: Path) -> list[str] | None:
    """Returns the command that runs Archipelago's generator for `ap_root`.

    Frozen installs ship a generator binary; source checkouts run `Generate.py` with this
    interpreter (the Archipelago Python acs was started with). Both are driven the same way,
    through their stable command line, rather than Archipelago's internal Python API.
    """
    for name in (
        "MultiworldGGGenerate.exe",
        "MultiworldGGGenerate",
        "ArchipelagoGenerate.exe",
        "ArchipelagoGenerate",
    ):
        cand = ap_root / name
        if cand.is_file():
            return [str(cand)]
    script = ap_root / "Generate.py"
    if script.is_file():
        return [sys.executable, str(script)]
    return None


def _run_frozen_generator(
    ap_root: Path,
    gen_cmd: list[str],
    players_dir: Path,
    out_dir: Path,
    gen_seed: int,
) -> Path:
    """Runs a frozen Archipelago/MultiworldGG generator binary and returns the generated .zip."""
    gen_name = Path(gen_cmd[-1]).name
    out_dir.mkdir(parents=True, exist_ok=True)
    before = {p.name for p in out_dir.glob("*.zip")}
    proc = subprocess.run(
        [
            *gen_cmd,
            "--player_files_path",
            str(players_dir),
            "--outputpath",
            str(out_dir),
            "--seed",
            str(gen_seed),
        ],
        cwd=str(ap_root),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        tail = "\n".join(detail.splitlines()[-15:])
        raise RuntimeError(f"{gen_name} failed (exit {proc.returncode}):\n{tail}")
    zips = sorted(
        (p for p in out_dir.glob("*.zip") if p.name not in before),
        key=lambda p: p.stat().st_mtime,
        reverse=True,
    )
    if not zips:
        zips = sorted(out_dir.glob("*.zip"), key=lambda p: p.stat().st_mtime, reverse=True)
    if not zips:
        raise RuntimeError(f"{gen_name} completed but produced no .zip in {out_dir}.")
    return zips[0]


def _extract_patches_from_zip(zip_path: Path, patches_dir: Path) -> list[dict[str, str]]:
    """Extracts per-slot patch files (anything other than .archipelago/.txt) from AP output zip."""
    extracted: list[dict[str, str]] = []
    patches_dir.mkdir(parents=True, exist_ok=True)
    if not zipfile.is_zipfile(zip_path):
        return extracted
    with zipfile.ZipFile(zip_path, "r") as zf:
        for member in zf.namelist():
            lower = member.lower()
            if member.endswith("/") or lower.endswith(".archipelago") or lower.endswith(".txt"):
                continue
            fname = Path(member).name
            dest = patches_dir / fname
            dest.write_bytes(zf.read(member))
            extracted.append({"file": fname, "path": str(dest)})
    return extracted


def generate_initial_seed(
    ap_root: Path,
    players_dir: Path,
    out_dir: Path,
    meta_path: Path,
    seed: int | None = None,
) -> dict[str, Any]:
    """Generates an initial Archipelago seed from `players_dir` and records `session_meta.json`."""
    specs = load_player_yamls(players_dir)
    if not specs:
        raise ValueError(f"No player YAML files found in {players_dir}.")

    out_dir.mkdir(parents=True, exist_ok=True)
    gen_seed = seed if seed is not None else random.randint(1, 2**31 - 1)

    gen_cmd = _find_generator_cmd(ap_root)
    if gen_cmd is None:
        raise RuntimeError(
            f"Could not find an Archipelago generator (Generate.py or ArchipelagoGenerate) in {ap_root}. "
            "Point Archipelago folder at a MultiworldGG/Archipelago install or source checkout."
        )
    zip_path = _run_frozen_generator(ap_root, gen_cmd, players_dir, out_dir, gen_seed)
    load_env = None

    # Extract current.archipelago and patches
    version, multidata = load_multidata(zip_path, env=load_env)
    multidata_out = out_dir / "current.archipelago"
    save_out = out_dir / "current.apsave"
    save_multidata(multidata_out, multidata, version=version, env=load_env)
    save_apsave(save_out, empty_apsave(multidata), env=load_env)
    patches_dir = out_dir / "patches"
    if patches_dir.exists():
        shutil.rmtree(patches_dir)
    patches = _extract_patches_from_zip(zip_path, patches_dir)

    meta = {
        "epoch": 1,
        "seed": gen_seed,
        "seed_name": multidata.get("seed_name", str(gen_seed)),
        "players": {
            s.name: {
                "game": s.game,
                "player_seed": gen_seed,
                "yaml": s.raw_doc,
            }
            for s in specs
        },
        "history": [
            {
                "epoch": 1,
                "event": "generate",
                "players": [s.name for s in specs],
            }
        ],
    }
    save_meta(meta_path, meta)

    return {
        "epoch": 1,
        "seed_name": meta["seed_name"],
        "multidata": str(multidata_out),
        "save": str(save_out),
        "patches": patches,
        "players": [{"name": s.name, "game": s.game} for s in specs],
    }


def run_cog_swap(
    ap_root: Path,
    multidata_path: Path,
    save_path: Path | None,
    players_dir: Path,
    out_dir: Path,
    meta_path: Path,
    dry_run: bool = False,
    seed: int | None = None,
) -> dict[str, Any]:
    """Executes `/cog-swap` against a real Archipelago installation and live session files."""
    gen_cmd = _find_generator_cmd(ap_root)
    if gen_cmd is None:
        raise RuntimeError(
            f"Could not find an Archipelago generator (Generate.py or ArchipelagoGenerate) in {ap_root}. "
            "Point Archipelago folder at a MultiworldGG/Archipelago install or source checkout."
        )
    return _run_cog_swap_frozen(
        ap_root=ap_root,
        gen_cmd=gen_cmd,
        multidata_path=multidata_path,
        save_path=save_path,
        players_dir=players_dir,
        out_dir=out_dir,
        meta_path=meta_path,
        dry_run=dry_run,
        seed=seed,
    )


def _run_cog_swap_frozen(
    ap_root: Path,
    gen_cmd: list[str],
    multidata_path: Path,
    save_path: Path | None,
    players_dir: Path,
    out_dir: Path,
    meta_path: Path,
    dry_run: bool = False,
    seed: int | None = None,
) -> dict[str, Any]:
    """Executes `/cog-swap` using a frozen Archipelago/MultiworldGG generator binary."""
    version, old_multidata = load_multidata(multidata_path, env=None)
    old_save = load_apsave(save_path, old_multidata, env=None)
    meta = load_meta(meta_path)
    staged_yamls = load_player_yamls(players_dir)
    if not staged_yamls:
        raise ValueError(f"No player YAML files found in {players_dir}; cannot cog-swap to 0 players.")

    diff = diff_roster(old_multidata, staged_yamls)
    old_slots = extract_slot_info(old_multidata)
    old_by_name = {name: (slot, game) for slot, (name, game) in old_slots.items()}
    old_checks_map = old_save.get("location_checks", {})
    old_recv_map = old_save.get("received_items", {})
    old_locs_map = old_multidata.get("locations", {})
    old_slot_data_map = old_multidata.get("slot_data", {})

    fill_seed = seed if seed is not None else random.randint(1, 2**31 - 1)
    rng = random.Random(fill_seed)

    with tempfile.TemporaryDirectory(prefix="acs-frozen-swap-") as tmp:
        tmp_dir = Path(tmp)
        zip_path = _run_frozen_generator(ap_root, gen_cmd, players_dir, tmp_dir, fill_seed)
        new_version, fresh_md = load_multidata(zip_path, env=None)

        new_slots = extract_slot_info(fresh_md)
        old_slot_to_new: dict[int, int] = {}
        continuing_new_slots: set[int] = set()
        for new_slot, (pname, pgame) in new_slots.items():
            if pname in old_by_name and old_by_name[pname][1] == pgame:
                old_slot_to_new[old_by_name[pname][0]] = new_slot
                continuing_new_slots.add(new_slot)

        # Preserve continuing players' checked locations & already-received item counts
        checked_by_new: dict[int, set[int]] = {}
        received_counts: dict[int, Counter[int]] = {}
        for old_slot, new_slot in old_slot_to_new.items():
            checked_by_new[new_slot] = set(old_checks_map.get((0, old_slot), set()))
            counts: Counter[int] = Counter()
            recv_list = (
                old_recv_map.get((0, old_slot, True))
                if (0, old_slot, True) in old_recv_map
                else old_recv_map.get((0, old_slot), [])
            )
            for ni in recv_list or []:
                counts[int(ni[0])] += 1
            received_counts[new_slot] = counts

        # Build open locations list (ordered by fresh_md spheres so early spheres stay accessible)
        fresh_locs = fresh_md.get("locations", {})
        sphere_order: dict[tuple[int, int], int] = {}
        for idx, sphere in enumerate(fresh_md.get("spheres", [])):
            if isinstance(sphere, dict):
                for s_slot, loc_ids in sphere.items():
                    for lid in loc_ids:
                        sphere_order.setdefault((int(s_slot), int(lid)), idx)

        open_locations: list[tuple[int, int]] = []
        raw_pool: list[BalanceItem] = []
        filler_templates: dict[int, list[BalanceItem]] = {s: [] for s in new_slots}

        for loc_slot, loc_map in fresh_locs.items():
            loc_slot_i = int(loc_slot)
            for loc_id, (item_id, dest_slot, flags) in loc_map.items():
                loc_id_i = int(loc_id)
                item_id_i = int(item_id)
                dest_i = int(dest_slot)
                flags_i = int(flags)
                ai = BalanceItem(
                    item_id=item_id_i,
                    name=f"item_{item_id_i}",
                    player=dest_i,
                    flags=flags_i,
                )
                if flags_i == FLAG_FILLER:
                    filler_templates.setdefault(dest_i, []).append(ai)

                # Keep item in remaining pool unless the destination continuing player already has it
                if dest_i in received_counts and received_counts[dest_i][item_id_i] > 0:
                    received_counts[dest_i][item_id_i] -= 1
                else:
                    raw_pool.append(ai)

                if loc_slot_i not in continuing_new_slots or loc_id_i not in checked_by_new.get(
                    loc_slot_i, set()
                ):
                    open_locations.append((loc_slot_i, loc_id_i))

        def _make_filler(slot: int) -> BalanceItem:
            cands = filler_templates.get(slot)
            if cands:
                return copy.copy(rng.choice(cands))
            return BalanceItem(item_id=0, name="Nothing", player=slot, flags=FLAG_FILLER)

        balanced = balance_pool(
            raw_pool,
            len(open_locations),
            sorted(new_slots.keys()),
            _make_filler,
            rng=rng,
        )
        warnings: list[str] = []
        if balanced.overflow_granted:
            warnings.append(
                f"{len(balanced.overflow_granted)} progression/useful items overflowed open checks "
                "and were granted directly into players' starting inventories."
            )

        seed_name = old_multidata.get("seed_name", fresh_md.get("seed_name", str(fill_seed)))
        report: dict[str, Any] = {
            "dry_run": dry_run,
            "epoch": int(meta.get("epoch", 1)) + (0 if dry_run else 1),
            "seed_name": seed_name,
            "continuing": [s.name for s in diff.continuing],
            "swapped": [s.name for s in diff.swapped],
            "joining": [s.name for s in diff.joining],
            "departing": [name for _slot, name, _game in diff.departing],
            "open_locations": len(open_locations),
            "filler_added": balanced.filler_added,
            "filler_trimmed": balanced.filler_trimmed,
            "traps_trimmed": balanced.traps_trimmed,
            "useful_trimmed": balanced.useful_trimmed,
            "overflow_granted": len(balanced.overflow_granted),
            "warnings": warnings,
        }
        if dry_run:
            return report

        # Place progression items toward earlier spheres and shuffle within priority tiers
        open_locations.sort(key=lambda pair: (sphere_order.get(pair, 999999), rng.random()))
        prog_items = [it for it in balanced.items if it.flags & FLAG_PROGRESSION]
        useful_items = [
            it
            for it in balanced.items
            if (it.flags & FLAG_USEFUL) and not (it.flags & FLAG_PROGRESSION)
        ]
        other_items = [
            it
            for it in balanced.items
            if not (it.flags & FLAG_PROGRESSION) and not (it.flags & FLAG_USEFUL)
        ]
        rng.shuffle(prog_items)
        rng.shuffle(useful_items)
        rng.shuffle(other_items)
        ordered_items = prog_items + useful_items + other_items

        new_locations: dict[int, dict[int, tuple[int, int, int]]] = {
            int(s): {} for s in new_slots
        }
        # Preserve already-checked locations for continuing players
        for old_slot, new_slot in old_slot_to_new.items():
            for loc_id in checked_by_new.get(new_slot, set()):
                orig = old_locs_map.get(old_slot, {}).get(loc_id)
                if orig is not None:
                    remapped_target = old_slot_to_new.get(int(orig[1]), new_slot)
                    new_locations[new_slot][int(loc_id)] = (
                        int(orig[0]),
                        remapped_target,
                        int(orig[2]),
                    )
        # Fill all open locations with balanced remaining items
        for (loc_slot, loc_id), item in zip(open_locations, ordered_items):
            new_locations[loc_slot][loc_id] = (int(item.item_id), int(item.player), int(item.flags))

        new_multidata = copy.deepcopy(fresh_md)
        new_multidata["seed_name"] = seed_name
        new_multidata["locations"] = new_locations

        # Preserve continuing players' slot_data so already-generated worlds stay valid
        new_slot_data = dict(new_multidata.get("slot_data", {}))
        for old_slot, new_slot in old_slot_to_new.items():
            if old_slot in old_slot_data_map:
                new_slot_data[new_slot] = copy.deepcopy(old_slot_data_map[old_slot])
        new_multidata["slot_data"] = new_slot_data

        # Add any overflow items to precollected_items + save overflow grant
        precollected = {
            int(s): list(new_multidata.get("precollected_items", {}).get(s, []))
            for s in new_slots
        }
        for ov in balanced.overflow_granted:
            precollected.setdefault(int(ov.player), []).append(int(ov.item_id))
        new_multidata["precollected_items"] = precollected

        out_dir.mkdir(parents=True, exist_ok=True)
        backup_dir = out_dir / "backups" / f"epoch_{meta.get('epoch', 1)}"
        backup_session_files(backup_dir, multidata_path, save_path, meta_path)

        new_save = migrate_apsave(
            old_save=old_save,
            new_multidata=new_multidata,
            old_slot_to_new=old_slot_to_new,
            continuing_new_slots=continuing_new_slots,
            overflow_granted=balanced.overflow_granted,
            env=None,
        )

        multidata_out = out_dir / "current.archipelago"
        save_out = out_dir / "current.apsave"
        save_multidata(multidata_out, new_multidata, version=new_version or version, env=None)
        save_apsave(save_out, new_save, env=None)

        # Keep existing patches for continuing players; extract fresh patches for joining/swapped
        patches_dir = out_dir / "patches"
        continuing_names = {s.name.casefold() for s in diff.continuing}
        existing_continuing: dict[str, bytes] = {}
        if patches_dir.is_dir():
            for p in patches_dir.iterdir():
                if p.is_file():
                    parts = p.stem.split("_", 3)
                    if len(parts) == 4 and parts[0] == "AP" and parts[3].casefold() in continuing_names:
                        existing_continuing[p.name] = p.read_bytes()
            shutil.rmtree(patches_dir)
        patches_dir.mkdir(parents=True, exist_ok=True)
        _extract_patches_from_zip(zip_path, patches_dir)
        # Restore continuing players' original patches (removing their newly generated duplicates)
        if existing_continuing:
            for p in list(patches_dir.iterdir()):
                parts = p.stem.split("_", 3)
                if len(parts) == 4 and parts[0] == "AP" and parts[3].casefold() in continuing_names:
                    p.unlink()
            for fname, data in existing_continuing.items():
                (patches_dir / fname).write_bytes(data)

        new_epoch = int(meta.get("epoch", 1)) + 1
        meta["epoch"] = new_epoch
        meta["seed_name"] = seed_name
        players_meta = meta.setdefault("players", {})
        for spec in diff.active:
            if spec.name not in players_meta or players_meta[spec.name].get("game") != spec.game:
                players_meta[spec.name] = {
                    "game": spec.game,
                    "player_seed": fill_seed,
                    "yaml": spec.raw_doc,
                }
        meta.setdefault("history", []).append(
            {
                "epoch": new_epoch,
                "event": "cog-swap",
                "continuing": report["continuing"],
                "swapped": report["swapped"],
                "joining": report["joining"],
                "departing": report["departing"],
            }
        )
        save_meta(meta_path, meta)

        report["multidata"] = str(multidata_out)
        report["save"] = str(save_out)
        report["backup_dir"] = str(backup_dir)
        return report


# ---------------------------------------------------------------------------
# Importing a multiworld generated outside acs
# ---------------------------------------------------------------------------


def _find_player_yaml(name: str, game: str, search_dirs: list[Path]) -> dict[str, Any] | None:
    """Finds the YAML document whose name and game match an existing slot."""
    for d in search_dirs:
        if not d.is_dir():
            continue
        for path in sorted(d.iterdir()):
            if not (path.is_file() and path.suffix.lower() in (".yaml", ".yml")):
                continue
            try:
                docs = [doc for doc in yaml.safe_load_all(path.read_text(encoding="utf-8"))]
            except (yaml.YAMLError, UnicodeDecodeError):
                continue
            for doc in docs:
                if not isinstance(doc, dict) or str(doc.get("name", "")).strip() != name:
                    continue
                try:
                    if _extract_game_name(doc) == game:
                        return doc
                except ValueError:
                    continue
    return None


def import_existing_game(
    game_path: Path,
    save_path: Path | None,
    yaml_dirs: list[Path],
    players_dir: Path,
    out_dir: Path,
    meta_path: Path,
) -> dict[str, Any]:
    """Copies a multiworld generated outside acs (AP_*.zip or .archipelago, plus its .apsave)
    into the session so it can be hosted and cog-swapped. The originals are only read.

    Every player slot needs its original YAML (same name and game) so later cog-swaps can
    regenerate that player's world; they are looked up in `players_dir` and `yaml_dirs`.
    """
    game_path = game_path.resolve()
    if not game_path.is_file():
        raise ValueError(f"Game file not found: {game_path}")
    if save_path is None:
        sibling = game_path.with_suffix(".apsave")
        save_path = sibling if sibling.is_file() else None
    elif not save_path.is_file():
        raise ValueError(f"Save file not found: {save_path}")

    version, multidata = load_multidata(game_path, env=None)
    old_save = load_apsave(save_path, multidata, env=None)
    if save_path is not None and old_save.get("seed_name") not in (None, multidata.get("seed_name")):
        raise ValueError(
            f"{save_path.name} belongs to seed {old_save.get('seed_name')}, "
            f"not {multidata.get('seed_name')}."
        )

    slot_info = multidata.get("slot_info", {})
    slots = {
        sid: ng
        for sid, ng in extract_slot_info(multidata).items()
        if int(getattr(slot_info.get(sid), "type", 1)) == 1
    }
    search = [players_dir, *yaml_dirs]
    found: dict[str, dict[str, Any]] = {}
    missing: list[str] = []
    for _sid, (name, game) in sorted(slots.items()):
        doc = _find_player_yaml(name, game, search)
        if doc is None:
            missing.append(f"{name} ({game})")
        else:
            found[name] = doc
    if missing:
        raise ValueError(
            "This game was generated without acs, so it needs each player's original .yaml "
            "(same name and game) to cog-swap later. Missing: "
            + ", ".join(missing)
            + ". Drop those .yaml files onto the window (or put them next to the game file), "
            "then import again."
        )

    out_dir.mkdir(parents=True, exist_ok=True)
    multidata_out = out_dir / "current.archipelago"
    save_out = out_dir / "current.apsave"
    if multidata_out.is_file():
        stamp = time.strftime("%Y%m%d-%H%M%S")
        backup_session_files(out_dir / "backups" / f"pre_import_{stamp}", multidata_out, save_out, meta_path)

    # Stage YAMLs for players not already in Players/ (never overwriting a staged one).
    players_dir.mkdir(parents=True, exist_ok=True)
    staged = {s.name for s in load_player_yamls(players_dir)}
    for name, doc in found.items():
        if name in staged:
            continue
        safe = "".join(c if c.isalnum() or c in "-_" else "_" for c in name)
        dest = players_dir / f"{safe}.yaml"
        n = 1
        while dest.exists():
            n += 1
            dest = players_dir / f"{safe}_{n}.yaml"
        dest.write_text(yaml.safe_dump(doc, sort_keys=False, allow_unicode=True), encoding="utf-8")

    # Write the multidata unchanged (same bytes) and the save, if any.
    if zipfile.is_zipfile(game_path):
        with zipfile.ZipFile(game_path, "r") as zf:
            member = next(n for n in zf.namelist() if n.endswith(".archipelago"))
            multidata_out.write_bytes(zf.read(member))
    else:
        shutil.copyfile(game_path, multidata_out)
    if save_path is not None:
        shutil.copyfile(save_path, save_out)
    else:
        save_apsave(save_out, empty_apsave(multidata), env=None)

    patches_dir = out_dir / "patches"
    if patches_dir.exists():
        shutil.rmtree(patches_dir)
    patches = _extract_patches_from_zip(game_path, patches_dir)

    meta = {
        "epoch": 1,
        "seed": None,
        "seed_name": multidata.get("seed_name"),
        "imported_from": str(game_path),
        "players": {
            name: {"game": game, "player_seed": None, "yaml": found[name]}
            for _sid, (name, game) in sorted(slots.items())
        },
        "history": [
            {"epoch": 1, "event": "import", "players": [n for _s, (n, _g) in sorted(slots.items())]}
        ],
    }
    save_meta(meta_path, meta)

    return {
        "epoch": 1,
        "seed_name": meta["seed_name"],
        "multidata": str(multidata_out),
        "save": str(save_out),
        "patches": patches,
        "players": [{"name": n, "game": g} for _s, (n, g) in sorted(slots.items())],
    }
