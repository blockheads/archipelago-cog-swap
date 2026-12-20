"""Install stable ACS Dedicated releases on an idle Linux tunnel service."""

import argparse
import contextlib
import fcntl
import gzip
import hashlib
import json
import os
import platform
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.parse
import urllib.request
from pathlib import Path

REPO = "blockheads/archipelago-cog-swap"
LATEST = f"https://api.github.com/repos/{REPO}/releases/latest"
BUNDLE = "acs-dedicated-linux-x86_64.tar.gz"
VERSION = r"(?:0|[1-9][0-9]{0,8})(?:\.(?:0|[1-9][0-9]{0,8})){2}"
MAX_ARCHIVE = 128 << 20
MAX_TAR = 256 << 20
# Keep the local supervisor, service definitions, environment and room outside
# the release switch. Only these regular files can enter the active runtime.
FILES = {
    "VERSION": 128,
    "acs-dedicated": 192 << 20,
    "dedicated.py": 2 << 20,
    "room.py": 2 << 20,
    "draft/session.zip": 1 << 20,
}


def check(ok, why):
    if not ok:
        raise ValueError(why)


def version(value):
    match = re.fullmatch(rf"({VERSION})(-[0-9A-Za-z.-]+)?", value)
    check(match, "Invalid installed version")
    return (*map(int, match[1].split(".")), not match[2])


def select(release, installed):
    tag = release["tag_name"]
    if (
        release["draft"]
        or release["prerelease"]
        or not re.fullmatch("v" + VERSION, tag)
    ):
        return None
    if version(tag[1:]) <= version(installed):
        return None
    assets = [a for a in release["assets"] if a["name"] == BUNDLE]
    check(len(assets) == 1, "Expected one Dedicated release asset")
    asset = assets[0]
    size, digest = asset["size"], asset["digest"]
    check(type(size) is int and 0 < size <= MAX_ARCHIVE, "Invalid release size")
    check(re.fullmatch("sha256:[a-f0-9]{64}", digest or ""), "Missing SHA-256 digest")
    url = f"https://github.com/{REPO}/releases/download/{tag}/{BUNDLE}"
    check(asset["browser_download_url"] == url, "Unexpected release URL")
    return tag, url, size, digest[7:]


class GitHubRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        u = urllib.parse.urlsplit(newurl)
        check(
            u.scheme == "https"
            and u.port in (None, 443)
            and (
                u.hostname == "github.com"
                or (u.hostname or "").endswith(".githubusercontent.com")
            ),
            "Unexpected download redirect",
        )
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def fetch(url):
    request = urllib.request.Request(
        url, headers={"User-Agent": "acs-dedicated-updater"}
    )
    return urllib.request.build_opener(GitHubRedirect).open(request, timeout=30)


def unpack(src, dest, asset):
    tag, _, size, digest = asset
    # Bound both network and decompressed bytes, including tar metadata.
    with (
        tempfile.TemporaryFile(dir=dest) as archive,
        tempfile.TemporaryFile(dir=dest) as raw,
    ):
        sha = hashlib.sha256()
        while chunk := src.read(256 << 10):
            check(archive.tell() + len(chunk) <= size, "Oversized release")
            archive.write(chunk)
            sha.update(chunk)
        check(
            archive.tell() == size and sha.hexdigest() == digest,
            "Release checksum mismatch",
        )
        archive.seek(0)
        with gzip.GzipFile(fileobj=archive) as data:
            while chunk := data.read(256 << 10):
                check(raw.tell() + len(chunk) <= MAX_TAR, "Oversized tar")
                raw.write(chunk)
        raw.seek(0)
        seen = set()
        with tarfile.open(fileobj=raw, mode="r:") as tar:
            for i, member in enumerate(tar):
                check(i < 64, "Too many archive entries")
                name = member.name.removeprefix("./")
                if member.isdir() and name in (".", "", "draft"):
                    continue
                check(
                    member.isreg()
                    and not member.issparse()
                    and name not in seen
                    and re.fullmatch(r"(?:draft/)?[a-zA-Z0-9_][a-zA-Z0-9_.-]*", name),
                    "Unsafe or duplicate release entry",
                )
                seen.add(name)
                if name not in FILES:
                    continue
                check(0 < member.size <= FILES[name], "Invalid file length")
                path = dest / name
                path.parent.mkdir(exist_ok=True)
                with tar.extractfile(member) as source, path.open("xb") as out:
                    shutil.copyfileobj(source, out)
                    check(out.tell() == member.size, "Truncated file")
                    if name == "acs-dedicated":
                        os.fchmod(out.fileno(), 0o700)
                    out.flush()
                    os.fsync(out.fileno())
        check(FILES.keys() <= seen, "Incomplete Dedicated release")
        check(
            (dest / "VERSION").read_text().strip() == tag[1:],
            "Tag and build version differ",
        )
        for name in ("dedicated.py", "room.py"):
            compile((dest / name).read_bytes(), name, "exec")
        sync(dest / "draft")
        sync(dest)


def sync(folder):
    fd = os.open(folder, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


@contextlib.contextmanager
def exclusive(path):
    with open(
        path, "a", opener=lambda p, flags: os.open(p, flags | os.O_NOFOLLOW, 0o600)
    ) as f:
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            yield False
            return
        yield True


def link(path, target):
    tmp = path.with_suffix(".next")
    tmp.unlink(missing_ok=True)
    tmp.symlink_to(target.relative_to(path.parent))
    tmp.replace(path)
    sync(path.parent)


def health(base):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(2)
        sock.connect(str(base / "run/health"))
        with sock.makefile("rb") as f:
            return json.loads(f.readline(4096))


def restart(base, unit, expected, before, timeout=95):
    subprocess.run(["systemctl", "--user", "restart", unit], check=True, timeout=180)
    end = time.monotonic() + timeout
    started = pid = None
    while time.monotonic() < end:
        try:
            result = health(base)
        except (OSError, ValueError):
            started = None
            state = subprocess.run(
                ["systemctl", "--user", "is-active", "--quiet", unit],
                timeout=10,
                check=False,
            )
            check(state.returncode == 0, "Dedicated exited during startup")
        else:
            check(result["app"] == str(expected), "Wrong build started")
            check(
                all(result[k] == before[k] for k in ("revision", "version")),
                "Room state changed",
            )
            if result["ready"] and result["pid"] != before["pid"]:
                if started is None or pid != result["pid"]:
                    started, pid = time.monotonic(), result["pid"]
                if time.monotonic() - started >= 5:
                    return
            else:
                started = None
        time.sleep(0.5)
    raise RuntimeError("Dedicated failed its startup check")


def deploy(base, unit, old, candidate, digest):
    with exclusive(base / "run/update.lock") as locked:
        if not locked:
            return "Deferred while players or transfers are connected"
        before = health(base)
        if not (before["idle"] and before["ready"] and before["app"] == str(old)):
            return "Deferred while the room is busy or recovering"
        trial, current = base / "trial", base / "current"
        link(trial, candidate)
        try:
            restart(base, unit, candidate, before)
            link(current, candidate)
        except BaseException:
            trial.unlink(missing_ok=True)
            if old == base:
                current.unlink(missing_ok=True)
            else:
                link(current, old)
            restart(base, unit, old, before)
            (base / "releases/rejected").write_text(digest)
            print("Startup failed. Restored the previous build.", flush=True)
            raise
        finally:
            trial.unlink(missing_ok=True)
    return f"Installed {candidate.name}"


def update(base, unit, check_only=False):
    check(platform.machine() == "x86_64", "Requires Linux x86-64")
    check(re.fullmatch(r"acs-[a-zA-Z0-9.-]+\.service", unit), "Invalid service name")
    base = base.resolve(strict=True)
    check(base.stat().st_mode & 0o077 == 0, "Dedicated must use a private directory")
    releases = base / "releases"
    releases.mkdir(mode=0o700, exist_ok=True)
    with exclusive(releases / "check.lock") as owner:
        if not owner:
            return "An update check is already running"
        current = base / "current"
        old = current.resolve(strict=True) if current.is_symlink() else base
        check(old == base or old.parent == releases, "Invalid active directory")
        installed = (old / "VERSION").read_text().strip()
        version(installed)
        with fetch(LATEST) as response:
            data = response.read((1 << 20) + 1)
        check(len(data) <= 1 << 20, "Release metadata too large")
        release = json.loads(data)
        asset = select(release, installed)
        if not asset:
            return f"Installed {installed}. No newer stable release."
        tag, url, _, digest = asset
        if check_only:
            return f"Installed {installed}. Available {tag}."
        rejected = releases / "rejected"
        if rejected.exists() and rejected.read_text().strip() == digest:
            return f"Skipping {tag} after failed startup"
        (base / "trial").unlink(missing_ok=True)
        if not health(base)["idle"]:
            return "Deferred while the room is busy or recovering"
        with exclusive(base / "run/update.lock") as idle:
            if not idle:
                return "Deferred while players or transfers are connected"
        dest = releases / tag
        with tempfile.TemporaryDirectory(dir=releases, prefix=".download-") as tmp:
            with fetch(url) as response:
                unpack(response, Path(tmp), asset)
            check(dest != old and not dest.is_symlink(), "Invalid candidate directory")
            if dest.exists():
                shutil.rmtree(dest)
            Path(tmp).rename(dest)
            sync(releases)
        result = deploy(base, unit, old, dest, digest)
        if current.is_symlink() and current.resolve() == dest:
            for folder in releases.iterdir():
                if (
                    folder not in (old, dest)
                    and re.fullmatch("v" + VERSION, folder.name)
                    and folder.is_dir()
                    and not folder.is_symlink()
                ):
                    shutil.rmtree(folder)
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, default=Path.home() / "acs-dedicated")
    parser.add_argument("--unit", default="acs-dedicated.service")
    parser.add_argument("--check", action="store_true", help="Report versions only")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        print(update(args.base, args.unit, args.check))
    except (
        OSError,
        ValueError,
        RuntimeError,
        KeyError,
        TypeError,
        EOFError,
        tarfile.TarError,
        subprocess.SubprocessError,
    ) as exc:
        # Do not log signed download URLs or unexpected server responses.
        detail = (
            str(exc) if type(exc) in (ValueError, RuntimeError) else type(exc).__name__
        )
        sys.exit(f"ACS update failed: {detail}")


if __name__ == "__main__":
    main()
