"""Generation-only AP world. Packaged by ACS into the temporary generator's custom_worlds.

This file runs under Archipelago, including inside packaged builds. Keep it independent
of the host Python environment. The helper is the last slot and has no checks or items.
"""

from __future__ import annotations

import json
import random
from collections import Counter, defaultdict
from copy import copy
from itertools import chain
from pathlib import Path
from typing import ClassVar

from BaseClasses import CollectionState, Region
from worlds.AutoWorld import World
from worlds.generic.Rules import add_item_rule


def _reward(item):
    return [item.code, item.player, item.flags]


class SwapWorld(World):
    game = "ACS Swap"
    hidden = True
    item_name_to_id: ClassVar[dict] = {}
    location_name_to_id: ClassVar[dict] = {}

    @classmethod
    def stage_assert_generate(cls, multiworld):
        # The generator runs in a private working directory. Progress comes
        # from the host's save, independently of the staged YAMLs.
        plan = json.loads(Path("acs_plan.json").read_text(encoding="utf-8"))
        if multiworld.groups:
            raise ValueError("Cog-Swap cannot preserve item link groups.")
        if list(multiworld.player_name.values()) != plan["names"]:
            raise ValueError("Archipelago rolled different player names or slot order.")
        helper = multiworld.worlds[multiworld.players]
        helper.plan = plan
        for data in plan["continuing"]:
            player = data["slot"]
            world = multiworld.worlds[player]
            if world.game != data["game"]:
                raise ValueError(f"The rolled game changed for {world.player_name}.")
            if data["rng_slot"] != player:
                # AP 0.6.x seeds World.random with one 64-bit draw per slot.
                # The host also verifies the actual layout, slot data and patches.
                rng = random.Random(multiworld.seed)
                for _ in range(data["rng_slot"]):
                    world_seed = rng.getrandbits(64)
                world.random.seed(world_seed)

    def create_regions(self):
        self.multiworld.regions.append(Region("Menu", self.player, self.multiworld))
        self.multiworld.completion_condition[self.player] = lambda state: True

    @classmethod
    def stage_pre_fill(cls, multiworld):
        # Run after each game's own pre_fill. Never extract an item from a
        # location, even if it is addressable, unlocked or looks like filler.
        helper = multiworld.worlds[multiworld.players]
        helper.prepare_fill()

    def prepare_fill(self):
        mw = self.multiworld
        pool = defaultdict(list)
        filler = {}
        for item in mw.itempool:
            pool[item.player, item.code, item.flags].append(item)
            if item.flags == 0 and item.code is not None:
                filler[item.player, item.code] = item
        taken = set()
        self.extra = defaultdict(list)
        self.checked = []
        self.remote_only = set()
        self.filler_added = 0

        def take(reward, player_name):
            candidates = pool[reward[1], reward[0], reward[2]]
            if not candidates:
                # A previous swap may have padded this pool. Only recreate
                # filler that this world actually put into the free pool.
                if reward[2] == 0 and (reward[1], reward[0]) in filler:
                    self.filler_added += 1
                    return copy(filler[reward[1], reward[0]])
                raise ValueError(
                    f"Cannot match a previously delivered item for {player_name} "
                    "in the generator's free item pool."
                )
            item = candidates.pop()
            taken.add(id(item))
            return item

        for data in self.plan["continuing"]:
            player = data["slot"]
            name = mw.player_name[player]
            locations = {
                loc.address: loc for loc in mw.get_locations(player) if type(loc.address) is int
            }
            original = data["locations"]
            if set(locations) != {int(address) for address in original}:
                raise ValueError(
                    f"Generated checks changed for {name}. Cannot use this layout with the live game."
                )
            checked = set(data["checked"])
            for address, loc in locations.items():
                reward = original[str(address)]
                if loc.item is not None and _reward(loc.item) != reward:
                    raise ValueError(
                        f"A fixed placement changed for {name} at {loc.name}. "
                        "Cannot safely continue this world."
                    )
                if address in checked:
                    self.checked.append(loc)
                # XD's patch records every local Bag item by location.
                # Preserve that mapping, including which checks are remote.
                is_xd = data["game"] == "Pokemon XD Gale of Darkness"
                local = reward is not None and reward[1] == player
                if is_xd and not local:
                    add_item_rule(loc, lambda item, p=player: item.player != p)
                    self.remote_only.add(loc)
                if address not in checked and not (is_xd and local):
                    continue
                if reward is None:
                    # A client that handles local items itself cannot replay
                    # a completed check. Allow only remote rewards or filler.
                    add_item_rule(loc, lambda item, p=player: item.player != p or item.filler)
                elif loc.item is None:
                    item = take(reward, mw.player_name[reward[1]])
                    if not loc.can_fill(mw.state, item, check_access=False):
                        raise ValueError(
                            f"A checked placement is no longer legal for {name} at {loc.name}."
                        )
                    loc.place_locked_item(item)

            # Items already delivered by former players have no source location
            # in this roster. Simulate them as starting inventory only during
            # generation. Their real copy stays at its original received index.
            for reward in data["extra"]:
                item = take(reward, name)
                mw.push_precollected(item)
                self.extra[player].append(item.code)

        mw.itempool[:] = [item for item in mw.itempool if id(item) not in taken]
        # Never call World.create_filler here. Its default can choose any
        # registered ID (including victory), and advancing world.random can
        # change a continuing game's patch. Use only real free filler.
        padding = sum(map(len, self.extra.values())) - self.filler_added
        templates = [it for it in filler.values() if it.player in self.extra] or list(filler.values())
        if padding < 0 or (padding and not templates):
            raise ValueError("No free filler available to replace previously delivered items.")
        for index in range(padding):
            item = copy(templates[index % len(templates)])
            item.location = None
            mw.itempool.append(item)
            self.filler_added += 1
        self.fixed = {
            loc: _reward(loc.item) for loc in mw.get_filled_locations() if type(loc.address) is int
        }
        if self.plan["fill_seed"] is not None:
            mw.random.seed(self.plan["fill_seed"])

    def fill_hook(self, progitempool, usefulitempool, filleritempool, fill_locations):
        # AP tries the first legal location in this shuffled list. If it uses
        # too many flexible checks early, items that must go abroad can be
        # stranded. Defer just the capacity they need, preserving AP's shuffle
        # elsewhere. AP still controls every placement and accessibility rule.
        restricted = Counter(loc.player for loc in fill_locations if loc in self.remote_only)
        if not restricted:
            return
        pending = Counter(it.player for it in chain(progitempool, usefulitempool, filleritempool))
        # Two patched worlds can accept one another's items.
        total = sum(restricted.values())
        player = max(restricted, key=lambda p: pending[p] + restricted[p])
        needed = pending[player] - (total - restricted[player])
        if needed > 0:
            flexible = [loc for loc in fill_locations if loc not in self.remote_only]
            if needed > len(flexible):
                raise ValueError(
                    f"{self.multiworld.player_name[player]}'s patch requires remote rewards. "
                    "The other games have too few open checks for this player's items. "
                    "Try adding the new game in the same swap as the departure."
                )
            deferred = set(flexible[-needed:])
            fill_locations.sort(key=deferred.__contains__)

    def pre_output(self):
        mw = self.multiworld
        for loc, reward in self.fixed.items():
            if loc.item is None or _reward(loc.item) != reward:
                raise ValueError(f"Generator moved a protected item at {loc}.")
        state = CollectionState(mw)
        for loc in self.checked:
            state.collect(loc.item, True, loc)
        if not mw.can_beat_game(starting_state=state):
            raise ValueError("Cog-Swap cannot reach every goal from the saved inventory.")
        # Verify the exact solved table after all games' modify_multidata
        # hooks, including placements made after pre_fill.
        self.result = {
            "placements": [
                [loc.player, loc.address, _reward(loc.item)]
                for loc in mw.get_filled_locations()
                if type(loc.address) is int
            ],
            "extra": {str(p): items for p, items in self.extra.items()},
            "filler_added": self.filler_added,
        }

    def fill_slot_data(self):
        return self.result
