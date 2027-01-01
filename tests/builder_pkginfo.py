"""Arch artifact metadata through Worker upload, job storage, API, and CLI."""

import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

builder = Path("target/debug/kilnd").resolve()
client = Path("target/debug/kilnc").resolve()
bsdtar = shutil.which("bsdtar")
assert bsdtar
key = "builder-pkginfo-integration-test-key"
worker = "pkginfo-worker"
arch = "x86_64"
core = b"pkgname = demo\npkgver = 2:1.4-3\narch = any\n"

with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    storage = root / "storage"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    origin = f"http://127.0.0.1:{port}"
    config = root / "server.toml"
    config.write_text(f'listen="127.0.0.1:{port}"\nstorage="{storage}"\nkey="{key}"\n')
    client_config = root / "client.toml"
    client_config.write_text(f'url="{origin}"\nkey="{key}"\n')

    # Hang only on extraction of the designated fixture. The recorded PID must be reaped.
    extractor = root / "bsdtar"
    pidfile = root / "extractor.pid"
    extractor.write_text(
        '#!/bin/sh\n'
        'case "$2" in\n'
        f'  */timeout.pkg.tar.zst) echo $$ > {shlex.quote(str(pidfile))}; exec sleep 60 ;;\n'
        'esac\n'
        f'exec {shlex.quote(bsdtar)} "$@"\n'
    )
    extractor.chmod(0o755)
    env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}")

    def request(path, body=None):
        headers = {"Authorization": f"Bearer {key}"}
        if isinstance(body, bytes):
            headers["Content-Type"] = "application/octet-stream"
        elif body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body).encode()
        req = urllib.request.Request(f"{origin}/api/v1/{path}", body, headers)
        with urllib.request.urlopen(req, timeout=12) as response:
            return json.load(response)

    def status(job, *args):
        return subprocess.check_output(
            [client, "-c", client_config, "status", str(job), *args], text=True, timeout=10
        )

    def package(name, metadata):
        (root / ".PKGINFO").write_bytes(metadata)
        filename = root / name
        args = ["-cJf"] if name.endswith(".xz") else ["--zstd", "-cf"]
        subprocess.run([bsdtar, *args, filename, ".PKGINFO"], cwd=root, check=True)
        return filename.read_bytes()

    def build(name, archive, kind="arch-pkg"):
        spec = {"arch": arch, "kind": kind}
        if kind == "arch-pkg":
            spec["pkgbuild"] = pkgbuild
        else:
            spec["entrypoint"] = "build.sh"
        job = request("jobs", spec)["id"]
        assert request("worker/claim", {"id": worker})["job"]["id"] == job
        receipt = request(f"jobs/{job}/artifacts/upload/{name}", archive)
        assert receipt["sha256"] == hashlib.sha256(archive).hexdigest()
        result = request(
            f"jobs/{job}/complete",
            {"worker": worker, "status": "success", "artifacts": [
                dict(receipt, pkginfo={"pkgname": "forged"}, size=1)
            ]},
        )
        assert result["status"] == "success", result
        artifact, = request(f"jobs/{job}")["artifacts"]
        assert type(artifact["size"]) is int and artifact["size"] == len(archive), artifact
        assert artifact["sha256"] == receipt["sha256"]
        with urllib.request.urlopen(artifact["url"], timeout=5) as response:
            assert response.read() == archive
        return job, artifact

    process = subprocess.Popen([builder, "serve", "-c", config], env=env)
    try:
        for _ in range(100):
            try:
                request("health")
                break
            except urllib.error.URLError:
                assert process.poll() is None
                time.sleep(0.05)
        else:
            raise TimeoutError("Builder did not start")
        request("worker/register", {"id": worker, "arch": arch, "kinds": ["arch-pkg", "custom"]})
        pkgbuild = request("blobs", b"pkgname=demo\n")["sha256"]

        name = "demo-1.4-3-any.pkg.tar.xz"
        data = package(name, core + (
            "pkgdesc = fixture = résumé\nurl = https://example.invalid/demo\n"
            "license = MIT\nlicense = BSD-2-Clause\n"
            "depend = glibc>=2\ndepend = glibc>=2\n"
            "optdepend = bash: interactive use\nprovides = demo-api=2\nconflicts = old-demo\n"
            "size = 5\npackager = ignored\n"
        ).encode())
        job, artifact = build(name, data)
        expected = {
            "pkgname": "demo", "pkgver": "2:1.4-3", "arch": "any",
            "pkgdesc": "fixture = résumé", "url": "https://example.invalid/demo",
            "license": ["MIT", "BSD-2-Clause"], "depend": ["glibc>=2", "glibc>=2"],
            "optdepend": ["bash: interactive use"], "provides": ["demo-api=2"],
            "conflicts": ["old-demo"],
        }
        assert artifact["pkginfo"] == expected, artifact
        for field in ("pkgname", "pkgver", "arch"):
            assert artifact[field] == expected[field]
        assert request(f"jobs/{job}/artifacts")["artifacts"] == [artifact]
        listed, = request("jobs")["jobs"]
        compact = {key: value for key, value in artifact.items() if key != "pkginfo"}
        assert listed["artifacts"] == [compact], listed
        default = status(job)
        assert name in default and "Hidden (use --verbose)" in default
        assert all(text not in default for text in (".PKGINFO", "résumé", "token="))
        verbose = status(job, "--verbose")
        assert ".PKGINFO" in verbose and "fixture = résumé" in verbose
        assert artifact["url"] in verbose and expected["url"] in verbose
        assert "glibc>=2, glibc>=2" in verbose
        assert json.loads(status(job, "--json"))["artifacts"] == [artifact]

        with sqlite3.connect(storage / "builder.db") as db:
            manifest, = db.execute("select artifacts from builder_jobs where id=?", (job,)).fetchone()
            stored, = json.loads(manifest)
            assert stored == {key: value for key, value in artifact.items() if key != "url"}
            del stored["pkginfo"]
            legacy = db.execute(
                "insert into builder_jobs(arch, profile, spec, status, artifacts) values(?, ?, '{}', 'success', ?)",
                (arch, f"extra-{arch}", json.dumps([stored])),
            ).lastrowid
        old, = json.loads(status(legacy, "--json"))["artifacts"]
        assert "pkginfo" not in old and old["size"] == artifact["size"] and "token=" in old["url"]
        assert ".PKGINFO" not in status(legacy, "--verbose")
        _, generic = build("image.bin", b"custom artifact", kind="custom")
        assert "pkginfo" not in generic

        name = "degraded.pkg.tar.zst"
        job, degraded = build(name, package(
            name, core + b"pkgdesc = bad\xff\nurl = " + b"x" * 2049 + b"\n"
            + b"depend = repeated\n" * 129 + b"license = MIT\n",
        ))
        assert degraded["pkginfo"] == {
            **{key: expected[key] for key in ("pkgname", "pkgver", "arch")}, "license": ["MIT"],
        }
        log = request(f"jobs/{job}/log")["text"]
        for field in ("pkgdesc", "url", "depend"):
            assert f"WARNING: {name}: .PKGINFO omitted {field}" in log

        for name, metadata, reason in [
            ("bad-core.pkg.tar.zst", core.replace(b"demo", b"bad/name"), "missing or invalid"),
            ("too-big.pkg.tar.zst", core + b"#" * (64 * 1024), "extraction limit"),
            ("timeout.pkg.tar.zst", core, "extraction timed out"),
        ]:
            job, degraded = build(name, package(name, metadata))
            assert "pkginfo" not in degraded
            log = request(f"jobs/{job}/log")["text"]
            assert f"WARNING: {name}: .PKGINFO summary omitted:" in log and reason in log
        pid = int(pidfile.read_text())
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            pass
        else:
            raise AssertionError(f"extractor {pid} still running")

        # A full page of large summaries would exceed kilnc's 8 MiB response limit.
        name = "large-summary.pkg.tar.zst"
        values = ("optdepend = demo: " + "\\" * 2000 + "\n").encode() * 30
        bulk_job, _ = build(name, package(name, core + values))
        with sqlite3.connect(storage / "builder.db") as db:
            manifest, = db.execute("select artifacts from builder_jobs where id=?", (bulk_job,)).fetchone()
            assert len(manifest.encode()) * 100 > 8 * 1024 * 1024
            db.executemany(
                "insert into builder_jobs(arch, profile, spec, status, artifacts) values(?, ?, '{}', 'success', ?)",
                [(arch, f"extra-{arch}", manifest)] * 99,
            )
        page = json.loads(subprocess.check_output(
            [client, "-c", client_config, "list", "--json", "--limit", "100"], timeout=15,
        ))
        assert len(page["jobs"]) == 100
        assert all("pkginfo" not in row["artifacts"][0] for row in page["jobs"])
    finally:
        process.terminate()
        process.wait(timeout=10)

print("builder pkginfo ok")
