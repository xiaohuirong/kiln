"""Arch artifact metadata through remote and socket workers, storage, API, and CLI."""

import hashlib
import io
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import sqlite3
import struct
import subprocess
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.request

builder = Path("target/debug/kilnd").resolve()
client = Path("target/debug/kilnc").resolve()
bsdtar = shutil.which("bsdtar")
makepkg = shutil.which("makepkg")
zstd = shutil.which("zstd")
assert bsdtar and makepkg and zstd
key = "builder-pkginfo-integration-test-key"
remote_worker = "pkginfo-remote-worker"
arch = "x86_64"
core = b"pkgname = demo\npkgver = 2:1.4-3\narch = any\n"


def tar_zst_entries(entries):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for info, data in entries:
            if data is not None:
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
            else:
                tf.addfile(info)
    proc = subprocess.run([zstd, "-q", "-c"], input=buf.getvalue(), stdout=subprocess.PIPE, check=True)
    return proc.stdout


def make_bomb_tar_zst(path: Path, metadata: bytes, zero_gib: int = 16):
    """Create a small-on-disk .pkg.tar.zst with .PKGINFO first + huge zero tail."""
    proc = subprocess.Popen([zstd, "-q", "-f", "-o", str(path)], stdin=subprocess.PIPE)
    info1 = tarfile.TarInfo(".PKGINFO")
    info1.size = len(metadata)
    proc.stdin.write(info1.tobuf())
    proc.stdin.write(metadata + b"\0" * ((512 - len(metadata) % 512) % 512))

    payload_size = zero_gib * 1024 * 1024 * 1024
    info2 = tarfile.TarInfo("usr/share/huge.bin")
    info2.size = payload_size
    proc.stdin.write(info2.tobuf(format=tarfile.PAX_FORMAT))
    chunk = b"\0" * (4 * 1024 * 1024)
    for _ in range(payload_size // len(chunk)):
        proc.stdin.write(chunk)
    proc.stdin.write(b"\0" * 1024)
    proc.stdin.close()
    assert proc.wait() == 0
    return path.read_bytes()


def make_real_makepkg_package(workdir: Path) -> Path:
    workdir.mkdir(parents=True, exist_ok=True)
    (workdir / "PKGBUILD").write_text(
        """pkgname=real-demo
pkgver=1.2.3
pkgrel=1
arch=(x86_64)
pkgdesc="Real makepkg package"
url="https://example.org/real-demo"
license=('MIT' 'Apache-2.0')
depends=('glibc>=2')
optdepends=('bash: shell helper')
provides=('real-api=1')
conflicts=('legacy-demo' 'old-demo')
package() {
    mkdir -p "$pkgdir/usr/share/real-demo"
    echo ok > "$pkgdir/usr/share/real-demo/data"
}
"""
    )
    subprocess.run(
        [makepkg, "-f", "--nodeps", "--noconfirm", "--nosign"],
        cwd=workdir,
        # Ubuntu defaults to .pkg.tar.gz, which Builder does not accept.
        env={**os.environ, "PKGEXT": ".pkg.tar.zst", "PKGDEST": str(workdir)},
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    return next(workdir.glob("real-demo-*.pkg.tar.zst"))


with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    storage = root / "storage"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    origin = f"http://127.0.0.1:{port}"

    # Mock socket worker for testing the socket worker execution path end-to-end.
    sock_path = root / "x86.sock"
    socket_payloads = {}

    def frame(out, value):
        raw = json.dumps(value).encode()
        out.write(struct.pack(">I", len(raw)) + raw)
        out.flush()

    def read_frame(inp):
        hdr = inp.read(4)
        if len(hdr) < 4:
            return None
        size = struct.unpack(">I", hdr)[0]
        return json.loads(inp.read(size))

    listener = socket.socket(socket.AF_UNIX)
    listener.bind(str(sock_path))
    listener.listen()

    def handle_sock(conn):
        try:
            with conn, conn.makefile("rb") as inp, conn.makefile("wb") as out:
                cmd = read_frame(inp)
                if cmd == "status":
                    return frame(out, {"online": True, "protocol": 1, "arch": arch, "busy": False, "cancel": True})
                _header = read_frame(inp)
                files = {}
                while (part := read_frame(inp)) is not None:
                    files[part["path"]] = inp.read(part["len"])
                marker = files["work/PKGBUILD"].decode().strip().splitlines()[0]
                fname, content = socket_payloads[marker]
                frame(out, {"log": f"socket worker built {fname}\n"})
                frame(out, {"ready": True})
                frame(out, {"path": fname, "len": len(content)})
                out.write(content)
                frame(out, None)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def accept_loop():
        while True:
            try:
                conn, _ = listener.accept()
            except OSError:
                return
            threading.Thread(target=handle_sock, args=(conn,), daemon=True).start()

    threading.Thread(target=accept_loop, daemon=True).start()

    config = root / "server.toml"
    config.write_text(
        f'listen="127.0.0.1:{port}"\n'
        f'storage="{storage}"\n'
        f'key="{key}"\n'
        'allow_remote_workers=true\n'
        '\n'
        '[workers.sock-x86]\n'
        f'arch="{arch}"\n'
        f'socket="{sock_path}"\n'
        'labels=["socket-only"]\n'
    )
    client_config = root / "client.toml"
    client_config.write_text(f'url="{origin}"\nkey="{key}"\n')

    # Verify -xqOf <path> -- .PKGINFO invocation; hang only on timeout.pkg.tar.zst.
    extractor = root / "bsdtar"
    pidfile = root / "extractor.pid"
    extractor.write_text(
        '#!/bin/sh\n'
        'if [ "$1" != "-xqOf" ] || [ "$3" != "--" ] || [ "$4" != ".PKGINFO" ]; then\n'
        '  echo "unexpected bsdtar args: $*" >&2\n'
        '  exit 99\n'
        'fi\n'
        'case "$2" in\n'
        f'  */timeout.pkg.tar.zst) echo $$ > {shlex.quote(str(pidfile))}; exec sleep 60 ;;\n'
        'esac\n'
        f'exec {shlex.quote(bsdtar)} "$@"\n'
    )
    extractor.chmod(0o755)
    env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}")

    def request(path, body=None, timeout=15):
        headers = {"Authorization": f"Bearer {key}"}
        if isinstance(body, bytes):
            headers["Content-Type"] = "application/octet-stream"
        elif body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body).encode()
        req = urllib.request.Request(f"{origin}/api/v1/{path}", body, headers)
        with urllib.request.urlopen(req, timeout=timeout) as response:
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

    def build_remote(name, archive, kind="arch-pkg", expected_version=None, expect_status="success"):
        spec = {"arch": arch, "kind": kind, "labels": ["remote-only"]}
        if kind == "arch-pkg":
            spec["pkgbuild"] = pkgbuild
        else:
            spec["entrypoint"] = "build.sh"
        if expected_version is not None:
            spec["expected_version"] = expected_version
        job = request("jobs", spec)["id"]
        assert request("worker/claim", {"id": remote_worker})["job"]["id"] == job
        receipt = request(f"jobs/{job}/artifacts/upload/{name}", archive)
        assert receipt["sha256"] == hashlib.sha256(archive).hexdigest()
        t0 = time.monotonic()
        complete_res = request(
            f"jobs/{job}/complete",
            {"worker": remote_worker, "status": "success", "artifacts": [
                dict(receipt, pkginfo={"pkgname": "forged"}, size=1)
            ]},
            timeout=20,
        )
        elapsed = time.monotonic() - t0
        assert complete_res["status"] == expect_status, complete_res
        # P2-1: POST /api/v1/jobs/{id}/complete omits artifacts[].pkginfo.
        assert all("pkginfo" not in item for item in complete_res["artifacts"]), complete_res
        detail = request(f"jobs/{job}")
        assert detail["status"] == expect_status, detail
        if expect_status == "success":
            artifact, = detail["artifacts"]
            assert type(artifact["size"]) is int and artifact["size"] == len(archive), artifact
            assert artifact["sha256"] == receipt["sha256"]
            with urllib.request.urlopen(artifact["url"], timeout=5) as response:
                assert response.read() == archive
            return job, artifact, detail, elapsed
        assert detail["artifacts"] == [], detail
        return job, None, detail, elapsed

    socket_seq = [0]

    def build_socket(name, archive, expected_version=None, expect_status="success"):
        socket_seq[0] += 1
        marker = f"# socket-case-{socket_seq[0]}"
        socket_payloads[marker] = (name, archive)
        pb_sha = request("blobs", f"{marker}\n".encode())["sha256"]
        spec = {"arch": arch, "kind": "arch-pkg", "pkgbuild": pb_sha, "labels": ["socket-only"]}
        if expected_version is not None:
            spec["expected_version"] = expected_version
        t0 = time.monotonic()
        job = request("jobs", spec)["id"]
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            detail = request(f"jobs/{job}")
            if detail["status"] in ("success", "failed", "cancelled", "interrupted"):
                elapsed = time.monotonic() - t0
                assert detail["status"] == expect_status, detail
                if expect_status == "success":
                    artifact, = detail["artifacts"]
                    assert type(artifact["size"]) is int and artifact["size"] == len(archive), artifact
                    return job, artifact, detail, elapsed
                assert detail["artifacts"] == [], detail
                return job, None, detail, elapsed
            time.sleep(0.05)
        raise TimeoutError(f"socket job {job} timed out")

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
        request(
            "worker/register",
            {"id": remote_worker, "arch": arch, "kinds": ["arch-pkg", "custom"], "labels": ["remote-only"]},
        )
        pkgbuild = request("blobs", b"pkgname=demo\n")["sha256"]

        # 1. Standard .PKGINFO conflict key -> conflicts API field, plus display order and list omission.
        name = "demo-1.4-3-any.pkg.tar.xz"
        data = package(name, core + (
            "pkgdesc = fixture = résumé\nurl = https://example.invalid/demo\n"
            "license = MIT\nlicense = BSD-2-Clause\n"
            "depend = glibc>=2\ndepend = glibc>=2\n"
            "optdepend = bash: interactive use\nprovides = demo-api=2\n"
            "conflict = old-demo\nconflict = legacy-demo\n"
            "conflicts = ignored-plural\n"
            "size = 5\npackager = ignored\n"
        ).encode())
        job, artifact, _, _ = build_remote(name, data)
        expected = {
            "pkgname": "demo", "pkgver": "2:1.4-3", "arch": "any",
            "pkgdesc": "fixture = résumé", "url": "https://example.invalid/demo",
            "license": ["MIT", "BSD-2-Clause"], "depend": ["glibc>=2", "glibc>=2"],
            "optdepend": ["bash: interactive use"], "provides": ["demo-api=2"],
            "conflicts": ["old-demo", "legacy-demo"],
        }
        assert artifact["pkginfo"] == expected, artifact
        for field in ("pkgname", "pkgver", "arch"):
            assert artifact[field] == expected[field]
        assert request(f"jobs/{job}/artifacts")["artifacts"] == [artifact]
        assert request(f"jobs/{job}/diagnosis")["job"]["artifacts"] == [artifact]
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
        assert "old-demo, legacy-demo" in verbose
        # P2-4: Fixed logical field order in kilnc status --verbose.
        section = verbose.split(f".PKGINFO for {name}\n", 1)[1]
        rendered_fields = [line.split()[0] for line in section.splitlines()[1:] if line.strip()]
        assert rendered_fields == [
            "pkgname", "pkgver", "pkgdesc", "url", "arch",
            "license", "depend", "optdepend", "provides", "conflicts",
        ], rendered_fields
        assert json.loads(status(job, "--json"))["artifacts"] == [artifact]

        # 2. Real makepkg artifact through both remote and socket workers (P1-1 + P2-5).
        real_pkg = make_real_makepkg_package(root / "makepkg-real")
        real_bytes = real_pkg.read_bytes()
        raw_pkginfo = subprocess.check_output([bsdtar, "-xqOf", str(real_pkg), "--", ".PKGINFO"], text=True)
        assert "conflict = legacy-demo" in raw_pkginfo and "conflict = old-demo" in raw_pkginfo
        _, real_remote, _, _ = build_remote(real_pkg.name, real_bytes)
        _, real_socket, _, _ = build_socket(real_pkg.name, real_bytes)
        assert real_remote["pkginfo"] == real_socket["pkginfo"], (real_remote, real_socket)
        assert real_remote["pkginfo"] == {
            "pkgname": "real-demo",
            "pkgver": "1.2.3-1",
            "arch": "x86_64",
            "pkgdesc": "Real makepkg package",
            "url": "https://example.org/real-demo",
            "license": ["MIT", "Apache-2.0"],
            "depend": ["glibc>=2"],
            "optdepend": ["bash: shell helper"],
            "provides": ["real-api=1"],
            "conflicts": ["legacy-demo", "old-demo"],
        }, real_remote

        # 3. Legacy DB records without pkginfo, empty pkginfo {}, and custom non-arch artifacts.
        with sqlite3.connect(storage / "builder.db") as db:
            manifest, = db.execute("select artifacts from builder_jobs where id=?", (job,)).fetchone()
            stored, = json.loads(manifest)
            assert stored == {key: value for key, value in artifact.items() if key != "url"}
            legacy_stored = dict(stored)
            del legacy_stored["pkginfo"]
            legacy = db.execute(
                "insert into builder_jobs(arch, profile, spec, status, artifacts) values(?, ?, '{}', 'success', ?)",
                (arch, f"extra-{arch}", json.dumps([legacy_stored])),
            ).lastrowid
            empty_pkginfo_stored = dict(stored, pkginfo={})
            empty_job = db.execute(
                "insert into builder_jobs(arch, profile, spec, status, artifacts) values(?, ?, '{}', 'success', ?)",
                (arch, f"extra-{arch}", json.dumps([empty_pkginfo_stored])),
            ).lastrowid
        old, = json.loads(status(legacy, "--json"))["artifacts"]
        assert "pkginfo" not in old and old["size"] == artifact["size"] and "token=" in old["url"]
        assert ".PKGINFO" not in status(legacy, "--verbose")
        assert ".PKGINFO" not in status(empty_job, "--verbose")
        _, generic, _, _ = build_remote("image.bin", b"custom artifact", kind="custom")
        assert "pkginfo" not in generic

        # 4. Controlled degradation of invalid/over-limit optional fields on both remote and socket workers.
        degraded_meta = (
            core
            + b"pkgdesc = bad\xff\n"
            + b"url = " + b"x" * 2049 + b"\n"
            + b"depend = repeated\n" * 129
            + b"conflict = old\n" * 129
            + "optdepend = bad\u009b31m\n".encode("utf-8")
            + b"provides =    \n"
            + b"license = MIT\n"
        )
        degraded_pkg = package("degraded.pkg.tar.zst", degraded_meta)
        for runner in (build_remote, build_socket):
            d_job, degraded, _, _ = runner("degraded.pkg.tar.zst", degraded_pkg)
            assert degraded["pkginfo"] == {
                **{key: expected[key] for key in ("pkgname", "pkgver", "arch")},
                "license": ["MIT"],
            }, degraded
            log = request(f"jobs/{d_job}/log")["text"]
            for field in ("pkgdesc", "url", "depend", "conflicts", "optdepend", "provides"):
                assert f"WARNING: degraded.pkg.tar.zst: .PKGINFO omitted {field}" in log, log

        # 5. Exact 65536-byte boundary succeeds, 65537 bytes fails closed (P2-5 + P1-3).
        exact_64k = core + b"#" * (65536 - len(core))
        assert len(exact_64k) == 65536
        exact_64k_pkg = package("exact64k.pkg.tar.zst", exact_64k)
        for runner in (build_remote, build_socket):
            _, exact_art, _, _ = runner("exact64k.pkg.tar.zst", exact_64k_pkg)
            assert exact_art["pkginfo"] == {key: expected[key] for key in ("pkgname", "pkgver", "arch")}

        over_64k = core + b"#" * (65537 - len(core))
        assert len(over_64k) == 65537
        over_64k_pkg = package("over64k.pkg.tar.zst", over_64k)
        for runner in (build_remote, build_socket):
            _, _, det, _ = runner("over64k.pkg.tar.zst", over_64k_pkg, expect_status="failed")
            assert "65536-byte extraction limit" in det["error"], det

        # 6. Large high-compression-ratio trailing payload completes fast via bsdtar -q (P1-2).
        bomb_ok_bytes = make_bomb_tar_zst(
            root / "bomb-ok-1-1-x86_64.pkg.tar.zst",
            b"pkgname = bomb-ok\npkgver = 1-1\narch = x86_64\nconflict = bomb-old\n",
            zero_gib=16,
        )
        _, bomb_art, _, bomb_elapsed = build_remote(
            "bomb-ok-1-1-x86_64.pkg.tar.zst", bomb_ok_bytes, expected_version="1-1"
        )
        assert bomb_elapsed < 2.0, f"expected fast -q extraction, took {bomb_elapsed:.3f}s"
        assert bomb_art["pkginfo"] == {
            "pkgname": "bomb-ok", "pkgver": "1-1", "arch": "x86_64", "conflicts": ["bomb-old"],
        }, bomb_art

        bomb_bad_bytes = make_bomb_tar_zst(
            root / "bomb-bad-9-1-aarch64.pkg.tar.zst",
            b"pkgname = bomb-bad\npkgver = 9-1\narch = aarch64\n",
            zero_gib=16,
        )
        _, _, bomb_bad_det, bomb_bad_elapsed = build_remote(
            "bomb-bad-9-1-aarch64.pkg.tar.zst",
            bomb_bad_bytes,
            expected_version="1-1",
            expect_status="failed",
        )
        assert bomb_bad_elapsed < 2.0, f"expected fast -q rejection, took {bomb_bad_elapsed:.3f}s"
        assert "artifact architecture mismatch" in bomb_bad_det["error"], bomb_bad_det

        # 7. Fail-closed validation on BOTH remote and socket workers (P1-3 + P2-5).
        sym_info = tarfile.TarInfo(".PKGINFO")
        sym_info.type = tarfile.SYMTYPE
        sym_info.linkname = "/etc/hostname"
        symlink_pkg = tar_zst_entries([(sym_info, None)])

        missing_pkginfo_pkg = tar_zst_entries([(tarfile.TarInfo("usr/bin/a"), b"hi")])
        two_pkginfo_pkg = tar_zst_entries([
            (tarfile.TarInfo(".PKGINFO"), b"pkgname = a\npkgver = 9-1\narch = aarch64\n"),
            (tarfile.TarInfo(".PKGINFO"), b"pkgname = b\npkgver = 8-1\narch = riscv64\n"),
        ])
        padded_wrong_pkg = package(
            "padded-wrong.pkg.tar.zst",
            b"pkgname = demo\npkgver = 9.9-1\narch = aarch64\n" + b"#" * (64 * 1024),
        )
        dup_core_pkg = package(
            "dup-core.pkg.tar.zst",
            b"pkgname = demo\npkgver = 9.9-1\npkgver = 9.9-1\narch = aarch64\narch = aarch64\n",
        )
        bad_name_pkg = package(
            "bad-core.pkg.tar.zst",
            b"pkgname = bad/name\npkgver = 1-1\narch = x86_64\n",
        )
        wrong_arch_pkg = package(
            "wrong-arch.pkg.tar.zst",
            b"pkgname = demo\npkgver = 1-1\narch = aarch64\n",
        )
        wrong_ver_pkg = package(
            "wrong-ver.pkg.tar.zst",
            b"pkgname = demo\npkgver = 2-1\narch = x86_64\n",
        )

        fail_closed_cases = [
            ("garbage.pkg.tar.zst", b"THIS IS NOT A TAR ARCHIVE AT ALL", "bsdtar failed"),
            ("missing-pkginfo.pkg.tar.zst", missing_pkginfo_pkg, "bsdtar failed"),
            ("symlink-pkginfo.pkg.tar.zst", symlink_pkg, "missing pkgname"),
            ("two-pkginfo.pkg.tar.zst", two_pkginfo_pkg, "artifact architecture mismatch"),
            ("padded-wrong.pkg.tar.zst", padded_wrong_pkg, "extraction limit"),
            ("dup-core.pkg.tar.zst", dup_core_pkg, "duplicate field"),
            ("bad-core.pkg.tar.zst", bad_name_pkg, "invalid pkgname"),
            ("wrong-arch.pkg.tar.zst", wrong_arch_pkg, "artifact architecture mismatch"),
            ("wrong-ver.pkg.tar.zst", wrong_ver_pkg, "expected package version 1-1, built 2-1"),
        ]
        for fname, payload, expected_error in fail_closed_cases:
            for runner_name, runner in (("remote", build_remote), ("socket", build_socket)):
                _, _, det, _ = runner(
                    fname, payload, expected_version="1-1", expect_status="failed"
                )
                assert expected_error in (det["error"] or ""), (runner_name, fname, det)

        # 8. Timeout fails closed and reaps child bsdtar process.
        t_job, _, t_det, _ = build_remote(
            "timeout.pkg.tar.zst", package("timeout.pkg.tar.zst", core), expect_status="failed"
        )
        assert "extraction timed out" in t_det["error"], t_det
        pid = int(pidfile.read_text())
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            pass
        else:
            raise AssertionError(f"extractor {pid} still running")

        # 9. A full page of large summaries stays under kilnc's 8 MiB response limit.
        name = "large-summary.pkg.tar.zst"
        values = ("optdepend = demo: " + "\\" * 2000 + "\n").encode() * 30
        bulk_job, _, _, _ = build_remote(name, package(name, core + values))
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
        listener.close()
        process.terminate()
        process.wait(timeout=10)

print("builder pkginfo ok")
