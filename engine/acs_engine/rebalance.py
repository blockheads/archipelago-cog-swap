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
import tempfile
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


def _slot_file_key(name: str) -> str:
    """A player name as Archipelago writes it into output filenames (invalid filename
    characters dropped, spaces -> `_`), case-folded: "John Mon" matches `..._P1_John_Mon.appxd`."""
    safe = "".join(c for c in name.strip() if c not in '<>:"/\\|?*')
    return safe.replace(" ", "_").casefold()


def _patch_owner(filename: str, player_names: set[str]) -> str | None:
    """Which player an Archipelago output file belongs to.

    Files are named `AP_<seed>_P<n>_<file-safe name><anything>`: some worlds add a suffix after
    the name (`..._P2_bighass_SHAR_0.6.8.apshar`). The longest matching player name wins, so
    "bob" does not claim "bob_2"'s file.
    """
    parts = filename.split("_", 3)
    if len(parts) < 4 or parts[0] != "AP" or not parts[2][1:].isdigit():
        return None
    rest = _slot_file_key(parts[3])
    best: str | None = None
    for name in player_names:
        key = _slot_file_key(name)
        if rest == key or (rest.startswith(key) and rest[len(key)] in "_."):
            if best is None or len(key) > len(_slot_file_key(best)):
                best = name
    return best


def _find_generator_binary(ap_root: Path) -> Path | None:
    """Locates a frozen Archipelago / MultiworldGG generator executable inside `ap_root`."""
    for name in (
        "MultiworldGGGenerate.exe",
        "MultiworldGGGenerate",
        "ArchipelagoGenerate.exe",
        "ArchipelagoGenerate",
    ):
        cand = ap_root / name
        if cand.is_file():
            return cand
    return None


def _run_frozen_generator(
    ap_root: Path,
    gen_bin: Path,
    players_dir: Path,
    out_dir: Path,
    gen_seed: int,
) -> Path:
    """Runs a frozen Archipelago/MultiworldGG generator binary and returns the generated .zip."""
    out_dir.mkdir(parents=True, exist_ok=True)
    before = {p.name for p in out_dir.glob("*.zip")}
    proc = subprocess.run(
        [
            str(gen_bin),
            "--player_files_path",
            str(players_dir),
            "--outputpath",
            str(out_dir),
            "--seed",
            str(gen_seed),
        ],
        cwd=str(ap_root),
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        tail = "\n".join(detail.splitlines()[-15:])
        raise RuntimeError(f"{gen_bin.name} failed (exit {proc.returncode}):\n{tail}")
    zips = sorted(
        (p for p in out_dir.glob("*.zip") if p.name not in before),
        key=lambda p: p.stat().st_mtime,
        reverse=True,
    )
    if not zips:
        zips = sorted(out_dir.glob("*.zip"), key=lambda p: p.stat().st_mtime, reverse=True)
    if not zips:
        raise RuntimeError(f"{gen_bin.name} completed but produced no .zip in {out_dir}.")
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

    env = ArchipelagoEnv(ap_root)
    gen_bin = _find_generator_binary(ap_root)
    multiworld: Any = None
    if env.load():
        args = env.Generate.main(
            [
                "--player_files_path",
                str(players_dir),
                "--outputpath",
                str(out_dir),
                "--seed",
                str(gen_seed),
            ]
        )
        multiworld = env.Main.main(args, gen_seed)
        zips = sorted(out_dir.glob("*.zip"), key=lambda p: p.stat().st_mtime, reverse=True)
        if not zips:
            raise RuntimeError(f"Archipelago generation completed but produced no .zip in {out_dir}.")
        zip_path = zips[0]
        load_env: ArchipelagoEnv | None = env
    elif gen_bin is not None:
        zip_path = _run_frozen_generator(ap_root, gen_bin, players_dir, out_dir, gen_seed)
        load_env = None
    else:
        raise RuntimeError(
            f"Could not find Archipelago Python modules or generator binary in {ap_root}. "
            "Point Archipelago folder at a MultiworldGG/Archipelago install or source checkout."
        )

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
        "seed_name": multidata.get("seed_name", getattr(multiworld, "seed_name", str(gen_seed))),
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
    env = ArchipelagoEnv(ap_root)
    if not env.load():
        gen_bin = _find_generator_binary(ap_root)
        if gen_bin is not None:
            return _run_cog_swap_frozen(
                ap_root=ap_root,
                gen_bin=gen_bin,
                multidata_path=multidata_path,
                save_path=save_path,
                players_dir=players_dir,
                out_dir=out_dir,
                meta_path=meta_path,
                dry_run=dry_run,
                seed=seed,
            )
        raise RuntimeError(
            f"Could not find Archipelago Python modules or generator binary in {ap_root}. "
            "Point Archipelago folder at a MultiworldGG/Archipelago install or source checkout."
        )

    version, old_multidata = load_multidata(multidata_path, env=env)
    old_save = load_apsave(save_path, old_multidata, env=env)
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
    old_precollected_map = old_multidata.get("precollected_items", {})
    old_slot_data_map = old_multidata.get("slot_data", {})

    fill_seed = seed if seed is not None else random.randint(1, 2**31 - 1)
    rng = random.Random(fill_seed)

    # 1. Build a fresh Archipelago MultiWorld using the staged YAMLs via Generate.main
    with tempfile.TemporaryDirectory(prefix="acs-stage-") as staging_tmp:
        gen_args = env.Generate.main(
            [
                "--player_files_path",
                str(players_dir),
                "--outputpath",
                staging_tmp,
                "--seed",
                str(fill_seed),
            ]
        )

    from worlds import AutoWorld  # type: ignore

    mw = env.BaseClasses.MultiWorld(len(diff.active))
    mw.set_seed(fill_seed)
    mw.seed_name = old_multidata.get("seed_name", mw.seed_name)

    # Configure options from Generate's rolled args
    player_count = len(diff.active)
    mw.game = {}
    mw.player_name = {}
    mw.worlds = {}

    for slot in range(1, player_count + 1):
        mw.game[slot] = gen_args.game[slot]
        mw.player_name[slot] = gen_args.name[slot]

    # Map continuing players between old and new slot indices
    old_slot_to_new: dict[int, int] = {}
    continuing_new_slots: set[int] = set()
    for new_slot, pname in mw.player_name.items():
        if pname in old_by_name and old_by_name[pname][1] == mw.game[new_slot]:
            old_slot_to_new[old_by_name[pname][0]] = new_slot
            continuing_new_slots.add(new_slot)

    # Instantiate worlds & set options (preserving per-player RNG seed for continuing players)
    mw.set_options(gen_args)
    for new_slot, pname in mw.player_name.items():
        if new_slot in continuing_new_slots:
            saved_pseed = meta.get("players", {}).get(pname, {}).get("player_seed")
            if saved_pseed is not None:
                mw.per_slot_randoms[new_slot].seed(saved_pseed)

    AutoWorld.call_all(mw, "generate_early")
    AutoWorld.call_all(mw, "create_regions")
    AutoWorld.call_all(mw, "create_items")
    AutoWorld.call_all(mw, "set_rules")
    AutoWorld.call_all(mw, "generate_basic")

    # 2. Lock checked locations & subtract already-received items for continuing players
    checked_by_slot: dict[int, set[int]] = {}
    already_received_objs: list[Any] = []
    warnings: list[str] = []

    for new_slot in sorted(continuing_new_slots):
        pname = mw.player_name[new_slot]
        old_slot = old_by_name[pname][0]
        checked = set(old_checks_map.get((0, old_slot), set()))
        checked_by_slot[new_slot] = checked

        # Lock checked locations with a neutral placeholder so Fill skips them
        world = mw.worlds[new_slot]
        for loc in mw.get_locations(new_slot):
            if loc.address in checked and not loc.locked:
                placeholder = world.create_filler()
                loc.place_locked_item(placeholder)

        # Count already-received non-starting items
        pre_counts = Counter(old_precollected_map.get(old_slot, []))
        recv_counts: Counter[int] = Counter()
        for net_item in old_recv_map.get((0, old_slot), []):
            code = int(net_item[0])
            if pre_counts[code] > 0:
                pre_counts[code] -= 1
            else:
                recv_counts[code] += 1

        # Remove received items from mw.itempool and collect them for base CollectionState
        kept_pool = []
        for item in mw.itempool:
            if item.player == new_slot and item.code is not None and recv_counts[item.code] > 0:
                recv_counts[item.code] -= 1
                already_received_objs.append(item)
            else:
                kept_pool.append(item)
        mw.itempool = kept_pool

        # Any remaining received items not found in itempool (e.g., created dynamically):
        for code, count in recv_counts.items():
            if count > 0:
                item_name = world.item_id_to_name.get(code)
                if item_name:
                    for _ in range(count):
                        already_received_objs.append(world.create_item(item_name))

    # 3. Balance open location count vs remaining itempool count
    unfilled = mw.get_unfilled_locations()
    balance_items = [
        BalanceItem(
            item_id=int(it.code or 0),
            player=int(it.player),
            flags=int(it.classification),
            name=str(it.name),
            native_obj=it,
        )
        for it in mw.itempool
    ]

    def _native_filler(slot: int) -> BalanceItem:
        f_item = mw.worlds[slot].create_filler()
        return BalanceItem(
            item_id=int(f_item.code or 0),
            player=slot,
            flags=int(f_item.classification),
            name=str(f_item.name),
            native_obj=f_item,
        )

    # Seed CollectionState with all already-received items first so overflow_score can evaluate
    # which progression items actually unlock currently-gated open locations.
    for it in already_received_objs:
        mw.state.collect(it, prevent_sweep=True)
    mw.state.sweep_for_advancements()

    base_reachable = sum(1 for loc in unfilled if loc.can_reach(mw.state))

    def _native_overflow_score(cand: BalanceItem) -> int:
        if cand.native_obj is None or not getattr(cand.native_obj, "advancement", False):
            return 0
        probe = mw.state.copy()
        probe.collect(cand.native_obj, prevent_sweep=False)
        return sum(1 for loc in unfilled if loc.can_reach(probe)) - base_reachable

    balanced = balance_pool(
        remaining_items=balance_items,
        open_location_count=len(unfilled),
        active_slots=list(range(1, player_count + 1)),
        filler_factory=_native_filler,
        rng=rng,
        overflow_score=_native_overflow_score,
    )
    mw.itempool = [bi.native_obj for bi in balanced.items]

    for ov in balanced.overflow_granted:
        mw.state.collect(ov.native_obj, prevent_sweep=True)
        warnings.append(
            f"Overflow progression item '{ov.name}' granted immediately to {mw.player_name[ov.player]} "
            "because open locations were fewer than remaining progression items."
        )
    mw.state.sweep_for_advancements()

    # Safeguard: if a departing player held the only Sphere-0 key for the remaining group
    # (zero unfilled locations are reachable from current inventory), promote the minimal
    # unblocking progression item to immediate grant and swap a filler into the itempool.
    unblocking_overflow: list[BalanceItem] = []
    while unfilled and not any(loc.can_reach(mw.state) for loc in unfilled):
        best_idx = None
        best_gain = 0
        for idx, cand in enumerate(mw.itempool):
            if not getattr(cand, "advancement", False):
                continue
            probe = mw.state.copy()
            probe.collect(cand, prevent_sweep=False)
            gain = sum(1 for loc in unfilled if loc.can_reach(probe))
            if gain > best_gain:
                best_gain = gain
                best_idx = idx
        if best_idx is None:
            break
        promoted = mw.itempool.pop(best_idx)
        mw.state.collect(promoted, prevent_sweep=False)
        mw.itempool.append(mw.worlds[promoted.player].create_filler())
        bi = BalanceItem(
            item_id=int(promoted.code or 0),
            player=int(promoted.player),
            flags=int(promoted.classification),
            name=str(promoted.name),
            native_obj=promoted,
        )
        unblocking_overflow.append(bi)
        warnings.append(
            f"Promoted progression item '{bi.name}' to immediate grant for "
            f"{mw.player_name[bi.player]} to unblock Sphere-0 after departure."
        )

    all_native_overflow = balanced.overflow_granted + unblocking_overflow

    # 4. Run Archipelago's native restrictive fill solver
    AutoWorld.call_all(mw, "pre_fill")
    env.Fill.distribute_items_restrictive(mw)
    AutoWorld.call_all(mw, "post_fill")

    # 5. Check slot_data compatibility for continuing players
    new_slot_data: dict[int, Any] = {}
    for new_slot in range(1, player_count + 1):
        generated_sd = mw.worlds[new_slot].fill_slot_data()
        if new_slot in continuing_new_slots:
            pname = mw.player_name[new_slot]
            old_slot = old_by_name[pname][0]
            old_sd = old_slot_data_map.get(old_slot)
            if old_sd is not None and generated_sd != old_sd:
                warnings.append(
                    f"slot_data for continuing player '{pname}' ({mw.game[new_slot]}) differed "
                    "from original generation; preserving original slot_data for live save compatibility."
                )
                new_slot_data[new_slot] = copy.deepcopy(old_sd)
            else:
                new_slot_data[new_slot] = generated_sd
        else:
            new_slot_data[new_slot] = generated_sd

    report: dict[str, Any] = {
        "dry_run": dry_run,
        "epoch": int(meta.get("epoch", 1)) + (0 if dry_run else 1),
        "seed_name": mw.seed_name,
        "continuing": [s.name for s in diff.continuing],
        "swapped": [s.name for s in diff.swapped],
        "joining": [s.name for s in diff.joining],
        "departing": [name for _slot, name, _game in diff.departing],
        "open_locations": len(unfilled),
        "filler_added": balanced.filler_added + len(unblocking_overflow),
        "filler_trimmed": balanced.filler_trimmed,
        "traps_trimmed": balanced.traps_trimmed,
        "useful_trimmed": balanced.useful_trimmed,
        "overflow_granted": len(all_native_overflow),
        "warnings": warnings,
    }

    if dry_run:
        return report

    # 6. Export multidata, preserve historical checked location entries, migrate .apsave
    out_dir.mkdir(parents=True, exist_ok=True)
    backup_dir = out_dir / "backups" / f"epoch_{meta.get('epoch', 1)}"
    backup_session_files(backup_dir, multidata_path, save_path, meta_path)

    # Build new multidata using Archipelago's structures
    locations_data: dict[int, dict[int, tuple[int, int, int]]] = {
        s: {} for s in range(1, player_count + 1)
    }
    for loc in mw.get_locations():
        if loc.address is None or loc.item is None:
            continue
        p = int(loc.player)
        if p in continuing_new_slots and loc.address in checked_by_slot.get(p, set()):
            old_slot = old_by_name[mw.player_name[p]][0]
            orig = old_locs_map.get(old_slot, {}).get(loc.address)
            if orig is not None:
                remapped_target = old_slot_to_new.get(int(orig[1]), p)
                locations_data[p][loc.address] = (int(orig[0]), remapped_target, int(orig[2]))
                continue
        locations_data[p][loc.address] = (
            int(loc.item.code or 0),
            int(loc.item.player),
            int(loc.item.classification),
        )

    new_multidata = copy.deepcopy(old_multidata)
    new_multidata["seed_name"] = old_multidata.get("seed_name", mw.seed_name)
    new_multidata["slot_data"] = new_slot_data
    new_multidata["slot_info"] = {
        s: make_network_slot(env, mw.player_name[s], mw.game[s])
        for s in range(1, player_count + 1)
    }
    new_multidata["connect_names"] = {
        mw.player_name[s]: (0, s) for s in range(1, player_count + 1)
    }
    new_multidata["locations"] = locations_data
    new_multidata["precollected_items"] = {
        s: [int(it.code) for it in mw.precollected_items[s] if it.code is not None]
        for s in range(1, player_count + 1)
    }
    # Remap / prune per-slot auxiliary hint maps so removed slots never dangle
    for aux_key in ("checks_in_area", "er_hint_data"):
        if isinstance(new_multidata.get(aux_key), dict):
            old_aux = new_multidata[aux_key]
            new_aux = {}
            for new_slot in range(1, player_count + 1):
                if new_slot in continuing_new_slots:
                    old_slot = old_by_name[mw.player_name[new_slot]][0]
                    new_aux[new_slot] = copy.deepcopy(old_aux.get(old_slot, {}))
                else:
                    new_aux[new_slot] = {}
            new_multidata[aux_key] = new_aux

    # Refresh datapackage checksums for any newly added games
    if "datapackage" in new_multidata and hasattr(env.worlds, "network_data_package"):
        games_in_seed = set(mw.game.values())
        dp = dict(new_multidata["datapackage"])
        for g in games_in_seed:
            if g in env.worlds.network_data_package.get("games", {}):
                dp[g] = {"checksum": env.worlds.network_data_package["games"][g]["checksum"]}
        new_multidata["datapackage"] = dp

    new_save = migrate_apsave(
        old_save=old_save,
        new_multidata=new_multidata,
        old_slot_to_new=old_slot_to_new,
        continuing_new_slots=continuing_new_slots,
        overflow_granted=all_native_overflow,
        env=env,
    )

    multidata_out = out_dir / "current.archipelago"
    save_out = out_dir / "current.apsave"
    save_multidata(multidata_out, new_multidata, version=version, env=env)
    save_apsave(save_out, new_save, env=env)

    # Generate per-slot patch files (if any active worlds emit patches)
    patches_dir = out_dir / "patches"
    if patches_dir.exists():
        shutil.rmtree(patches_dir)
    patches_dir.mkdir(parents=True, exist_ok=True)
    try:
        AutoWorld.call_all(mw, "generate_output", str(patches_dir))
    except Exception as exc:
        warnings.append(f"Patch generation note: {exc}")

    # Update session metadata
    new_epoch = int(meta.get("epoch", 1)) + 1
    meta["epoch"] = new_epoch
    meta["seed_name"] = new_multidata["seed_name"]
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


def _run_cog_swap_frozen(
    ap_root: Path,
    gen_bin: Path,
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
    old_locs_map = old_multidata.get("locations", {})
    old_slot_data_map = old_multidata.get("slot_data", {})

    fill_seed = seed if seed is not None else random.randint(1, 2**31 - 1)
    rng = random.Random(fill_seed)

    with tempfile.TemporaryDirectory(prefix="acs-frozen-swap-") as tmp:
        tmp_dir = Path(tmp)
        zip_path = _run_frozen_generator(ap_root, gen_bin, players_dir, tmp_dir, fill_seed)
        new_version, fresh_md = load_multidata(zip_path, env=None)

        new_slots = extract_slot_info(fresh_md)
        old_slot_to_new: dict[int, int] = {}
        continuing_new_slots: set[int] = set()
        for new_slot, (pname, pgame) in new_slots.items():
            if pname in old_by_name and old_by_name[pname][1] == pgame:
                old_slot_to_new[old_by_name[pname][0]] = new_slot
                continuing_new_slots.add(new_slot)

        # Continuing players keep the world they were generated with. Their location ids,
        # remaining items, slot_data, start inventory and patch all come from the old multidata,
        # because worlds bake per-seed choices into several of those at once (e.g. Simpsons Hit
        # and Run puts its random card locations and a seed ID in slot_data *and* the patch):
        # mixing old and freshly generated pieces crashes or desyncs the game.
        # Only joining/swapped players take locations and items from the fresh generation.
        checked_by_new: dict[int, set[int]] = {
            new_slot: set(old_checks_map.get((0, old_slot), set()))
            for old_slot, new_slot in old_slot_to_new.items()
        }

        # Early spheres first, so progression stays reachable.
        fresh_locs = fresh_md.get("locations", {})
        sphere_order: dict[tuple[int, int], int] = {}
        for md, slot_map in ((fresh_md, None), (old_multidata, old_slot_to_new)):
            for idx, sphere in enumerate(md.get("spheres", [])):
                if not isinstance(sphere, dict):
                    continue
                for s_slot, loc_ids in sphere.items():
                    slot_i = int(s_slot) if slot_map is None else slot_map.get(int(s_slot))
                    if slot_i is None or (slot_map is None and slot_i in continuing_new_slots):
                        continue
                    for lid in loc_ids:
                        sphere_order.setdefault((slot_i, int(lid)), idx)

        open_locations: list[tuple[int, int]] = []
        raw_pool: list[BalanceItem] = []
        filler_templates: dict[int, list[BalanceItem]] = {s: [] for s in new_slots}

        # Joining/swapped players: fresh locations, and every fresh item meant for them.
        for loc_slot, loc_map in fresh_locs.items():
            loc_slot_i = int(loc_slot)
            for loc_id, (item_id, dest_slot, flags) in loc_map.items():
                dest_i = int(dest_slot)
                ai = BalanceItem(
                    item_id=int(item_id),
                    name=f"item_{int(item_id)}",
                    player=dest_i,
                    flags=int(flags),
                )
                if int(flags) == FLAG_FILLER:
                    filler_templates.setdefault(dest_i, []).append(ai)
                if dest_i not in continuing_new_slots:
                    raw_pool.append(ai)
                if loc_slot_i not in continuing_new_slots:
                    open_locations.append((loc_slot_i, int(loc_id)))

        # Continuing players: their unchecked old locations, and the items still waiting for
        # them at any unchecked old location (items at checked locations were already sent).
        for old_slot, loc_map in old_locs_map.items():
            old_slot_i = int(old_slot)
            old_checked = set(old_checks_map.get((0, old_slot_i), set()))
            new_loc_slot = old_slot_to_new.get(old_slot_i)
            for loc_id, (item_id, dest_slot, flags) in loc_map.items():
                if int(loc_id) in old_checked:
                    continue
                new_dest = old_slot_to_new.get(int(dest_slot))
                if new_dest is not None:
                    raw_pool.append(
                        BalanceItem(
                            item_id=int(item_id),
                            name=f"item_{int(item_id)}",
                            player=new_dest,
                            flags=int(flags),
                        )
                    )
                if new_loc_slot is not None:
                    open_locations.append((new_loc_slot, int(loc_id)))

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

        # Start inventories (continuing players keep theirs), plus any overflow grants
        precollected = {
            int(s): list(new_multidata.get("precollected_items", {}).get(s, []))
            for s in new_slots
        }
        old_precollected = old_multidata.get("precollected_items", {})
        for old_slot, new_slot in old_slot_to_new.items():
            if old_slot in old_precollected:
                precollected[new_slot] = list(old_precollected[old_slot])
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
        continuing_names = {s.name for s in diff.continuing}
        all_names = continuing_names | {s.name for s in diff.active} | set(old_by_name)

        def _is_continuing_patch(p: Path) -> bool:
            return _patch_owner(p.name, all_names) in continuing_names

        existing_continuing: dict[str, bytes] = {}
        if patches_dir.is_dir():
            for p in patches_dir.iterdir():
                if p.is_file() and _is_continuing_patch(p):
                    existing_continuing[p.name] = p.read_bytes()
            shutil.rmtree(patches_dir)
        patches_dir.mkdir(parents=True, exist_ok=True)
        _extract_patches_from_zip(zip_path, patches_dir)
        # Continuing players never use a freshly generated patch: it belongs to a world they
        # are not playing.
        for p in list(patches_dir.iterdir()):
            if _is_continuing_patch(p):
                p.unlink()
        if existing_continuing:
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
