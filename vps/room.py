"""One serialized operation on a managed ACS room. The game runs independently."""

import fcntl
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

BASE = Path(__file__).resolve().parent
WORLD, SAVE, META = "current.archipelago", "current.apsave", "session_meta.json"
FILES = (WORLD, SAVE, META, "patches", "Players")
TARGETS = (0, 128, 192, 256, 384, 512, 768, 1024)


def write(path, data):
    tmp = path.with_suffix(".writing")
    with tmp.open("w") as f:
        json.dump(data, f)
        f.flush()
        os.fsync(f.fileno())
    tmp.replace(path)
    sync_dir(path.parent)


def sync_dir(path):
    fd = os.open(path, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def safe_tree(src):
    # Worker output is an input to the controller. Never dereference links into
    # the service account when copying a generated game out of its work folder.
    if not src.is_dir() or src.is_symlink():
        raise ValueError("Invalid session directory.")
    for base, dirs, files in os.walk(src):
        for name in dirs + files:
            path = Path(base) / name
            if path.is_symlink() or not (path.is_file() or path.is_dir()):
                raise ValueError("Unexpected link or special file in session.")


def copy_session(src, dst):
    if src.is_symlink():
        raise ValueError("Invalid session directory.")
    dst.mkdir(parents=True, exist_ok=True)
    for name in FILES:
        path = src / name
        if name in ("Players", "patches"):
            safe_tree(path)
            shutil.copytree(path, dst / name)
        elif path.is_file() and not path.is_symlink():
            before = path.stat()
            shutil.copy2(path, dst / name)
            after = path.stat()
            if (before.st_ino, before.st_mtime_ns, before.st_size) != (
                after.st_ino,
                after.st_mtime_ns,
                after.st_size,
            ):
                raise ValueError(
                    f"{name} changed while taking the snapshot. Retry shortly."
                )
        elif (src / WORLD).exists():
            raise ValueError(f"Missing {name}. Cannot use an incomplete session.")


def run_job(stage, action, mib):
    """Confine the generator to a disposable working copy. Page under pressure."""
    work = stage.parent
    runtime = work / "ap"
    shutil.copytree(
        BASE / "ap", runtime, symlinks=True, ignore=shutil.ignore_patterns("logs")
    )
    write(
        work / "settings.json", {"ap_root": str(runtime), "python": "/usr/bin/python3"}
    )
    cmd = [
        "systemd-run",
        "--user",
        "--quiet",
        "--wait",
        "--pipe",
        "--collect",
        "--unit=acs-generator.service",
        "--working-directory=" + str(work),
    ]
    for v in (
        "MemoryAccounting=yes",
        f"MemoryHigh={str(mib) + 'M' if mib else 'infinity'}",
        "MemoryMax=infinity",
        "MemorySwapMax=infinity",
        "Nice=5",
        "OOMScoreAdjust=500",
        "RuntimeMaxSec=10min",
        "NoNewPrivileges=yes",
        "RestrictAddressFamilies=AF_UNIX",
        "UMask=0077",
    ):
        cmd.extend(["-p", v])
    for key in ("HOME", "TMPDIR", "ACS_CONFIG_DIR"):
        cmd.append(f"--setenv={key}={work}")
    cmd.extend(["setpriv", "--no-new-privs", "--landlock-access", "fs"])
    read = "read-file,read-dir"
    run = read + ",execute"
    writable = (
        run
        + ",write-file,make-reg,make-dir,make-sym,remove-file,remove-dir,refer,truncate"
    )
    for path, rights in [
        (work, writable),
        ("/usr", run),
        ("/opt/archipelago", run),
        (BASE / "acs", "execute,read-file"),
        ("/etc", read),
        ("/dev/null", "read-file,write-file"),
        ("/dev/urandom", "read-file"),
    ]:
        cmd.extend(["--landlock-rule", f"path-beneath:{rights}:{path}"])
    cmd.extend(
        [
            "--",
            str(BASE / "acs"),
            "--json",
            "generate" if action == "generate" else "cog-swap",
            str(stage),
        ]
    )
    if action == "preview":
        cmd.append("--dry-run")
    # Keep worker logs out of the network protocol and out of the controller's RAM.
    with (work / "stderr").open("w+b") as err, (work / "stdout").open("w+b") as out:
        proc = subprocess.run(
            cmd, check=False, stdin=subprocess.DEVNULL, stdout=out, stderr=err
        )
        out.seek(0)
        raw = out.read(1 << 20)
        if not raw:
            err.seek(max(0, err.tell() - 1600))
            print(err.read().decode(errors="replace"), file=sys.stderr)
            raise ValueError("Generator stopped. Check the ACS service log.")
        result = json.loads(raw)
        if proc.returncode or "error" in result:
            raise ValueError(
                result.get("error", {}).get("message", "Generator failed.")[:1800]
            )
        if action == "generate":
            return f"Generated a new game for {len(result['players'])} players."
        fields = [
            k.capitalize() + " " + ", ".join(result[k])
            for k in ("continuing", "joining", "swapped", "departing")
            if result[k]
        ]
        return "\n".join(
            fields + result["warnings"] + [f"{result['open_locations']} open locations"]
        )


class Room:
    def __init__(self, game):
        self.game = game
        self.backups = game / "backups"
        self.journal = game / ".acs-transaction.json"
        self.port = int(os.environ.get("ACS_GAME_PORT", "38281"))

    def running(self):
        try:
            with socket.create_connection(("127.0.0.1", self.port), 1):
                return True
        except OSError:
            return False

    def service(self, action, *, rollback=False):
        subprocess.run(
            ["sudo", "-n", "/usr/bin/systemctl", action, "archipelago.service"],
            check=True,
            timeout=90,
            stdout=subprocess.DEVNULL,
        )
        if action == "stop":
            if self.running():
                raise RuntimeError("MultiServer is still running.")
            # A failed candidate can have a non-success result. Its save will
            # be discarded, so only the stop itself has to succeed.
            if rollback:
                return
            # SIGINT must have flushed the final save. Do not proceed after a timeout/kill.
            result = subprocess.check_output(
                ["systemctl", "show", "archipelago.service", "-p", "Result", "--value"],
                text=True,
            ).strip()
            if result != "success":
                raise RuntimeError(f"Game shutdown failed ({result}).")
        else:
            end = time.monotonic() + 60
            while time.monotonic() < end:
                if self.running():
                    time.sleep(0.5)
                    if self.running():
                        return
                time.sleep(0.3)
            raise RuntimeError("MultiServer did not start.")

    def backup(self):
        tag = time.strftime("%Y%m%d-%H%M%S", time.gmtime()) + "-" + uuid.uuid4().hex[:8]
        self.backups.mkdir(exist_ok=True)
        temp = self.backups / ("." + tag)
        try:
            copy_session(self.game, temp)
            temp.rename(self.backups / tag)
        finally:
            shutil.rmtree(temp, ignore_errors=True)
        sync_dir(self.backups)
        return tag

    def publish(self, src):
        # The journal references a complete immutable backup until restart is verified.
        with tempfile.TemporaryDirectory(dir=self.game, prefix=".publish-") as tmp:
            temp = Path(tmp)
            copy_session(src, temp)
            for name in FILES:
                dest = self.game / name
                if dest.is_dir():
                    dest.rename(temp / ("old-" + name))
                if (temp / name).exists():
                    (temp / name).replace(dest)
                elif dest.is_file():
                    dest.unlink()
            sync_dir(self.game)

    def recover(self):
        if not self.journal.exists():
            return
        state = json.loads(self.journal.read_text())
        if state.get("backup"):
            self.service("stop", rollback=True)
            self.publish(self.backups / state["backup"])
        if state["restart"]:
            self.service("start")
        self.journal.unlink()
        sync_dir(self.game)

    def operate(self, action, arg=""):
        if action == "recover":
            self.recover()
            return "Ready"
        if self.journal.exists():
            raise RuntimeError(
                "A previous operation needs recovery. Restart the ACS service."
            )
        target = self.game / "memory.json"
        mib = json.loads(target.read_text()) if target.exists() else 0
        if mib not in TARGETS:
            raise ValueError("Invalid RAM target.")
        if action == "backup":
            return "Saved backup " + self.backup()
        if action not in ("preview", "swap", "generate", "restore"):
            raise ValueError("Unknown action.")
        had = (self.game / WORLD).exists()
        with tempfile.TemporaryDirectory(dir=BASE, prefix="job-") as tmp:
            stage = Path(tmp) / "session"
            if action == "preview":
                copy_session(self.game, stage)
                return run_job(stage, action, mib)
            if action == "generate":
                shutil.copytree(self.game / "Players", stage / "Players")
                message = run_job(stage, action, mib)
            if action == "restore":
                if not arg or Path(arg).name != arg or arg.startswith("."):
                    raise ValueError("Invalid backup.")
                src = self.backups / arg
                if src.is_symlink() or not (src / WORLD).is_file():
                    raise ValueError("No complete backup with that name.")
                copy_session(src, stage)
                message = f"Restored backup {arg}."
            if had and not self.running():
                raise RuntimeError("Game is offline. Check the game service first.")
            state = {"restart": had}
            write(self.journal, state)
            try:
                if had:
                    self.service("stop")
                tag = self.backup()
                if action == "swap":
                    copy_session(self.backups / tag, stage)
                    message = run_job(stage, action, mib)
                safe_tree(stage)
                for name in (WORLD, SAVE, META):
                    if not (stage / name).stat().st_size:
                        raise ValueError("Missing generated session file.")
                # A restored or new game must notify clients even when its original epoch was lower.
                meta = json.loads((stage / META).read_text())
                prior = (
                    json.loads((self.game / META).read_text())["epoch"] if had else 0
                )
                meta["epoch"] = prior + 1
                write(stage / META, meta)
                write(self.journal, {**state, "backup": tag})
                self.publish(stage)
                self.service("start")
                self.journal.unlink()
                sync_dir(self.game)
                return message + "\nGame started. Reconnect your game client."
            except BaseException as error:
                try:
                    self.recover()
                except (
                    OSError,
                    RuntimeError,
                    ValueError,
                    subprocess.SubprocessError,
                ) as problem:
                    raise RuntimeError(
                        f"Recovery required. {problem}. Original error {error}"
                    ) from error
                raise RuntimeError(f"Previous session preserved. {error}") from error


def main():
    os.umask(0o077)
    action, game, *arg = sys.argv[1:]
    with (Path(game) / ".acs-job.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        print(Room(Path(game)).operate(action, *arg))


if __name__ == "__main__":
    try:
        main()
    except (
        OSError,
        RuntimeError,
        ValueError,
        KeyError,
        subprocess.SubprocessError,
    ) as exc:
        print(str(exc), file=sys.stderr)
        sys.exit(1)
