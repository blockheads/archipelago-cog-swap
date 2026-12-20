"""Run a reviewed Desktop job using a disposable, room-specific AP installation."""

from __future__ import annotations

import json
import shutil
import tempfile
from pathlib import Path

import yaml

from . import __version__
from .generation import _generator, _link_or_copy
from .rebalance import generate_initial_seed, load_player_yamls, run_cog_swap
from .state import extract_slot_info, inspect_session, load_apsave, load_multidata


def runtime(ap: Path, dest: Path, inputs: Path) -> None:
    """Only borrow the local generator and runtime. Never load unrelated local worlds."""
    generator = _generator(ap)
    dest.mkdir()
    shutil.copy2(generator, dest / generator.name)
    for source in ap.iterdir():
        if source == generator:
            continue
        if source.name in {
            "lib",
            "data",
            "share",
            "worlds",
            "apmw",
            "rule_builder",
            "manifest.json",
            "icon.png",
            "requirements.txt",
        } or (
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
            _link_or_copy(source, dest / source.name)
    # Portable settings are deliberately a small, versioned allowlist.
    options = json.loads((inputs / "settings.json").read_text(encoding="utf-8"))
    if options != {"sm64_auto_update": False}:
        raise ValueError("Unsupported portable generation settings.")
    (dest / "host.yaml").write_text(
        yaml.safe_dump(
            {"sm64hacks_options": {"auto_update": False, "ut_update": False}}
        ),
        encoding="utf-8",
    )
    for item in inputs.iterdir():
        if item.is_dir():
            shutil.copytree(item, dest / item.name)
    (dest / "custom_worlds").mkdir(exist_ok=True)


def run(args) -> dict:
    work, ap = Path(args.workspace), Path(args.ap_root).resolve()
    world, save = work / "current.archipelago", work / "current.apsave"
    meta, players = work / "session_meta.json", work / "Players"
    if args.engine != __version__:
        raise ValueError("The configured ACS engine does not match this desktop.")
    specs = load_player_yamls(players)
    roster = {p.yaml_path.name: [p.name, p.game] for p in specs}
    if (
        not specs
        or len(roster) != len(specs)
        or roster != json.loads((work / "review.json").read_text(encoding="utf-8"))
    ):
        raise ValueError(
            "Roster differs from review. Use one named player and game per YAML."
        )
    if args.action != "generate":
        _, md = load_multidata(world)
        if (
            not save.is_file()
            or load_apsave(save, md).get("connect_names") != md["connect_names"]
        ):
            raise ValueError("The save does not match the current world's connections.")
        manifest = json.loads((work / "manifest.json").read_text(encoding="utf-8"))
        old = {s["slot"]: (s["name"], s["game"]) for s in manifest["slots"]}
        if (
            extract_slot_info(md) != old
            or md["seed_name"] != manifest["seed_name"]
            or inspect_session(world, save)["patch_owners"] != manifest["patch_owners"]
        ):
            raise ValueError(
                "The archive, slots or prior patches do not match this world."
            )

    with tempfile.TemporaryDirectory(prefix="acs-runtime-") as tmp:
        root = Path(tmp) / "ap"
        runtime(ap, root, work / "inputs")
        if args.action == "generate":
            report = generate_initial_seed(
                root, players, work, meta, args.seed, recovery=Path(args.recovery)
            )
        else:
            report = run_cog_swap(
                root,
                world,
                save,
                players,
                work,
                meta,
                dry_run=args.action == "preview",
                recovery=Path(args.recovery),
            )
    if args.action == "preview":
        return {"report": report}
    inspection = inspect_session(world, save)
    if sorted([p["name"], p["game"]] for p in inspection["active_players"]) != sorted(
        roster.values()
    ):
        raise ValueError(
            "The generated roster does not match all reviewed players and games."
        )
    return {"report": report, "inspection": inspection}
