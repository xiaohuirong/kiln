#!/usr/bin/env python3
"""Assemble the approved offline Arch snapshot for kiln-image-worker."""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
from pathlib import Path
import re
import stat
import subprocess
import tarfile
import tempfile


RECIPE = Path(__file__).resolve().parents[1] / "src/image/recipe"
archive = "https://archive.archlinux.org/repos/2027/01/01"
db_sums = {
    "core": "b969ff014576cc941cdd015bb6b0b53e94e8922d28cfcd6216e092cce50ec5fb",
    "extra": "4198eb4dee65b74aff99875ef12687f338bbecaeba875d7d7abba2d040a0b79e",
}


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def fetch(repository, filename, expected, destination):
    url = f"{archive}/{repository}/os/x86_64/{filename}"
    subprocess.run(
        ["curl", "--disable", "--fail", "--silent", "--show-error", "--location",
         "--proto", "=https", "--proto-redir", "=https", "--http1.1", "--retry", "3", "--retry-all-errors",
         "--max-time", "300", "--output", destination, url],
        check=True,
    )
    if digest(destination) != expected:
        raise ValueError(f"Archive digest mismatch for {filename}")


def index(path):
    with tarfile.open(path, "r:gz") as entries:
        for entry in entries:
            if entry.name.endswith("/desc"):
                with entries.extractfile(entry) as payload:
                    content = payload.read().decode()
                fields = dict(field.split("\n", 1) for field in content.strip().split("\n\n"))
                yield fields["%FILENAME%"], fields


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    output = parser.parse_args().output.absolute()
    parent = output.parent.resolve(strict=True)
    mount = Path("/mnt/Storage")
    if parent == mount or not parent.is_relative_to(mount) or parent != output.parent:
        parser.error("use a dedicated canonical directory below /mnt/Storage")
    policy = parent.stat()
    if not os.getuid() or policy.st_uid != os.getuid() or stat.S_IMODE(policy.st_mode) != 0o700:
        parser.error("use a private directory owned by an unprivileged account")
    source = subprocess.check_output(["findmnt", "-rn", "-T", parent, "-o", "SOURCE"], text=True).strip()
    if source != "/dev/md126p1" or parent.stat().st_dev == Path("/").stat().st_dev:
        parser.error("the approved image work device is unavailable")
    if output.exists() or output.is_symlink():
        parser.error("output already exists")

    with tempfile.TemporaryDirectory(prefix=".kiln-snapshot-", dir=parent) as work:
        work = Path(work)
        snapshot = work / "snapshot"
        indices = {}
        groups = set()
        for repository, expected in db_sums.items():
            directory = snapshot / repository
            directory.mkdir(parents=True, mode=0o700)
            db = directory / f"{repository}.db"
            fetch(repository, db.name, expected, db)
            indices[repository] = dict(index(db))
            for fields in indices[repository].values():
                groups.update(fields.get("%GROUPS%", "").splitlines())
        checked_groups = set((RECIPE / "snapshot-groups.txt").read_text().splitlines())
        if groups != checked_groups:
            raise ValueError("snapshot package groups differ from the reviewed index")

        def package(line):
            expected, name = line.split()
            match = re.fullmatch(r"snapshot/(core|extra)/([A-Za-z0-9._+@:-]+\.pkg\.tar\.zst)", name)
            if match is None:
                raise ValueError("invalid pinned package path")
            repository, filename = match.groups()
            fields = indices[repository][filename]
            if fields["%SHA256SUM%"] != expected:
                raise ValueError(f"package lock disagrees with archive index for {filename}")
            dest = work / name
            fetch(repository, filename, expected, dest)
            signature = base64.b64decode(fields["%PGPSIG%"], validate=True)
            dest.with_name(dest.name + ".sig").write_bytes(signature)
            return fields["%NAME%"]

        with ThreadPoolExecutor(max_workers=6) as pool:
            staged = set(pool.map(package, (RECIPE / "snapshot-packages.sha256").read_text().splitlines()))
        if not set((RECIPE / "approved-packages.txt").read_text().splitlines()) <= staged:
            raise ValueError("required package is absent from the snapshot lock")
        media = work / "snapshot.iso"
        subprocess.run(
            ["xorriso", "-as", "mkisofs", "-V", "KILN_ARCH_SNAPSHOT", "-iso-level", "3",
             "-J", "-r", "-o", media, snapshot],
            check=True,
        )
        sha256 = digest(media)
        media.chmod(0o600)
        output.hardlink_to(media)
    print(f"{sha256}  {output}")


if __name__ == "__main__":
    main()
