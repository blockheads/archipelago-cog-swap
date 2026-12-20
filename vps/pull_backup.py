"""Pull a verified, private, offline copy using the owner's existing SSH configuration."""

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import tempfile
import time
import uuid
from pathlib import Path, PurePosixPath

# No ACS process is needed. Refuse an incomplete transaction or a concurrent
# deployment. The second inventory also catches autosaves and new submissions.
INVENTORY = """
import fcntl, hashlib, json, sys
from pathlib import Path
root = Path(sys.argv[1])
session = root / "game"
with (session / ".acs-job.lock").open("a") as lock:
    fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
    if (session / ".acs-transaction.json").exists():
        sys.exit("Room transaction pending. Try again after recovery.")
    files = [session / n for n in ("current.archipelago", "current.apsave", "session_meta.json")]
    for folder in ("Players", "patches"):
        files.extend(p for p in (session / folder).rglob("*") if p.is_file())
    ap = root / "acs/ap"
    for path in ap.rglob("*"):
        rel = path.relative_to(ap)
        if any(s.startswith(".") for s in rel.parts) or rel.parts[0] in ("Players", "logs", "lib", "data", "share"):
            continue
        if path.is_file() and (rel.name == "host.yaml" or path.suffix.lower() in (".apworld", ".json", ".xml", ".csv", ".txt")):
            files.append(path)
    manifest = {}
    for p in files:
        if p.is_symlink() or p.resolve() != p:
            sys.exit("Unexpected link in session.")
        with p.open("rb") as f:
            manifest[str(p.relative_to(root))] = hashlib.file_digest(f, "sha256").hexdigest()
    print(json.dumps(manifest, sort_keys=True))
"""

# A Dedicated game and its most recent pending-only edit may have different
# directory IDs. Transfer exactly the three pointer-selected files.
DEDICATED_INVENTORY = """
import hashlib, json, re, sys
from pathlib import Path
root = Path(sys.argv[1])
pointer = root / "state.json"
journal = root / ".acs-transaction.json"
before = pointer.read_bytes()
state = json.loads(before)
if journal.exists():
    sys.exit("Room transaction pending.")
manifest = {}
for name in ("current.archipelago", "current.apsave", "session.zip"):
    ident = state["archive" if name == "session.zip" else "live"]
    if not ident or not re.fullmatch("[0-9a-f]{32}", ident):
        sys.exit("Incomplete room.")
    path = root / "versions" / ident / name
    if path.resolve() != path or not path.is_file():
        sys.exit("Missing file or unexpected link.")
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    manifest[str(path.relative_to(root))] = h.hexdigest()
if pointer.read_bytes() != before or journal.exists():
    sys.exit("Room changed during inventory.")
print(json.dumps(manifest, sort_keys=True))
"""

TRIO = {"current.archipelago", "current.apsave", "session.zip"}


def dedicated_files(manifest):
    if len(manifest) != 3 or {PurePosixPath(n).name for n in manifest} != TRIO:
        return False
    if not all(re.fullmatch(r"versions/[a-f0-9]{32}/[^/]+", n) for n in manifest):
        return False
    return (
        len({PurePosixPath(n).parent for n in manifest if not n.endswith(".zip")}) == 1
    )


CORE = {"game/current.archipelago", "game/current.apsave", "game/session_meta.json"}


def allowed(name):
    path = PurePosixPath(name)
    if (
        path.is_absolute()
        or str(path) != name
        or any(
            p.startswith(".") or not p.isprintable() or "\\" in p for p in path.parts
        )
    ):
        return False
    if name in CORE or path.parts[:2] in (("game", "Players"), ("game", "patches")):
        return True
    return path.parts[:2] == ("acs", "ap") and (
        name == "acs/ap/host.yaml"
        or path.suffix.lower() in {".apworld", ".json", ".xml", ".csv", ".txt"}
    )


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def backup(config):
    cfg = json.loads((config / "vps.json").read_text())
    remote = PurePosixPath(cfg["remote_dir"])
    dedicated = cfg.get("dedicated") is True
    if (
        not remote.is_absolute()
        or (not dedicated and remote.name != "game")
        or str(remote.parent) == "/"
        or ".." in remote.parts
    ):
        raise ValueError("Expected a managed room in the VPS game directory.")
    root = str(remote if dedicated else remote.parent)
    exe, *flags, host = cfg["ssh"]
    ssh = [
        exe,
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ClearAllForwardings=yes",
        *flags,
    ]

    def inventory():
        data = subprocess.check_output(
            [*ssh, host, "python3 - " + shlex.quote(root)],
            input=(DEDICATED_INVENTORY if dedicated else INVENTORY).encode(),
            timeout=120,
        )
        manifest = json.loads(data)
        valid = (
            dedicated_files(manifest)
            if dedicated
            else CORE.issubset(manifest) and all(map(allowed, manifest))
        )
        if not valid:
            raise ValueError("Incomplete or unexpected backup file list.")
        return manifest

    dest = config / ("dedicated-backups" if dedicated else "vps-backups")
    dest.mkdir(mode=0o700, exist_ok=True)
    files = inventory()
    with tempfile.TemporaryDirectory(prefix=".pull-", dir=dest) as tmp:
        stage = Path(tmp) / "snapshot"
        stage.mkdir(mode=0o700)
        subprocess.run(
            [
                "rsync",
                "-rt",
                "--from0",
                "--files-from=-",
                "--no-links",
                "--chmod=D700,F600",
                "--protect-args",
                "-e",
                shlex.join(ssh),
                f"{host}:{root}/",
                str(stage) + "/",
            ],
            input=("\0".join(files) + "\0").encode(),
            check=True,
            timeout=600,
        )
        actual = {
            str(p.relative_to(stage)): digest(p)
            for p in stage.rglob("*")
            if p.is_file()
        }
        if actual != files or inventory() != files:
            raise ValueError(
                "Room changed during transfer. Previous backups are safe. Retry."
            )
        if dedicated:
            (stage / "game").mkdir(mode=0o700)
            for name in files:
                (stage / name).rename(stage / "game" / PurePosixPath(name).name)
            files = {"game/" + PurePosixPath(n).name: h for n, h in files.items()}
            shutil.rmtree(stage / "versions")
        else:
            for folder in ("game/Players", "game/patches", "acs/ap/custom_worlds"):
                (stage / folder).mkdir(parents=True, exist_ok=True)
        (stage / "SHA256SUMS").write_text(
            "".join(f"{h}  {p}\n" for p, h in files.items())
        )
        tag = time.strftime("%Y%m%d-%H%M%S", time.gmtime()) + "-" + uuid.uuid4().hex[:8]
        stage.rename(dest / tag)
        link = Path(tmp) / "latest"
        link.symlink_to(tag, target_is_directory=True)
        link.replace(dest / "latest")
        return dest / tag, len(files)


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--config", type=Path, default=Path.home() / ".config/archipelago-cog-swap"
    )
    try:
        out, count = backup(parser.parse_args().config)
        print(f"Verified {count} files in {out}")
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        raise SystemExit(f"Backup failed. {exc}") from exc
