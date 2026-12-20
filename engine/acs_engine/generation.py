"""Run the host's normal Archipelago generator for both initial seeds and swaps."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path
from typing import Any

import yaml

HELPER_GAME = "ACS Swap"
HELPER_NAME = "ACSSwapHelper"


def _generator(ap_root: Path) -> Path:
    for name in (
        "Generate.py",
        "MultiworldGGGenerate.exe",
        "MultiworldGGGenerate",
        "ArchipelagoGenerate.exe",
        "ArchipelagoGenerate",
    ):
        path = ap_root / name
        if path.is_file():
            return path
    raise RuntimeError(f"No Archipelago or MultiworldGG generator found in {ap_root}.")


def run_generator(ap_root: Path, players: Path, output: Path, seed: int) -> Path:
    generator = _generator(ap_root.resolve())
    command = [sys.executable, str(generator)] if generator.suffix == ".py" else [str(generator)]
    output.mkdir(parents=True, exist_ok=True)
    proc = subprocess.run(
        [
            *command,
            "--player_files_path",
            str(players.resolve()),
            "--outputpath",
            str(output.resolve()),
            "--seed",
            str(seed),
        ],
        cwd=str(ap_root),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        errors="replace",
        check=False,
    )
    if proc.returncode:
        detail = (proc.stderr or proc.stdout or "").strip()
        lines = detail.splitlines()
        # Frozen AP may append a full spoiler listing or a failed console
        # prompt after the useful explanation. Show the original error.
        for line in reversed(lines):
            if line.startswith(("ValueError: ", "Fill.FillError: ", "FillError: ")):
                raise RuntimeError(f"{generator.name} failed. {line.split(': ', 1)[1]}")
        tail = "\n".join(lines[-15:])
        raise RuntimeError(f"{generator.name} failed (exit {proc.returncode}):\n{tail}")
    zips = list(output.glob("*.zip"))
    if len(zips) != 1:
        raise RuntimeError(f"Expected one new Archipelago archive, found {len(zips)}.")
    return zips[0]


def _link_or_copy(source: Path, dest: Path) -> None:
    """Share read-only runtime assets, falling back to a copy on Windows."""
    try:
        dest.symlink_to(source, target_is_directory=source.is_dir())
    except OSError:
        if source.is_dir():
            shutil.copytree(source, dest)
        else:
            shutil.copy2(source, dest)


def _copy_world_data(source: Path, dest: Path) -> None:
    """Worlds can store and update game resources under AP's user directory."""
    for folder, dirs, files in os.walk(source):
        base = Path(folder)
        dirs[:] = [name for name in dirs if not name.startswith(".") and not (base / name).is_symlink()]
        resources = [
            name for name in files
            if name.lower().endswith((".json", ".txt", ".csv", ".xml"))
            and not (base / name).is_symlink()
        ]
        if not resources:
            continue
        target = dest / base.relative_to(source)
        target.mkdir(parents=True, exist_ok=True)
        # Empty sibling directories can indicate that a world has already
        # initialized its data layout.
        for name in dirs:
            (target / name).mkdir(exist_ok=True)
        for name in resources:
            shutil.copy2(base / name, target / name)


def generate_swap(
    ap_root: Path, staging: Path, documents: list[dict[str, Any]], plan: dict[str, Any], seed: int
) -> Path:
    """Give this generator alone a temporary APWorld. Never install it in the host pack."""
    ap_root = ap_root.resolve()
    runtime = staging / "generator"
    runtime.mkdir()
    generator = _generator(ap_root)
    # Copy the executable itself so frozen AP resolves its user directory
    # here. The game's ordinary libs, data and optional ROMs remain read-only.
    shutil.copy2(generator, runtime / generator.name)
    for source in ap_root.iterdir():
        if source.name == generator.name:
            continue
        if source.name in {"host.yaml", "application.yaml", "requirements.txt"} or (
            source.is_file() and source.suffix.lower() == ".json"
        ):
            shutil.copy2(source, runtime / source.name)
        elif source.name in {"lib", "data", "share", "worlds", "apmw", "rule_builder"} or (
            source.is_file()
            and source.suffix.lower()
            in {
                ".py",
                ".dll",
                ".pyd",
                ".so",
                ".sfc",
                ".smc",
                ".nes",
                ".gb",
                ".gbc",
                ".gba",
                ".z64",
                ".n64",
                ".v64",
            }
        ):
            _link_or_copy(source, runtime / source.name)
        elif (
            source.is_dir()
            and not source.is_symlink()
            and not source.name.startswith(".")
            and source.name.casefold()
            not in {"custom_worlds", "players", "logs", "output", "backups", "saves", "acs_patches", "acs_templates"}
            and not runtime.is_relative_to(source)
        ):
            _copy_world_data(source, runtime / source.name)
    custom = runtime / "custom_worlds"
    custom.mkdir()
    for world in (ap_root / "custom_worlds").glob("*.apworld"):
        if world.name.casefold() != "acs_swap.apworld":
            _link_or_copy(world, custom / world.name)
    with zipfile.ZipFile(custom / "acs_swap.apworld", "w") as package:
        package.write(Path(__file__).with_name("swap_world.py"), "acs_swap/__init__.py")
        package.writestr(
            "acs_swap/archipelago.json",
            json.dumps(
                {
                    "game": HELPER_GAME,
                    "world_version": "0.1.0",
                    "version": 7,
                    "compatible_version": 7,
                }
            ),
        )
    (runtime / "acs_plan.json").write_text(json.dumps(plan), encoding="utf-8")

    players = staging / "Players"
    players.mkdir()
    helper = {"name": HELPER_NAME, "game": HELPER_GAME, HELPER_GAME: {}}
    for index, doc in enumerate([*documents, helper], start=1):
        # Archipelago assigns slots in filename order. Keep existing slot numbers
        # when possible, regardless of the filenames of newly uploaded YAMLs.
        (players / f"{index:06}.yaml").write_text(
            yaml.safe_dump(doc, sort_keys=False, allow_unicode=True), encoding="utf-8"
        )
    return run_generator(runtime, players, staging / "output", seed)
