"""Generic Archipelago / MultiworldGG module loader and safe restricted unpickler."""

from __future__ import annotations

import enum
import io
import os
import pickle
import sys
import types
from pathlib import Path
from typing import Any, NamedTuple


class FallbackSlotType(enum.IntEnum):
    spectator = 0
    player = 1
    group = 2


class FallbackHintStatus(enum.IntEnum):
    HINT_UNSPECIFIED = 0
    HINT_NO_PRIORITY = 10
    HINT_AVOID = 20
    HINT_PRIORITY = 30
    HINT_FOUND = 40


class FallbackClientStatus(enum.IntEnum):
    CLIENT_UNKNOWN = 0
    CLIENT_CONNECTED = 5
    CLIENT_READY = 10
    CLIENT_PLAYING = 20
    CLIENT_GOAL = 30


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
        ("NetUtils", "SlotType"): FallbackSlotType,
        ("NetUtils", "HintStatus"): FallbackHintStatus,
        ("NetUtils", "ClientStatus"): FallbackClientStatus,
        ("acs_engine.ap_loader", "FallbackNetworkItem"): FallbackNetworkItem,
        ("acs_engine.ap_loader", "FallbackHint"): FallbackHint,
        ("acs_engine.ap_loader", "FallbackNetworkSlot"): FallbackNetworkSlot,
        ("acs_engine.ap_loader", "FallbackSlotType"): FallbackSlotType,
        ("acs_engine.ap_loader", "FallbackHintStatus"): FallbackHintStatus,
        ("acs_engine.ap_loader", "FallbackClientStatus"): FallbackClientStatus,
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


def _build_compat_netutils() -> types.ModuleType:
    """Creates a minimal NetUtils shim so pickled files use real `NetUtils.*` globals."""
    mod = types.ModuleType("NetUtils")

    class SlotType(enum.IntEnum):
        spectator = 0
        player = 1
        group = 2

    class HintStatus(enum.IntEnum):
        HINT_UNSPECIFIED = 0
        HINT_NO_PRIORITY = 10
        HINT_AVOID = 20
        HINT_PRIORITY = 30
        HINT_FOUND = 40

    class ClientStatus(enum.IntEnum):
        CLIENT_UNKNOWN = 0
        CLIENT_CONNECTED = 5
        CLIENT_READY = 10
        CLIENT_PLAYING = 20
        CLIENT_GOAL = 30

    class NetworkItem(NamedTuple):
        item: int
        location: int
        player: int
        flags: int = 0

    class Hint(NamedTuple):
        receiving_player: int
        finding_player: int
        location: int
        item: int
        found: bool
        entrance: str = ""
        item_flags: int = 0
        status: int = 0

    class NetworkSlot(NamedTuple):
        name: str
        game: str
        type: SlotType = SlotType.player
        group_members: list[int] = []  # type: ignore[assignment]

    for cls in (SlotType, HintStatus, ClientStatus, NetworkItem, Hint, NetworkSlot):
        cls.__module__ = "NetUtils"
        cls.__qualname__ = cls.__name__
        setattr(mod, cls.__name__, cls)
    return mod


def _convert_for_compat(obj: Any, netutils: types.ModuleType) -> Any:
    if isinstance(obj, FallbackNetworkItem):
        return netutils.NetworkItem(obj.item, obj.location, obj.player, obj.flags)
    if isinstance(obj, FallbackHint):
        status = obj.status
        if isinstance(status, (int, FallbackHintStatus)):
            try:
                status = netutils.HintStatus(int(status))
            except ValueError:
                status = int(status)
        return netutils.Hint(
            obj.receiving_player,
            obj.finding_player,
            obj.location,
            obj.item,
            obj.found,
            obj.entrance,
            obj.item_flags,
            status,
        )
    if isinstance(obj, FallbackNetworkSlot):
        st = netutils.SlotType(int(obj.type))
        return netutils.NetworkSlot(obj.name, obj.game, st, list(obj.group_members))
    if isinstance(obj, FallbackSlotType):
        return netutils.SlotType(int(obj))
    if isinstance(obj, FallbackHintStatus):
        return netutils.HintStatus(int(obj))
    if isinstance(obj, FallbackClientStatus):
        return netutils.ClientStatus(int(obj))
    if isinstance(obj, dict):
        return {
            _convert_for_compat(k, netutils): _convert_for_compat(v, netutils)
            for k, v in obj.items()
        }
    if isinstance(obj, list):
        return [_convert_for_compat(x, netutils) for x in obj]
    if isinstance(obj, tuple):
        return tuple(_convert_for_compat(x, netutils) for x in obj)
    if isinstance(obj, set):
        return {_convert_for_compat(x, netutils) for x in obj}
    if isinstance(obj, frozenset):
        return frozenset(_convert_for_compat(x, netutils) for x in obj)
    return obj


def safe_dumps(obj: Any, env: ArchipelagoEnv | None = None) -> bytes:
    if env is not None and env.available and hasattr(env.Utils, "restricted_dumps"):
        return env.Utils.restricted_dumps(obj)
    if "NetUtils" in sys.modules:
        return pickle.dumps(obj, protocol=4)
    compat = _build_compat_netutils()
    converted = _convert_for_compat(obj, compat)
    sys.modules["NetUtils"] = compat
    try:
        return pickle.dumps(converted, protocol=4)
    finally:
        sys.modules.pop("NetUtils", None)
