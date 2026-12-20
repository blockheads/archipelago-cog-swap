"""Recognize, safely extract and route Archipelago player outputs."""

from __future__ import annotations

import json
import os
import re
import shutil
import stat
import zipfile
from pathlib import Path

Slots = dict[int, tuple[str, str]]

# APPlayerContainer files embed a numeric slot. Names in filenames are lossy
# (Blue Fox -> Blue_Fox) and some worlds append a timestamp or version.
_AP_SLOT = re.compile(r"^(?:AP[_-].+?[_-])?P([1-9][0-9]*)(?=[_.-]|$)", re.IGNORECASE)
_DATA_SUFFIXES = {".json", ".txt", ".yaml", ".yml", ".csv", ".xml", ".dat"}
_RESERVED = re.compile(r"^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)", re.IGNORECASE)


def slot_file_key(name: str) -> str:
    """Normalize AP's file-safe spelling for legacy files without a numeric slot."""
    return re.sub(r'[\\:<>"|?*]', "", name.strip()).replace(" ", "_").casefold()


def player_file_candidate(relative: str) -> bool:
    """Only portable relative paths and known player payloads can leave the host."""
    parts = relative.split("/")
    if len(relative.encode("utf-8")) > 2048 or any(
        not part
        or part.startswith(".")
        or part.endswith((" ", "."))
        or _RESERVED.match(part)
        or re.search(r'[\\:<>"|?*\x00-\x1f\x7f]', part)
        for part in parts
    ):
        return False
    lower = relative.casefold()
    if re.search(r"(?:^|[/_. -])(?:spoilers?|logs?|multidata|datapackage)(?:[/_. -]|$)", lower):
        return False
    path = Path(lower)
    if path.stem in {"host", "application", "archipelago", "session_meta", "requirements"}:
        return False
    ext = path.suffix
    return ext in _DATA_SUFFIXES | {".zip"} or (
        ext
        not in {
            ".apworld",
            ".apsave",
            ".app",
            ".apk",
            ".apks",
            ".apng",
            ".appx",
            ".aplib",
            ".application",
            ".appinstaller",
            ".applescript",
            ".appimage",
            ".appxbundle",
        }
        and re.fullmatch(r"\.ap[a-z0-9_]+", ext) is not None
    )


def player_file_owner(relative: str, path: Path, slots: Slots) -> int | None:
    """Resolve both old sessions and freshly generated files by the same rules."""
    if not player_file_candidate(relative):
        return None
    hints = {int(m[1]) for part in relative.split("/") if (m := _AP_SLOT.match(part))}
    ext = path.suffix.lower()
    manifest = None
    names = []
    if ext == ".zip" and not zipfile.is_zipfile(path):
        return None
    if ext not in _DATA_SUFFIXES and (ext == ".zip" or zipfile.is_zipfile(path)):
        with zipfile.ZipFile(path) as package:
            names = package.namelist()
            if "archipelago.json" in names:
                if (
                    names.count("archipelago.json") != 1
                    or package.getinfo("archipelago.json").file_size > 65536
                ):
                    raise ValueError(f"Invalid Archipelago manifest in {relative}.")
                manifest = json.loads(package.read("archipelago.json"))
                if not isinstance(manifest, dict):
                    raise ValueError(f"Invalid Archipelago manifest in {relative}.")
                player = manifest.get("player")
                if type(player) is int and player > 0:
                    hints.add(player)
                elif name := manifest.get("player_name"):
                    hints.update(n for n, (p, _) in slots.items() if p == name)
    # Also support files grouped by exact player directory. Never guess from
    # a player-name prefix (e.g. Ann vs Anna) or send an anonymous ZIP to all.
    if not hints and ext != ".zip":
        owners = set(relative.split("/")[:-1]) | {path.stem}
        keys = {slot_file_key(name) for name in owners}
        hints.update(n for n, (p, _) in slots.items() if slot_file_key(p) in keys)
    if not hints:
        return None
    if len(hints) != 1:
        raise ValueError(f"Conflicting player slots in {relative}.")
    owner = hints.pop()
    if owner not in slots:
        return None
    if manifest and manifest.get("game") and manifest["game"] != slots[owner][1]:
        raise ValueError(f"Wrong game for slot {owner} in {relative}.")
    if ext == ".zip" and not manifest:
        # Legacy game ZIPs predate APPlayerContainer. Only accept AP's explicit
        # slot naming for games which actually generate a ZIP.
        expected = {
            "Factorio": {"control.lua", "info.json"},
            "Kingdom Hearts": {"item_location_map.json", "settings.json"},
            "Kingdom Hearts 2": {"mod.yml"},
        }.get(slots[owner][1])
        if not _AP_SLOT.match(path.name) or not expected or not expected.issubset(
            {Path(name).name for name in names}
        ):
            return None
    return owner


def player_files(directory: Path, slots: Slots) -> dict[str, int]:
    """Map relative paths to canonical AP slots without traversing links."""
    result = {}
    if directory.is_symlink():
        raise ValueError("The session patches directory may not be a symlink.")
    for root, dirs, names in os.walk(directory):
        base = Path(root)
        dirs[:] = [d for d in dirs if not (base / d).is_symlink()]
        for name in names:
            path = base / name
            if path.is_symlink() or not path.is_file():
                continue
            relative = path.relative_to(directory).as_posix()
            owner = player_file_owner(relative, path, slots)
            if owner is not None:
                result[relative] = owner
    return result


def extract_player_files(zip_path: Path, patches_dir: Path, slots: Slots) -> list[dict[str, str]]:
    """Stage owned player outputs, preserving subdirectories and inner containers."""
    extracted = []
    patches_dir.mkdir(parents=True, exist_ok=False)
    seen = set()
    total = 0
    with zipfile.ZipFile(zip_path) as zf:
        for member in zf.infolist():
            rel = member.filename
            if (
                member.is_dir()
                or not player_file_candidate(rel)
                or stat.S_IFMT(member.external_attr >> 16) not in {0, stat.S_IFREG}
            ):
                continue
            if rel.casefold() in seen:
                raise ValueError(f"Duplicate player output path: {rel}")
            seen.add(rel.casefold())
            total += member.file_size
            if len(seen) > 10000 or member.file_size > 512 << 20 or total > 2 << 30:
                raise ValueError("Player output archive is too large.")
            # Only write beneath a fresh staging directory. Never unpack an
            # inner AP container (Factorio and OpenKH use the original ZIP).
            dest = patches_dir / rel
            dest.parent.mkdir(parents=True, exist_ok=True)
            with zf.open(member) as src, dest.open("xb") as dst:
                shutil.copyfileobj(src, dst)
            if player_file_owner(rel, dest, slots) is None:
                dest.unlink()
                continue
            extracted.append({"file": rel, "path": str(dest)})
    return extracted
