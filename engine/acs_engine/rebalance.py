"""Archipelago generation, progress migration, and reference balancing utilities."""

from __future__ import annotations

import copy
import random
import re
import shutil
import tempfile
import zipfile
from collections import Counter
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import yaml

from .ap_loader import ArchipelagoEnv, make_network_item, make_network_slot
from .artifacts import extract_player_files, player_files
from .generation import HELPER_GAME, HELPER_NAME, generate_swap, run_generator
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


def generate_initial_seed(
    ap_root: Path,
    players_dir: Path,
    out_dir: Path,
    meta_path: Path,
    seed: int | None = None,
    *,
    recovery: Path | None = None,
) -> dict[str, Any]:
    """Generates an initial Archipelago seed from `players_dir` and records `session_meta.json`."""
    specs = load_player_yamls(players_dir)
    if not specs:
        raise ValueError(f"No player YAML files found in {players_dir}.")

    out_dir.mkdir(parents=True, exist_ok=True)
    gen_seed = seed if seed is not None else random.randint(1, 2**31 - 1)

    with tempfile.TemporaryDirectory(prefix="acs-generate-") as tmp:
        generated = run_generator(ap_root, players_dir, Path(tmp), gen_seed)
        if recovery is not None:
            shutil.copytree(generated.parent, recovery / "output", symlinks=True)
        version, multidata = load_multidata(generated)
        staged = Path(tmp) / "patches"
        patches = extract_player_files(generated, staged, extract_slot_info(multidata))
        patches_dir = out_dir / "patches"
        if patches_dir.exists():
            shutil.rmtree(patches_dir)
        shutil.copytree(staged, patches_dir)
        for patch in patches:
            patch["path"] = str(patches_dir / patch["file"])
        zip_path = out_dir / generated.name
        shutil.copy2(generated, zip_path)

    multidata_out = out_dir / "current.archipelago"
    save_out = out_dir / "current.apsave"
    save_multidata(multidata_out, multidata, version=version)
    save_apsave(save_out, empty_apsave(multidata))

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


def _swap_plan(
    old: dict, saved: dict, meta: dict, diff: RosterDiff, seed: int | None
) -> tuple[list[PlayerYamlSpec], dict[int, int], dict]:
    slots = extract_slot_info(old)
    if any(getattr(info, "type", 1) != 1 for info in old["slot_info"].values()):
        raise ValueError("Cog-Swap cannot preserve groups or non-player slots.")
    if saved.get("connect_names") != old["connect_names"]:
        raise ValueError("The save does not match this multiworld.")
    if old.get("race_mode"):
        raise ValueError("Race mode does not reproduce the original worlds from a seed.")

    # Place newcomers into vacancies before moving any continuing player.
    by_name = {name: slot for slot, (name, _) in slots.items()}
    size = len(diff.active)
    ordered = {by_name[s.name]: s for s in diff.continuing if by_name[s.name] <= size}
    vacancies = iter(i for i in range(1, size + 1) if i not in ordered)
    displaced = [p for p in diff.continuing if by_name[p.name] > size]
    for spec in displaced + diff.swapped + diff.joining:
        ordered[next(vacancies)] = spec
    players = [ordered[i] for i in range(1, size + 1)]
    new_by_name = {p.name: i for i, p in enumerate(players, 1)}
    remap = {by_name[p.name]: new_by_name[p.name] for p in diff.continuing}
    if HELPER_NAME in new_by_name or any(p.game == HELPER_GAME for p in players):
        raise ValueError(f"{HELPER_NAME} and {HELPER_GAME} are reserved for swap generation.")

    checks = saved.get("location_checks", {})
    received = saved.get("received_items", {})
    # The live goal sweep counts a checked location as collected exactly
    # once. Verify that the recipient's save really contains that delivery.
    expected: dict[int, Counter] = {prev: Counter() for prev in remap}
    for sender, locs in old["locations"].items():
        for address in checks.get((0, sender), ()):
            if address not in locs:
                raise ValueError(f"Save contains a check outside slot {sender}'s world.")
            code, target, flags = locs[address]
            if target in expected:
                expected[target][code, address, sender, flags] += 1

    # Items still waiting for a continuing player can live in *any* world,
    # including a departing one. Do not count starting inventory as a delivery.
    waiting = Counter(
        (remap[target], code, flags)
        for sender, locs in old["locations"].items()
        for address, (code, target, flags) in locs.items()
        if target in remap and address not in checks.get((0, sender), ())
    )
    continuing = []
    mismatches = []
    for prev, slot in remap.items():
        name, game = slots[prev]
        rng_slot = meta.get("players", {}).get(name, {}).get("rng_slot", prev)
        locations = {
            str(address): [code, remap[target], flags] if target in remap else None
            for address, (code, target, flags) in old["locations"][prev].items()
        }
        checked = sorted(checks.get((0, prev), ()))
        # MultiServer stores start inventory separately. The True stream
        # already includes remote items, so never sum it with the False view.
        items = received.get((0, prev, True), received.get((0, prev), ()))
        deliveries = Counter(tuple(item) for item in items if item[2] != 0)
        if deliveries != expected[prev]:
            missing = expected[prev] - deliveries
            extra_deliveries = deliveries - expected[prev]
            local = sum(count for (_, _, sender, _), count in missing.items() if sender == prev)
            mismatches.append(
                f"{name} ({missing.total()} unmatched checks, {local} local, "
                f"{extra_deliveries.total()} unmatched deliveries)"
            )
        extra = [[item[0], slot, item[3]] for item in items if item[2] not in remap]
        continuing.append(
            {
                "slot": slot,
                "game": game,
                "rng_slot": rng_slot,
                "locations": locations,
                "checked": checked,
                "extra": extra,
            }
        )
    if mismatches:
        # A legacy swap could point a departed recipient's completed check
        # back at the finder without sending the reward. Server-origin items
        # have no reliable source and must never be assigned by guesswork.
        raise ValueError(
            "Checked locations and delivered items disagree for " + ", ".join(mismatches)
            + ". The existing game can stay online. Use a verified matching world and save "
            "before swapping. No replacement items were sent."
        )
    return (
        players,
        remap,
        {
            "names": [p.name for p in players] + [HELPER_NAME],
            "continuing": continuing,
            "fill_seed": seed,
            "waiting": [(*key, count) for key, count in waiting.items()],
        },
    )


def _validate_swap(
    old: dict, generated: dict, plan: dict, players: list[PlayerYamlSpec], remap: dict[int, int]
) -> dict:
    """Verify the archive AP actually wrote, including changes by modify_multidata."""
    helper = len(players) + 1
    expected = {slot: (p.name, p.game) for slot, p in enumerate(players, 1)}
    expected[helper] = (HELPER_NAME, HELPER_GAME)
    if extract_slot_info(generated) != expected:
        raise ValueError("The generated roster does not match the staged players and games.")
    if generated["seed_name"] != old["seed_name"]:
        raise ValueError("The generator did not reproduce the session's original seed name.")
    if generated["locations"][helper] or generated["precollected_items"][helper]:
        raise ValueError("Swap helper unexpectedly participates in the item pool.")
    result = generated["slot_data"][helper]
    if not {"placements", "extra", "filler_added"} <= result.keys():
        raise ValueError("Archipelago did not finish Cog-Swap validation.")
    solved = {s: {} for s in expected}
    for player, address, reward in result["placements"]:
        solved[player][address] = tuple(reward)
    if generated["locations"] != solved:
        raise ValueError("The exported rewards differ from the placements Archipelago validated.")
    for locs in generated["locations"].values():
        if any(target not in range(1, helper) for _, target, _ in locs.values()):
            raise ValueError("A reward points outside the active roster.")

    previous = {slot: prev for prev, slot in remap.items()}
    for data in plan["continuing"]:
        slot = data["slot"]
        prev = previous[slot]
        name = players[slot - 1].name
        locs = generated["locations"][slot]
        if locs.keys() != old["locations"][prev].keys():
            raise ValueError(f"Generated checks changed for {name}.")
        original_data = old["slot_data"][prev]
        fresh_data = generated["slot_data"][slot]
        if data["game"] == "Simpsons Hit and Run" and "ingamehints" in original_data:
            # SHAR indexes the new item placements here. All other fields,
            # including card_locations, mission locks and VerifyID, must match.
            hints = fresh_data["ingamehints"]
            if isinstance(hints, dict):
                for code, (address, finder) in hints.items():
                    if generated["locations"][finder][address][:2] != (code, slot):
                        raise ValueError(f"Invalid in-game hint for {name}.")
            original_data = {**original_data, "ingamehints": hints}
        if fresh_data != original_data:
            raise ValueError(
                f"Generated slot data changed for {name}. Refusing to mix different worlds."
            )
        for address in data["checked"]:
            reward = data["locations"][str(address)]
            if reward is not None and locs[address] != tuple(reward):
                raise ValueError(f"Generated reward at a completed check changed for {name}.")
        original = list(old["precollected_items"].get(prev, []))
        extra = [r[0] for r in data["extra"]]
        if (
            list(result["extra"].get(str(slot), ())) != extra
            or generated["precollected_items"][slot] != original + extra
        ):
            raise ValueError(f"Starting inventory changed for {name}.")
        generated["precollected_items"][slot] = original

        def connect_ids(md: dict, player: int) -> set[str]:
            return {key for key, value in md["connect_names"].items() if value == (0, player)}

        if connect_ids(old, prev) != connect_ids(generated, slot):
            raise ValueError(f"Connection identity changed for {name}.")

    # Count the generator's actual remaining pool, including rewards that
    # will be granted immediately to replace a departed recipient's checks.
    # Checked rewards already delivered to continuing players are fixed above.
    delivered = {
        (data["slot"], address)
        for data in plan["continuing"]
        for address in data["checked"]
        if data["locations"][str(address)] is not None
    }
    remaining = Counter(
        (target, code, flags)
        for sender, locs in generated["locations"].items()
        for address, (code, target, flags) in locs.items()
        if target in previous and (sender, address) not in delivered
    )
    waiting = Counter({(slot, item, flags): n for slot, item, flags, n in plan["waiting"]})
    added = remaining - waiting
    if waiting - remaining or any(flags for _, _, flags in added) or added.total() > result["filler_added"]:
        raise ValueError("The generator changed a continuing player's remaining items.")

    # The helper is never in the served session or in a client download.
    for key in (
        "slot_data",
        "slot_info",
        "locations",
        "precollected_items",
        "precollected_hints",
        "checks_in_area",
        "er_hint_data",
    ):
        generated.get(key, {}).pop(helper, None)
    generated["connect_names"].pop(HELPER_NAME)
    generated["datapackage"].pop(HELPER_GAME)
    generated["minimum_versions"]["clients"].pop(helper)
    return result


def _check_patches(
    existing: Path, staged: Path, old: dict, generated: dict, remap: dict
) -> None:
    """Some games bake placements into the patch. Never replace a player's running ROM."""

    def by_slot(directory: Path, data: dict) -> dict[int, dict[str, Path]]:
        grouped: dict[int, dict[str, Path]] = {}
        for rel, owner in player_files(directory, extract_slot_info(data)).items():
            grouped.setdefault(owner, {})[rel] = directory / rel
        return grouped

    def same_stream(left, right) -> bool:
        while chunk := left.read(1 << 20):
            if right.read(len(chunk)) != chunk:
                return False
        return not right.read(1)

    def equal(a: Path, b: Path) -> bool:
        if zipfile.is_zipfile(a) and zipfile.is_zipfile(b):
            # ZIP timestamps are volatile. The payload must be identical.
            with zipfile.ZipFile(a) as left, zipfile.ZipFile(b) as right:
                names = left.namelist()
                if len(set(names)) != len(names) or sorted(names) != sorted(right.namelist()):
                    return False
                for name in names:
                    with left.open(name) as first, right.open(name) as second:
                        if not same_stream(first, second):
                            return False
                return True
        with a.open("rb") as first, b.open("rb") as second:
            return same_stream(first, second)

    if not remap:
        return
    previous = by_slot(existing, old)
    current = by_slot(staged, generated)
    slots = extract_slot_info(generated)
    for prev, slot in remap.items():
        before = previous.get(prev, {})
        after = current.get(slot, {})
        if before.keys() != after.keys() or any(not equal(f, after[k]) for k, f in before.items()):
            name = slots[slot][0]
            raise ValueError(f"The patch for {name} changed. Cannot safely reuse the running game.")
        for key, file in before.items():
            shutil.copy2(file, after[key])


def _deliver_replacements(saved: dict, generated: dict, plan: dict) -> int:
    """Deliver AP's new rewards at completed checks whose old recipient left."""
    received = saved["received_items"]
    modern = not received or any(len(key) == 3 for key in received)
    added = 0
    for data in plan["continuing"]:
        sender = data["slot"]
        for address in data["checked"]:
            if data["locations"][str(address)] is not None:
                continue
            code, target, flags = generated["locations"][sender][address]
            item = make_network_item(None, code, address, sender, flags)
            if modern:
                received.setdefault((0, target, True), []).append(item)
                if sender != target:
                    received.setdefault((0, target, False), []).append(item)
            else:
                received.setdefault((0, target), []).append(item)
            added += 1
    return added


def _publish_swap(
    out_dir: Path,
    meta_path: Path,
    meta: dict,
    version: int,
    generated: dict,
    saved: dict,
    patches: Path,
    backup: Path,
) -> None:
    """Finish all serialization before replacing anything the server reads."""
    with tempfile.TemporaryDirectory(prefix=".acs-publish-", dir=out_dir) as tmp:
        stage = Path(tmp)
        save_multidata(stage / "current.archipelago", generated, version=version)
        save_apsave(stage / "current.apsave", saved)
        save_meta(stage / "meta", meta)
        shutil.copytree(patches, stage / "patches")
        targets = {
            "current.archipelago": out_dir / "current.archipelago",
            "current.apsave": out_dir / "current.apsave",
            "patches": out_dir / "patches",
            "meta": meta_path,
        }
        # Keep the original patches alongside this epoch's save and multidata.
        if targets["patches"].exists():
            shutil.copytree(targets["patches"], backup / "patches")
        _publish_staged(stage, targets)


def _publish_staged(stage: Path, targets: dict[str, Path]) -> None:
    """Keep the previous world in place if any part of publication fails."""
    replaced = []
    try:
        for key, dest in targets.items():
            original = stage / f"old-{key}"
            if dest.exists():
                dest.replace(original)
            replaced.append((key, dest, original))
            (stage / key).replace(dest)
    except OSError:
        for key, dest, original in reversed(replaced):
            if dest.exists():
                dest.replace(stage / key)
            if original.exists():
                original.replace(dest)
        raise


def run_cog_swap(
    ap_root: Path,
    multidata_path: Path,
    save_path: Path | None,
    players_dir: Path,
    out_dir: Path,
    meta_path: Path,
    dry_run: bool = False,
    seed: int | None = None,
    *,
    recovery: Path | None = None,
) -> dict[str, Any]:
    """Run AP's complete generation pipeline with live progress reserved before fill."""
    _, old = load_multidata(multidata_path)
    saved = load_apsave(save_path, old)
    meta = load_meta(meta_path)
    specs = load_player_yamls(players_dir)
    if not specs:
        raise ValueError("Cannot swap to zero players.")
    if meta.get("seed") is None and "imported_from" in meta:
        raise ValueError(
            "This import lacks the original generation seed. Import the original AP ZIP "
            "with its spoiler header or supply the original seed with acs import --seed."
        )
    if meta.get("seed") is None:
        raise ValueError("Missing original generation seed. Restore the matching session_meta.json.")
    diff = diff_roster(old, specs)
    players, remap, plan = _swap_plan(old, saved, meta, diff, seed)
    with tempfile.TemporaryDirectory(prefix="acs-swap-") as tmp:
        staging = Path(tmp)
        archive = generate_swap(ap_root, staging, [p.raw_doc for p in players], plan, meta["seed"])
        if recovery is not None:
            shutil.copytree(archive.parent, recovery / "output", symlinks=True)
        version, generated = load_multidata(archive)
        result = _validate_swap(old, generated, plan, players, remap)
        patches = staging / "patches"
        extract_player_files(archive, patches, extract_slot_info(generated))
        _check_patches(out_dir / "patches", patches, old, generated, remap)
        new_save = migrate_apsave(saved, generated, remap, set(remap.values()), [])
        delivered = _deliver_replacements(new_save, generated, plan)
        roster = {
            "continuing": [p.name for p in diff.continuing],
            "swapped": [p.name for p in diff.swapped],
            "joining": [p.name for p in diff.joining],
            "departing": [name for _, name, _ in diff.departing],
        }
        report = {
            **roster,
            "dry_run": dry_run,
            "epoch": int(meta["epoch"]) + int(not dry_run),
            "seed_name": generated["seed_name"],
            "open_locations": sum(map(len, generated["locations"].values()))
            - sum(len(d["checked"]) for d in plan["continuing"]),
            "filler_added": result["filler_added"],
            "filler_trimmed": 0,
            "traps_trimmed": 0,
            "useful_trimmed": 0,
            "overflow_granted": delivered,
            "warnings": (
                [
                    f"Completed checks for departed players will send {delivered} new rewards on reconnect."
                ]
                if delivered
                else []
            ),
        }
        if dry_run:
            return report

        backup = out_dir / "backups" / f"epoch_{meta['epoch']}"
        if backup.exists():
            backup = Path(tempfile.mkdtemp(prefix=f"{backup.name}_", dir=backup.parent))
        backup_session_files(backup, multidata_path, save_path, meta_path)
        meta["epoch"] = report["epoch"]
        rng_slots = {d["slot"]: d["rng_slot"] for d in plan["continuing"]}
        meta["players"] = {
            p.name: {
                "game": p.game,
                "player_seed": meta["seed"],
                "yaml": p.raw_doc,
                "rng_slot": rng_slots.get(slot, slot),
            }
            for slot, p in enumerate(players, 1)
        }
        meta.setdefault("history", []).append({"epoch": meta["epoch"], "event": "cog-swap", **roster})
        md_out = out_dir / "current.archipelago"
        save_out = out_dir / "current.apsave"
        _publish_swap(out_dir, meta_path, meta, version, generated, new_save, patches, backup)
        report.update(multidata=str(md_out), save=str(save_out), backup_dir=str(backup))
        return report


def _find_player_yaml(name: str, game: str, search_dirs: list[Path]) -> dict[str, Any] | None:
    """Finds the YAML document whose name and game match an existing slot."""
    for d in search_dirs:
        if not d.is_dir():
            continue
        for path in sorted(d.iterdir()):
            if path.is_symlink() or not (path.is_file() and path.suffix.lower() in (".yaml", ".yml")):
                continue
            try:
                docs = [doc for doc in yaml.safe_load_all(path.read_text(encoding="utf-8"))]
            except (OSError, yaml.YAMLError, UnicodeDecodeError):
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
    seed: int | None = None,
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

    if game_path.suffix.lower() not in {".zip", ".archipelago"}:
        raise ValueError("Choose an AP ZIP or .archipelago file.")
    for original in (game_path, save_path):
        if original and (original.resolve() in {
            (out_dir / "current.archipelago").resolve(), (out_dir / "current.apsave").resolve(),
            meta_path.resolve(),
        } or original.resolve().is_relative_to((out_dir / "patches").resolve())):
            raise ValueError("Import into a separate session to preserve the original files.")

    _, multidata = load_multidata(game_path)
    old_save = load_apsave(save_path, multidata, env=None)
    if save_path is not None and old_save.get("seed_name") not in (None, multidata.get("seed_name")):
        raise ValueError(
            f"{save_path.name} belongs to seed {old_save.get('seed_name')}, "
            f"not {multidata.get('seed_name')}."
        )

    if save_path and old_save.get("connect_names") != multidata.get("connect_names"):
        raise ValueError("The save's player connections do not match this multiworld.")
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

    if not slots:
        raise ValueError("The imported game has no player slots.")

    out_dir.mkdir(parents=True, exist_ok=True)
    players_dir.mkdir(parents=True, exist_ok=True)
    staged = {s.name: s.game for s in load_player_yamls(players_dir)}
    md = out_dir / "current.archipelago"
    sv = out_dir / "current.apsave"
    targets = {"world": md, "save": sv, "patches": out_dir / "patches", "meta": meta_path}
    with tempfile.TemporaryDirectory(prefix=".acs-import-", dir=out_dir) as tmp:
        stage = Path(tmp)
        if zipfile.is_zipfile(game_path):
            with zipfile.ZipFile(game_path) as archive:
                worlds = [n for n in archive.namelist() if n.endswith(".archipelago")]
                if len(worlds) != 1:
                    raise ValueError("Expected exactly one multiworld in the AP ZIP.")
                member = worlds[0]
                # The public seed name is a random draw, not the generator input.
                # Read only the first line of the matching, host-only spoiler.
                spoiler = member.removesuffix(".archipelago") + "_Spoiler.txt"
                if spoiler in archive.namelist():
                    with archive.open(spoiler) as f:
                        match = re.search(rb"\bSeed:\s*(\d+)\s*$", f.readline(1024))
                    if match:
                        original = int(match[1])
                        if seed is not None and original != seed:
                            raise ValueError("The supplied seed disagrees with the archive's seed.")
                        seed = original
                with archive.open(member) as src, (stage / "world").open("xb") as dst:
                    shutil.copyfileobj(src, dst)
            patches = extract_player_files(game_path, stage / "patches", slots)
        else:
            shutil.copyfile(game_path, stage / "world")
            (stage / "patches").mkdir()
            patches = []
        if save_path:
            shutil.copyfile(save_path, stage / "save")
        else:
            save_apsave(stage / "save", old_save)

        reserved = {p.name.casefold() for p in players_dir.iterdir()}
        for name, doc in found.items():
            if name in staged:
                if staged[name] != _extract_game_name(doc):
                    raise ValueError(f"A different game is already staged for {name}.")
                continue
            safe = "".join(c if c.isalnum() or c in "-_" else "_" for c in name)
            if re.fullmatch(r"(?i:con|prn|aux|nul|com[1-9]|lpt[1-9])", safe):
                safe = "_" + safe
            filename = f"{safe}.yaml"
            n = 1
            while filename.casefold() in reserved:
                n += 1
                filename = f"{safe}_{n}.yaml"
            reserved.add(filename.casefold())
            targets[filename] = players_dir / filename
            (stage / filename).write_text(
                yaml.safe_dump(doc, sort_keys=False, allow_unicode=True), encoding="utf-8"
            )

        meta = {
            "epoch": 1,
            "seed": seed,
            "seed_name": multidata.get("seed_name"),
            "imported_from": str(game_path),
            "players": {
                name: {"game": game, "player_seed": seed, "yaml": found[name]}
                for name, game in slots.values()
            },
            "history": [{"epoch": 1, "event": "import", "players": list(found)}],
        }
        save_meta(stage / "meta", meta)
        if md.exists() or sv.exists() or meta_path.exists() or (
            targets["patches"].is_dir() and any(targets["patches"].iterdir())
        ):
            backups = out_dir / "backups"
            backups.mkdir(exist_ok=True)
            backup = Path(tempfile.mkdtemp(prefix="pre_import_", dir=backups))
            backup_session_files(backup, md, sv, meta_path)
            if targets["patches"].is_dir():
                shutil.copytree(targets["patches"], backup / "patches", symlinks=True)
        _publish_staged(stage, targets)

    return {
        "epoch": 1,
        "seed_name": meta["seed_name"],
        "multidata": str(md),
        "save": str(sv),
        "patches": [{"file": p["file"], "path": str(targets["patches"] / p["file"])} for p in patches],
        "players": [{"name": n, "game": g} for n, g in slots.values()],
        "warnings": [] if seed is not None else [
            "Hosting is available. Cog-Swap requires the original generation seed. "
            "Use an AP ZIP containing its spoiler header or acs import --seed."
        ],
    }
