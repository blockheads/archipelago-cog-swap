"""Reading, writing, backing up, and inspecting .archipelago (multidata) and .apsave files."""

from __future__ import annotations

import json
import os
import random
import shutil
import tempfile
import zipfile
import zlib
from pathlib import Path
from typing import Any

from .ap_loader import ArchipelagoEnv, restricted_loads, safe_dumps
from .artifacts import player_files

DEFAULT_MULTIDATA_VERSION = 3
DEFAULT_SAVE_VERSION = 2


def atomic_write_bytes(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=str(path.parent), prefix=".acs-tmp-")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_name, path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def load_multidata(path: Path, env: ArchipelagoEnv | None = None) -> tuple[int, dict[str, Any]]:
    """Loads `.archipelago` multidata directly or from inside a generated `.zip` archive."""
    raw: bytes
    if zipfile.is_zipfile(path):
        with zipfile.ZipFile(path, "r") as zf:
            members = [n for n in zf.namelist() if n.endswith(".archipelago")]
            if not members:
                raise ValueError(f"Zip archive {path} contains no .archipelago file.")
            raw = zf.read(members[0])
    else:
        raw = path.read_bytes()

    if len(raw) < 2:
        raise ValueError(f"Multidata file {path} is truncated.")

    # Archipelago prepends a 1-byte format version (typically 3) before the zlib stream.
    # Some legacy files omit the header byte and start directly with zlib magic (0x78).
    if raw[0] == 0x78 and raw[1] in (0x01, 0x5E, 0x9C, 0xDA):
        version = 0
        payload = zlib.decompress(raw)
    else:
        version = raw[0]
        payload = zlib.decompress(raw[1:])

    data = restricted_loads(payload, env=env)
    if not isinstance(data, dict):
        raise ValueError(f"Multidata in {path} did not decode to a dictionary.")
    return version, data


def save_multidata(
    path: Path,
    multidata: dict[str, Any],
    version: int = DEFAULT_MULTIDATA_VERSION,
    env: ArchipelagoEnv | None = None,
) -> None:
    compressed = zlib.compress(safe_dumps(multidata, env=env))
    blob = (bytes([version]) + compressed) if version > 0 else compressed
    atomic_write_bytes(path, blob)


def empty_apsave(multidata: dict[str, Any]) -> dict[str, Any]:
    """Creates a clean `.apsave` matching `multidata['connect_names']`."""
    connect_names = dict(multidata.get("connect_names", {}))
    location_checks: dict[tuple[int, int], set[int]] = {}
    received_items: dict[tuple[int, int], list[Any]] = {}
    hints_used: dict[tuple[int, int], int] = {}
    hints: dict[tuple[int, int], set[Any]] = {}
    client_game_state: dict[tuple[int, int], int] = {}

    for _name, (team, slot) in connect_names.items():
        key = (team, slot)
        location_checks[key] = set()
        hints_used[key] = 0
        hints[key] = set()
        client_game_state[key] = 0

    return {
        "version": DEFAULT_SAVE_VERSION,
        "connect_names": connect_names,
        "received_items": received_items,
        "hints_used": hints_used,
        "hints": hints,
        "location_checks": location_checks,
        "name_aliases": {},
        "client_game_state": client_game_state,
        "client_activity_timers": (),
        "client_connection_timers": (),
        "goal_overrides": [],
        "group_collected": {},
        "stored_data": {},
        "race_mode": 0,
        "video": False,
        "random_state": random.Random().getstate(),
    }


def load_apsave(
    path: Path | None,
    multidata: dict[str, Any],
    env: ArchipelagoEnv | None = None,
) -> dict[str, Any]:
    if path is None or not path.is_file():
        return empty_apsave(multidata)
    raw = path.read_bytes()
    payload = zlib.decompress(raw)
    data = restricted_loads(payload, env=env)
    if not isinstance(data, dict):
        raise ValueError(f"Save file {path} did not decode to a dictionary.")
    return data


def save_apsave(
    path: Path,
    savedata: dict[str, Any],
    env: ArchipelagoEnv | None = None,
) -> None:
    compressed = zlib.compress(safe_dumps(savedata, env=env))
    atomic_write_bytes(path, compressed)


def backup_session_files(
    backup_dir: Path,
    multidata_path: Path,
    save_path: Path | None,
    meta_path: Path | None = None,
) -> Path:
    backup_dir.mkdir(parents=True, exist_ok=True)
    if multidata_path.is_file():
        shutil.copy2(multidata_path, backup_dir / multidata_path.name)
    if save_path is not None and save_path.is_file():
        shutil.copy2(save_path, backup_dir / save_path.name)
    if meta_path is not None and meta_path.is_file():
        shutil.copy2(meta_path, backup_dir / meta_path.name)
    return backup_dir


def extract_slot_info(multidata: dict[str, Any]) -> dict[int, tuple[str, str]]:
    """Returns `slot_id -> (player_name, game_name)` from multidata."""
    result: dict[int, tuple[str, str]] = {}
    slot_info = multidata.get("slot_info", {})
    for slot_id, info in slot_info.items():
        sid = int(slot_id)
        if hasattr(info, "name") and hasattr(info, "game"):
            result[sid] = (str(info.name), str(info.game))
        elif isinstance(info, (tuple, list)) and len(info) >= 2:
            result[sid] = (str(info[0]), str(info[1]))
        elif isinstance(info, dict):
            result[sid] = (str(info.get("name", f"Player{sid}")), str(info.get("game", "Unknown")))
    if not result:
        # Fallback to connect_names + games if slot_info is absent.
        games = multidata.get("games", {})
        for name, (_team, slot) in multidata.get("connect_names", {}).items():
            sid = int(slot)
            result[sid] = (str(name), str(games.get(sid, "Unknown")))
    return result


def inspect_session(
    multidata_path: Path,
    save_path: Path | None = None,
    env: ArchipelagoEnv | None = None,
) -> dict[str, Any]:
    """Returns structured JSON summary of an active multiworld session."""
    _version, multidata = load_multidata(multidata_path, env=env)
    savedata = load_apsave(save_path, multidata, env=env)

    slots = extract_slot_info(multidata)
    locations_map = multidata.get("locations", {})
    loc_checks = savedata.get("location_checks", {})
    recv_items = savedata.get("received_items", {})

    players = []
    for slot_id in sorted(slots.keys()):
        name, game = slots[slot_id]
        total = len(locations_map.get(slot_id, {}))
        checked = len(loc_checks.get((0, slot_id), set()))
        received = len(
            recv_items.get((0, slot_id, True), recv_items.get((0, slot_id), []))
        )
        players.append(
            {
                "slot": slot_id,
                "name": name,
                "game": game,
                "checks_done": checked,
                "checks_total": total,
                "items_received": received,
            }
        )

    return {
        "seed_name": multidata.get("seed_name"),
        "player_count": len(players),
        "active_players": players,
        "patch_owners": player_files(multidata_path.parent / "patches", slots),
    }


def load_meta(path: Path | None) -> dict[str, Any]:
    if path is None or not path.is_file():
        return {"epoch": 1, "players": {}, "history": []}
    return json.loads(path.read_text(encoding="utf-8"))


def _json_safe(obj: Any) -> Any:
    """Normalizes YAML-parsed dicts with mixed int/bool/str keys for deterministic JSON output."""
    if isinstance(obj, dict):
        return {str(k): _json_safe(v) for k, v in obj.items()}
    if isinstance(obj, (list, tuple, set, frozenset)):
        return [_json_safe(x) for x in obj]
    return obj


def save_meta(path: Path, meta: dict[str, Any]) -> None:
    payload = json.dumps(_json_safe(meta), indent=2, sort_keys=True, default=str).encode("utf-8")
    atomic_write_bytes(path, payload)
