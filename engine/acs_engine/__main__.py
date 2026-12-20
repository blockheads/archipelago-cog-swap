"""JSON CLI entrypoint for the host-side `acs_engine` invoked by the Rust `acs` binary."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from . import desktop
from .ap_loader import ArchipelagoEnv
from .rebalance import generate_initial_seed, import_existing_game, run_cog_swap
from .state import inspect_session


def _cmd_inspect(args: argparse.Namespace) -> dict:
    env = ArchipelagoEnv(Path(args.ap_root)) if args.ap_root else None
    if env is not None:
        env.load()
    save_path = Path(args.save) if args.save else None
    return inspect_session(Path(args.multidata), save_path=save_path, env=env)


def _cmd_generate(args: argparse.Namespace) -> dict:
    return generate_initial_seed(
        ap_root=Path(args.ap_root),
        players_dir=Path(args.players_dir),
        out_dir=Path(args.out_dir),
        meta_path=Path(args.meta),
        seed=args.seed,
    )


def _cmd_cog_swap(args: argparse.Namespace) -> dict:
    return run_cog_swap(
        ap_root=Path(args.ap_root),
        multidata_path=Path(args.multidata),
        save_path=Path(args.save) if args.save else None,
        players_dir=Path(args.players_dir),
        out_dir=Path(args.out_dir),
        meta_path=Path(args.meta),
        dry_run=args.dry_run,
        seed=args.seed,
    )


def _cmd_import(args: argparse.Namespace) -> dict:
    return import_existing_game(
        game_path=Path(args.game),
        seed=args.seed,
        save_path=Path(args.save) if args.save else None,
        yaml_dirs=[Path(d) for d in args.yaml_dir],
        players_dir=Path(args.players_dir),
        out_dir=Path(args.out_dir),
        meta_path=Path(args.meta),
    )


def _cmd_templates(args: argparse.Namespace) -> dict:
    ap_root = Path(args.ap_root)
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    env = ArchipelagoEnv(ap_root)
    if not env.load():
        raise RuntimeError(f"Could not import Archipelago from {ap_root}")
    from Options import generate_yaml_templates  # type: ignore

    generate_yaml_templates(str(out_dir))
    files = sorted(p.name for p in out_dir.glob("*.yaml"))
    return {"out_dir": str(out_dir), "count": len(files), "files": files}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="acs_engine", description="Archipelago Cog Swap Engine")
    sub = parser.add_subparsers(dest="command", required=True)

    job = sub.add_parser("desktop")
    job.add_argument("action", choices=("generate", "preview", "swap"))
    for flag in ("ap-root", "workspace", "recovery", "engine"):
        job.add_argument("--" + flag, required=True)
    job.add_argument("--seed", type=int)
    job.set_defaults(func=desktop.run)

    p_ins = sub.add_parser("inspect")
    p_ins.add_argument("--ap-root", default=None)
    p_ins.add_argument("--multidata", required=True)
    p_ins.add_argument("--save", default=None)
    p_ins.set_defaults(func=_cmd_inspect)

    p_gen = sub.add_parser("generate")
    p_gen.add_argument("--ap-root", required=True)
    p_gen.add_argument("--players-dir", required=True)
    p_gen.add_argument("--out-dir", required=True)
    p_gen.add_argument("--meta", required=True)
    p_gen.add_argument("--seed", type=int, default=None)
    p_gen.set_defaults(func=_cmd_generate)

    p_swap = sub.add_parser("cog-swap")
    p_swap.add_argument("--ap-root", required=True)
    p_swap.add_argument("--multidata", required=True)
    p_swap.add_argument("--save", default=None)
    p_swap.add_argument("--players-dir", required=True)
    p_swap.add_argument("--out-dir", required=True)
    p_swap.add_argument("--meta", required=True)
    p_swap.add_argument("--dry-run", action="store_true")
    p_swap.add_argument("--seed", type=int, default=None)
    p_swap.set_defaults(func=_cmd_cog_swap)

    p_imp = sub.add_parser("import")
    p_imp.add_argument("--game", required=True)
    p_imp.add_argument("--seed", type=int, default=None)
    p_imp.add_argument("--save", default=None)
    p_imp.add_argument("--yaml-dir", action="append", default=[])
    p_imp.add_argument("--players-dir", required=True)
    p_imp.add_argument("--out-dir", required=True)
    p_imp.add_argument("--meta", required=True)
    p_imp.set_defaults(func=_cmd_import)

    p_tpl = sub.add_parser("templates")
    p_tpl.add_argument("--ap-root", required=True)
    p_tpl.add_argument("--out-dir", required=True)
    p_tpl.set_defaults(func=_cmd_templates)

    args = parser.parse_args(argv)
    try:
        result = args.func(args)
        print(json.dumps({"ok": True, "result": result}))
        return 0
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc), "type": type(exc).__name__}))
        return 1


if __name__ == "__main__":
    sys.exit(main())
