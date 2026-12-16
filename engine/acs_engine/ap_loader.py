"""Generic Archipelago / MultiworldGG module loader and safe restricted unpickler."""

from __future__ import annotations

import io
import os
import pickle
import sys
from pathlib import Path
from typing import Any, NamedTuple


class FallbackNetworkItem(NamedTuple):
    item: int
    location: int
    player: int
    flags: int = 0


class FallbackHint(NamedTuple):
    receiving_player: int
    finding_player: int
    location: int
    item: int
    found: bool
    entrance: str = ""
    item_flags: int = 0
    status: int = 0


class FallbackNetworkSlot(NamedTuple):
    name: str
    game: str
    type: int = 1
    group_members: tuple[int, ...] = ()


class _FallbackRestrictedUnpickler(pickle.Unpickler):
    """Restricted unpickler for reading .archipelago / .apsave outside a full AP checkout."""

    _ALLOWED: dict[tuple[str, str], Any] = {
        ("builtins", "set"): set,
        ("builtins", "frozenset"): frozenset,
        ("builtins", "slice"): slice,
        ("NetUtils", "NetworkItem"): FallbackNetworkItem,
        ("NetUtils", "Hint"): FallbackHint,
        ("NetUtils", "NetworkSlot"): FallbackNetworkSlot,
        ("NetUtils", "SlotType"): int,
        ("NetUtils", "HintStatus"): int,
        ("NetUtils", "ClientStatus"): int,
        ("acs_engine.ap_loader", "FallbackNetworkItem"): FallbackNetworkItem,
        ("acs_engine.ap_loader", "FallbackHint"): FallbackHint,
        ("acs_engine.ap_loader", "FallbackNetworkSlot"): FallbackNetworkSlot,
    }

    def find_class(self, module: str, name: str) -> Any:
        key = (module, name)
        if key in self._ALLOWED:
            return self._ALLOWED[key]
        raise pickle.UnpicklingError(f"Global '{module}.{name}' is forbidden in restricted_loads")


class ArchipelagoEnv:
    """Loaded handle to a host's Archipelago/MultiworldGG Python modules."""

    def __init__(self, ap_root: Path) -> None:
        self.ap_root = ap_root.resolve()
        self.available = False
        self.Utils: Any = None
        self.NetUtils: Any = None
        self.BaseClasses: Any = None
        self.Fill: Any = None
        self.Main: Any = None
        self.Generate: Any = None
        self.worlds: Any = None

    def load(self) -> bool:
        if not self.ap_root.is_dir():
            return False
        root_str = str(self.ap_root)
        if root_str not in sys.path:
            sys.path.insert(0, root_str)
        # Ensure Archipelago resolves relative custom_worlds / host.yaml from ap_root.
        os.environ.setdefault("ARCHIPELAGO_ROOT", root_str)
        try:
            import BaseClasses  # type: ignore
            import Fill  # type: ignore
            import Generate  # type: ignore
            import Main  # type: ignore
            import NetUtils  # type: ignore
            import Utils  # type: ignore
            import worlds  # type: ignore

            self.Utils = Utils
            self.NetUtils = NetUtils
            self.BaseClasses = BaseClasses
            self.Fill = Fill
            self.Main = Main
            self.Generate = Generate
            self.worlds = worlds
            self.available = True
            return True
        except Exception:
            self.available = False
            return False


def make_network_item(
    env: ArchipelagoEnv | None,
    item: int,
    location: int,
    player: int,
    flags: int = 0,
) -> Any:
    if env is not None and env.available and hasattr(env.NetUtils, "NetworkItem"):
        return env.NetUtils.NetworkItem(item, location, player, flags)
    return FallbackNetworkItem(item, location, player, flags)


def make_network_slot(
    env: ArchipelagoEnv | None,
    name: str,
    game: str,
    slot_type: int = 1,
    group_members: tuple[int, ...] = (),
) -> Any:
    if env is not None and env.available and hasattr(env.NetUtils, "NetworkSlot"):
        st = env.NetUtils.SlotType(slot_type) if hasattr(env.NetUtils, "SlotType") else slot_type
        return env.NetUtils.NetworkSlot(name, game, st, list(group_members))
    return FallbackNetworkSlot(name, game, slot_type, group_members)


def restricted_loads(data: bytes, env: ArchipelagoEnv | None = None) -> Any:
    if env is not None and env.available and hasattr(env.Utils, "restricted_loads"):
        return env.Utils.restricted_loads(data)
    return _FallbackRestrictedUnpickler(io.BytesIO(data)).load()


def safe_dumps(obj: Any, env: ArchipelagoEnv | None = None) -> bytes:
    if env is not None and env.available and hasattr(env.Utils, "restricted_dumps"):
        return env.Utils.restricted_dumps(obj)
    return pickle.dumps(obj, protocol=4)
