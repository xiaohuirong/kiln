#!/usr/bin/env python3
"""End-to-end integration tests for `kilnc image` and standalone image service packaging."""
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlparse


ROOT = Path(__file__).resolve().parent.parent
KILNC = ROOT / "target" / "debug" / "kilnc"
CONTROLLER = ROOT / "target" / "debug" / "kiln-image-controller"
PREFIX = "/api/build/v1/"
CAPABILITY = {
    "backend": "arch_image",
    "arch": "x86_64",
    "target_format": "iso",
    "recipe_schema": 1,
}
RSS_LIMIT_KIB = 256 * 1024


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_for(predicate, deadline: float = 15.0):
    start = time.monotonic()
    while time.monotonic() - start < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError("condition timed out")


def proc_tree_rss_kib(pid: int) -> int:
    path = Path(f"/proc/{pid}")
    try:
        kb = int(
            next(
                line.split()[1]
                for line in (path / "status").read_text().splitlines()
                if line.startswith("VmRSS:")
            )
        )
        for task in (path / "task").iterdir():
            try:
                for child in (task / "children").read_text().split():
                    kb += proc_tree_rss_kib(int(child))
            except FileNotFoundError:
                continue
        return kb
    except (FileNotFoundError, ProcessLookupError, StopIteration):
        return 0


def run_kilnc(args, env=None, timeout=60):
    merged_env = dict(os.environ)
    # Isolate from host XDG/HOME configs and any ambient KILN_IMAGE_* vars.
    for key in list(merged_env):
        if key.startswith("KILN_IMAGE_"):
            del merged_env[key]
    merged_env["XDG_CONFIG_HOME"] = "/nonexistent-kiln-test-xdg"
    merged_env["HOME"] = "/nonexistent-kiln-test-home"
    if env:
        merged_env.update(env)
    return subprocess.run(
        [str(KILNC), *args],
        capture_output=True,
        text=True,
        env=merged_env,
        timeout=timeout,
    )


class MockImageServer:
    """Unprivileged /api/build/v1 mock controller backed by SQLite for CI and fault injection."""

    def __init__(self, tmp_dir: Path):
        self.tmp_dir = tmp_dir
        self.db_path = tmp_dir / "mock-images.sqlite3"
        self.conn = sqlite3.connect(self.db_path, check_same_thread=False)
        self.lock = threading.Lock()
        self.conn.execute(
            """
            CREATE TABLE jobs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                status TEXT NOT NULL,
                generation INTEGER,
                manifest_json TEXT,
                error_json TEXT
            )
            """
        )
        self.conn.commit()
        self.client_token = "client-" + secrets.token_hex(24)
        self.recipe = {
            "id": "arch-minimal",
            "revision": "1",
            "schema": 1,
            "sha256": "a" * 64,
        }
        self.logs: dict[tuple[int, int], bytearray] = {}
        self.sealed: dict[tuple[int, int], bool] = {}
        # (job_id, name) -> dict(path=Path|None, size=int, sha256=str, corrupt=bool,
        #                       etag_override=str|None, force_416_once=bool, stream_pattern=bytes|None)
        self.artifacts: dict[tuple[int, str], dict] = {}
        self.download_requests: list[dict] = []
        self.port = free_port()
        self.httpd = ThreadingHTTPServer(("127.0.0.1", self.port), self._make_handler())
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)
        self.conn.close()

    def job_count(self) -> int:
        with self.lock:
            return self.conn.execute("SELECT COUNT(*) FROM jobs").fetchone()[0]

    def set_running(self, job_id: int, generation: int = 1):
        with self.lock:
            self.conn.execute(
                "UPDATE jobs SET status='running', generation=? WHERE id=?",
                (generation, job_id),
            )
            self.conn.commit()
            self.logs.setdefault((job_id, generation), bytearray())
            self.sealed[(job_id, generation)] = False

    def append_log(self, job_id: int, generation: int, text: str):
        with self.lock:
            self.logs.setdefault((job_id, generation), bytearray()).extend(text.encode("utf-8"))

    def seal_and_succeed(self, job_id: int, generation: int, artifacts_spec: list[dict]):
        manifest_artifacts = []
        with self.lock:
            for spec in artifacts_spec:
                name = spec["name"]
                self.artifacts[(job_id, name)] = dict(spec)
                manifest_artifacts.append(
                    {
                        "name": name,
                        "bytes": spec["size"],
                        "sha256": spec["sha256"],
                    }
                )
            manifest = {
                "attempt": {"job_id": job_id, "generation": generation},
                "recipe": self.recipe,
                "capability": CAPABILITY,
                "artifacts": manifest_artifacts,
            }
            self.sealed[(job_id, generation)] = True
            self.conn.execute(
                "UPDATE jobs SET status='succeeded', generation=?, manifest_json=? WHERE id=?",
                (generation, json.dumps(manifest), job_id),
            )
            self.conn.commit()

    def seal_and_fail(self, job_id: int, generation: int, code: str, message: str):
        with self.lock:
            self.sealed[(job_id, generation)] = True
            err = {"code": code, "message": message}
            self.conn.execute(
                "UPDATE jobs SET status='failed', generation=?, error_json=? WHERE id=?",
                (generation, json.dumps(err), job_id),
            )
            self.conn.commit()

    def _job_json(self, job_id: int):
        row = self.conn.execute(
            "SELECT id, status, generation, manifest_json, error_json FROM jobs WHERE id=?",
            (job_id,),
        ).fetchone()
        if not row:
            return None
        jid, status, gen, manifest_json, error_json = row
        if status == "queued":
            state = {"status": "queued"}
        elif status in ("running", "cancelling"):
            state = {"status": status, "generation": gen}
        elif status == "succeeded":
            state = {"status": "succeeded", "manifest": json.loads(manifest_json)}
        elif status == "failed":
            state = {"status": "failed", "generation": gen, "error": json.loads(error_json)}
        elif status == "cancelled":
            state = {"status": "cancelled"}
            if gen is not None:
                state["generation"] = gen
        else:
            raise AssertionError(f"unexpected status {status}")
        return {"id": jid, "state": state}

    def _make_handler(self):
        srv = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format, *args):
                pass

            def send_json(self, status: int, payload: dict, extra_headers=None):
                body = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                for k, v in (extra_headers or {}).items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(body)

            def check_auth(self) -> bool:
                auth = self.headers.get("Authorization")
                if not auth or not auth.startswith("Bearer ") or len(auth) <= 7:
                    self.send_json(
                        401,
                        {"code": "UNAUTHENTICATED", "message": "Bearer credential required"},
                        {"WWW-Authenticate": "Bearer"},
                    )
                    return False
                if auth[7:] != srv.client_token:
                    self.send_json(
                        403,
                        {"code": "FORBIDDEN", "message": "invalid image credential or role"},
                    )
                    return False
                return True

            def do_GET(self):
                parsed = urlparse(self.path)
                if not parsed.path.startswith(PREFIX):
                    self.send_json(404, {"code": "NOT_FOUND", "message": "not found"})
                    return
                if not self.check_auth():
                    return
                parts = parsed.path[len(PREFIX) :].split("/")
                if parts == ["recipes", "arch-minimal", "revisions", "1"]:
                    self.send_json(200, srv.recipe)
                    return
                if len(parts) == 2 and parts[0] == "jobs":
                    try:
                        jid = int(parts[1])
                    except ValueError:
                        self.send_json(404, {"code": "NOT_FOUND", "message": "job not found"})
                        return
                    with srv.lock:
                        job = srv._job_json(jid)
                    if job is None:
                        self.send_json(404, {"code": "NOT_FOUND", "message": "job not found"})
                    else:
                        self.send_json(200, job)
                    return
                if (
                    len(parts) == 5
                    and parts[0] == "jobs"
                    and parts[2] == "attempts"
                    and parts[4] == "logs"
                ):
                    jid, gen = int(parts[1]), int(parts[3])
                    qs = parse_qs(parsed.query)
                    cursor = int(qs.get("cursor", ["0"])[0])
                    with srv.lock:
                        buf = srv.logs.get((jid, gen))
                        if buf is None:
                            self.send_json(404, {"code": "NOT_FOUND", "message": "attempt not found"})
                            return
                        if cursor > len(buf):
                            self.send_json(
                                400,
                                {"code": "INVALID_REQUEST", "message": "cursor beyond log end"},
                            )
                            return
                        chunk = bytes(buf[cursor : cursor + 65536])
                        text = chunk.decode("utf-8")
                        sealed = srv.sealed.get((jid, gen), False)
                    self.send_json(
                        200,
                        {"next_cursor": cursor + len(chunk), "text": text, "sealed": sealed},
                    )
                    return
                if len(parts) == 4 and parts[0] == "jobs" and parts[2] == "artifacts":
                    jid = int(parts[1])
                    name = parts[3]
                    self._handle_download(jid, name)
                    return
                self.send_json(404, {"code": "NOT_FOUND", "message": "not found"})

            def _handle_download(self, jid: int, name: str):
                with srv.lock:
                    spec = srv.artifacts.get((jid, name))
                    if spec is None:
                        self.send_json(404, {"code": "NOT_FOUND", "message": "artifact not found"})
                        return
                    size = spec["size"]
                    etag = spec.get("etag_override") or f'"{spec["sha256"]}"'
                    rng = self.headers.get("Range")
                    if_range = self.headers.get("If-Range")
                    srv.download_requests.append(
                        {"job_id": jid, "name": name, "range": rng, "if_range": if_range}
                    )
                    if spec.get("force_416_always") or (rng and spec.get("force_416_once")):
                        if spec.get("force_416_once"):
                            spec["force_416_once"] = False
                        self.send_json(
                            416,
                            {
                                "code": "RANGE_NOT_SATISFIABLE",
                                "message": "unsatisfiable byte range",
                            },
                            {"Content-Range": f"bytes */{size}"},
                        )
                        return

                use_range = rng is not None and (if_range is None or if_range == etag)
                if use_range:
                    m = re.fullmatch(r"bytes=(\d+)-(\d*)", rng.strip())
                    if not m:
                        self.send_json(
                            416,
                            {
                                "code": "RANGE_NOT_SATISFIABLE",
                                "message": "unsatisfiable byte range",
                            },
                            {"Content-Range": f"bytes */{size}"},
                        )
                        return
                    start = int(m.group(1))
                    end = int(m.group(2)) if m.group(2) else size - 1
                    end = min(end, size - 1)
                    if start > end or start >= size:
                        self.send_json(
                            416,
                            {
                                "code": "RANGE_NOT_SATISFIABLE",
                                "message": "unsatisfiable byte range",
                            },
                            {"Content-Range": f"bytes */{size}"},
                        )
                        return
                    length = end - start + 1
                    self.send_response(206)
                    self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
                else:
                    start, end, length = 0, size - 1, size
                    self.send_response(200)

                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(length))
                self.send_header("Accept-Ranges", "bytes")
                self.send_header("ETag", etag)
                self.end_headers()

                remaining = length
                if spec.get("path") is not None:
                    with Path(spec["path"]).open("rb") as fh:
                        fh.seek(start)
                        first = True
                        while remaining > 0:
                            chunk = fh.read(min(128 * 1024, remaining))
                            if not chunk:
                                break
                            if first and spec.get("corrupt"):
                                chunk = bytes([chunk[0] ^ 0xFF]) + chunk[1:]
                                first = False
                            self.wfile.write(chunk)
                            remaining -= len(chunk)
                else:
                    block = spec["stream_block"]
                    pos = start
                    while remaining > 0:
                        off = pos % len(block)
                        take = min(remaining, len(block) - off)
                        self.wfile.write(block[off : off + take])
                        pos += take
                        remaining -= take

            def do_POST(self):
                parsed = urlparse(self.path)
                if not parsed.path.startswith(PREFIX):
                    self.send_json(404, {"code": "NOT_FOUND", "message": "not found"})
                    return
                if not self.check_auth():
                    return
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length > 0 else b""
                parts = parsed.path[len(PREFIX) :].split("/")
                if parts == ["jobs"]:
                    body = json.loads(raw)
                    target = body.get("target", {})
                    if target.get("backend") != "arch_image":
                        self.send_json(
                            400,
                            {
                                "code": "UNSUPPORTED_TARGET",
                                "message": "unsupported image target",
                                "field": "/target/backend",
                            },
                        )
                        return
                    if target.get("arch") != "x86_64":
                        self.send_json(
                            400,
                            {
                                "code": "UNSUPPORTED_TARGET",
                                "message": "unsupported image target",
                                "field": "/target/arch",
                            },
                        )
                        return
                    if target.get("target_format") != "iso":
                        self.send_json(
                            400,
                            {
                                "code": "UNSUPPORTED_TARGET",
                                "message": "unsupported image target",
                                "field": "/target/target_format",
                            },
                        )
                        return
                    pkgs = target.get("packages", [])
                    seen = set()
                    for idx, pkg in enumerate(pkgs):
                        if (
                            not isinstance(pkg, str)
                            or not re.fullmatch(r"[a-z0-9][a-z0-9@._+-]*", pkg)
                            or pkg in seen
                        ):
                            self.send_json(
                                400,
                                {
                                    "code": "INVALID_REQUEST",
                                    "message": "invalid or duplicate package name",
                                    "field": f"/target/packages/{idx}",
                                },
                            )
                            return
                        seen.add(pkg)
                        if pkg == "gnome":
                            self.send_json(
                                400,
                                {
                                    "code": "PACKAGE_GROUP",
                                    "message": "package is not an approved individual package",
                                    "field": f"/target/packages/{idx}",
                                },
                            )
                            return
                        if pkg not in ("tree", "vim", "curl"):
                            self.send_json(
                                400,
                                {
                                    "code": "UNKNOWN_PACKAGE",
                                    "message": "package is not an approved individual package",
                                    "field": f"/target/packages/{idx}",
                                },
                            )
                            return
                    with srv.lock:
                        cur = srv.conn.execute("INSERT INTO jobs(status) VALUES ('queued')")
                        jid = cur.lastrowid
                        srv.conn.commit()
                        job = srv._job_json(jid)
                    self.send_json(202, job)
                    return
                if len(parts) == 3 and parts[0] == "jobs" and parts[2] == "cancel":
                    jid = int(parts[1])
                    with srv.lock:
                        job = srv._job_json(jid)
                        if job is None:
                            self.send_json(404, {"code": "NOT_FOUND", "message": "job not found"})
                            return
                        st = job["state"]["status"]
                        if st == "queued":
                            srv.conn.execute("UPDATE jobs SET status='cancelled' WHERE id=?", (jid,))
                        elif st == "running":
                            srv.conn.execute(
                                "UPDATE jobs SET status='cancelling' WHERE id=?", (jid,)
                            )
                        elif st in ("cancelling", "cancelled"):
                            pass
                        else:
                            self.send_json(
                                409,
                                {
                                    "code": "CONFLICT",
                                    "message": f"cannot cancel job in terminal state {st}",
                                },
                            )
                            return
                        srv.conn.commit()
                        job = srv._job_json(jid)
                    self.send_json(200, job)
                    return
                self.send_json(404, {"code": "NOT_FOUND", "message": "not found"})

        return Handler


def test_mock_suite():
    with tempfile.TemporaryDirectory(prefix="kilnc-image-mock-") as td:
        tmp = Path(td)
        server = MockImageServer(tmp)
        try:
            token_file = tmp / "client.token"
            token_file.write_text(server.client_token + "\n")
            token_file.chmod(0o600)
            base_args = ["--url", server.url, "--token-file", str(token_file)]

            # 1) Config isolation: legacy package builder client.toml must NOT be reused by kilnc image.
            legacy_cfg = tmp / "legacy-client.toml"
            legacy_cfg.write_text(
                f'url = "{server.url}"\nkey = "{server.client_token}"\n'
            )
            res = run_kilnc(["-c", str(legacy_cfg), "image", "status", "1"])
            assert res.returncode == 2, (res.returncode, res.stderr)
            assert server.client_token not in res.stderr and server.client_token not in res.stdout

            # Dedicated [image] table in client.toml works and never leaks token.
            combined_cfg = tmp / "combined-client.toml"
            combined_cfg.write_text(
                f'url = "http://127.0.0.1:9"\nkey = "unused-pkg-key"\n\n'
                f'[image]\nurl = "{server.url}"\ntoken_file = "client.token"\n'
            )

            # 2) Auth negative cases: missing token (401) and wrong token (403), table & --json.
            for mode_args in ([], ["--json"]):
                res_401 = run_kilnc(["image", "--url", server.url, "status", "1", *mode_args])
                assert res_401.returncode == 3, (res_401.returncode, res_401.stderr)
                assert "UNAUTHENTICATED" in res_401.stderr

                wrong_tok = "wrong-secret-token-" + secrets.token_hex(12)
                res_403 = run_kilnc(
                    ["image", "--url", server.url, "--token", wrong_tok, "status", "1", *mode_args]
                )
                assert res_403.returncode == 3, (res_403.returncode, res_403.stderr)
                assert "FORBIDDEN" in res_403.stderr
                assert wrong_tok not in res_403.stdout and wrong_tok not in res_403.stderr

            # 3) Admission 4xx negative cases: SQLite jobs count MUST stay 0.
            admission_cases = [
                (["--format", "vhdx"], "UNSUPPORTED_TARGET", "/target/target_format"),
                (["--arch", "aarch64"], "UNSUPPORTED_TARGET", "/target/arch"),
                (["--package", "../foo"], "INVALID_REQUEST", "/target/packages/0"),
                (["--package", "tree", "--package", "tree"], "INVALID_REQUEST", "/target/packages/1"),
                (["--package", "gnome"], "PACKAGE_GROUP", "/target/packages/0"),
                (["--package", "not-approved-pkg"], "UNKNOWN_PACKAGE", "/target/packages/0"),
                (["--recipe", "unknown@1"], "UNKNOWN_RECIPE", "/recipe"),
                (["--recipe", "arch-minimal", "--recipe-version", "999"], "UNKNOWN_RECIPE", "/recipe"),
            ]
            for extra, expected_code, expected_field in admission_cases:
                for as_json in (False, True):
                    flags = ["--json"] if as_json else []
                    res = run_kilnc(["image", *base_args, "submit", *extra, *flags])
                    assert res.returncode == 2, (extra, as_json, res.returncode, res.stderr)
                    assert res.stdout == "", res.stdout
                    if as_json:
                        err = json.loads(res.stderr)["error"]
                        assert err["code"] == expected_code, (extra, err)
                        assert err["field"] == expected_field, (extra, err)
                        assert err["exit_code"] == 2
                    else:
                        assert expected_code in res.stderr, (extra, res.stderr)
                        assert expected_field in res.stderr, (extra, res.stderr)
            assert server.job_count() == 0, f"expected 0 jobs after 4xx rejections, got {server.job_count()}"

            # 4) Positive flow: submit -> status -> logs (cursor + --follow) -> download.
            sub_json = run_kilnc(
                [
                    "-c",
                    str(combined_cfg),
                    "image",
                    "submit",
                    "--recipe",
                    "arch-minimal@1",
                    "--arch",
                    "x86_64",
                    "--format",
                    "iso",
                    "--package",
                    "tree",
                    "--json",
                ]
            )
            assert sub_json.returncode == 0, sub_json.stderr
            submitted = json.loads(sub_json.stdout)
            job_id = submitted["id"]
            assert submitted["status"] == "queued"
            assert server.client_token not in sub_json.stdout

            # Status while queued (table & --json).
            st_tbl = run_kilnc(["image", *base_args, "status", str(job_id)])
            assert st_tbl.returncode == 0 and "queued" in st_tbl.stdout
            assert server.client_token not in st_tbl.stdout

            # Transition to running and stream logs with cursor resumption + --follow.
            server.set_running(job_id, 1)
            chunk1 = "阶段一：准备构建环境\n"
            chunk2 = "阶段二：生成 ISO 完成\n"
            server.append_log(job_id, 1, chunk1)

            log1 = run_kilnc(["image", *base_args, "logs", str(job_id), "--cursor", "0", "--json"])
            assert log1.returncode == 0, log1.stderr
            p1 = json.loads(log1.stdout)
            assert p1["text"] == chunk1 and p1["next_cursor"] == len(chunk1.encode("utf-8"))
            assert p1["sealed"] is False

            # Prepare real artifact bytes for job_id.
            iso_bytes = (b"ARCHISO-PR-C-TEST-DATA-" * 4096) + b"TAIL-MARKER"
            iso_file = tmp / "server-fixture.iso"
            iso_file.write_bytes(iso_bytes)
            iso_sha = hashlib.sha256(iso_bytes).hexdigest()

            def finish_job_later():
                time.sleep(0.25)
                server.append_log(job_id, 1, chunk2)
                time.sleep(0.15)
                server.seal_and_succeed(
                    job_id,
                    1,
                    [
                        {
                            "name": "arch-minimal-x86_64.iso",
                            "path": iso_file,
                            "size": len(iso_bytes),
                            "sha256": iso_sha,
                        }
                    ],
                )

            bg = threading.Thread(target=finish_job_later)
            bg.start()
            follow_res = run_kilnc(
                [
                    "image",
                    *base_args,
                    "logs",
                    str(job_id),
                    "--after",
                    str(p1["next_cursor"]),
                    "--follow",
                    "--json",
                ]
            )
            bg.join(timeout=5)
            assert follow_res.returncode == 0, follow_res.stderr
            events = [json.loads(line) for line in follow_res.stdout.splitlines() if line.strip()]
            assert any(e["event"] == "chunk" and e["text"] == chunk2 for e in events), events
            assert events[-1]["event"] == "end" and events[-1]["status"] == "succeeded"

            # Status when succeeded (table & --json).
            st_done = run_kilnc(["image", *base_args, "status", str(job_id), "--json"])
            assert st_done.returncode == 0, st_done.stderr
            st_obj = json.loads(st_done.stdout)
            assert st_obj["status"] == "succeeded"
            assert st_obj["artifacts"][0]["sha256"] == iso_sha
            assert server.client_token not in st_done.stdout

            # Full download -> atomic publish, .part cleaned up, SHA-256 verified.
            out_iso = tmp / "out" / "arch-minimal-x86_64.iso"
            dl1 = run_kilnc(
                ["image", *base_args, "download", str(job_id), "-o", str(out_iso), "--json"]
            )
            assert dl1.returncode == 0, dl1.stderr
            dl1_obj = json.loads(dl1.stdout)
            assert dl1_obj["bytes"] == len(iso_bytes) and dl1_obj["sha256"] == iso_sha
            assert dl1_obj["resumed"] is False and dl1_obj["restarted"] is False
            assert out_iso.read_bytes() == iso_bytes
            assert not (out_iso.parent / (out_iso.name + ".part")).exists()
            assert not (out_iso.parent / (out_iso.name + ".part.meta")).exists()

            # Existing destination without --force -> exit 4, original content & mtime intact.
            out_iso.write_bytes(b"KEEP-ME-UNTOUCHED")
            os.utime(out_iso, (1700000000, 1700000000))
            orig_stat = out_iso.stat()
            refused = run_kilnc(["image", *base_args, "download", str(job_id), "-o", str(out_iso)])
            assert refused.returncode == 4, (refused.returncode, refused.stderr)
            assert out_iso.read_bytes() == b"KEEP-ME-UNTOUCHED"
            assert out_iso.stat().st_mtime_ns == orig_stat.st_mtime_ns

            # 5) Resume with matching strong ETag (206 Partial Content).
            resumed_dest = tmp / "resumed.iso"
            split = len(iso_bytes) // 3
            part_file = tmp / "resumed.iso.part"
            meta_file = tmp / "resumed.iso.part.meta"
            part_file.write_bytes(iso_bytes[:split])
            meta_file.write_text(
                json.dumps(
                    {
                        "job_id": job_id,
                        "artifact": "arch-minimal-x86_64.iso",
                        "etag": f'"{iso_sha}"',
                        "bytes": len(iso_bytes),
                    }
                )
            )
            server.download_requests.clear()
            dl_resume = run_kilnc(
                ["image", *base_args, "download", str(job_id), "-o", str(resumed_dest), "--json"]
            )
            assert dl_resume.returncode == 0, dl_resume.stderr
            r_obj = json.loads(dl_resume.stdout)
            assert r_obj["resumed"] is True and r_obj["resume_offset"] == split
            assert resumed_dest.read_bytes() == iso_bytes
            assert server.download_requests[-1]["range"] == f"bytes={split}-"
            assert server.download_requests[-1]["if_range"] == f'"{iso_sha}"'

            # 6) If-Range mismatch -> server returns 200 full body -> client MUST truncate & rewrite!
            mismatch_dest = tmp / "mismatch.iso"
            mismatch_part = tmp / "mismatch.iso.part"
            mismatch_meta = tmp / "mismatch.iso.part.meta"
            # Write deliberately DIFFERENT prefix bytes with a stale strong ETag.
            mismatch_part.write_bytes(b"STALE-CORRUPT-PREFIX-" * 100)
            mismatch_meta.write_text(
                json.dumps(
                    {
                        "job_id": job_id,
                        "artifact": "arch-minimal-x86_64.iso",
                        "etag": '"' + ("0" * 64) + '"',
                        "bytes": len(iso_bytes),
                    }
                )
            )
            server.download_requests.clear()
            dl_mismatch = run_kilnc(
                ["image", *base_args, "download", str(job_id), "-o", str(mismatch_dest), "--json"]
            )
            assert dl_mismatch.returncode == 0, dl_mismatch.stderr
            m_obj = json.loads(dl_mismatch.stdout)
            assert m_obj["resumed"] is False and m_obj["restarted"] is True
            assert mismatch_dest.read_bytes() == iso_bytes
            assert server.download_requests[-1]["if_range"] == '"' + ("0" * 64) + '"'

            # 7) 416 Range Not Satisfiable recovery -> retries fresh full GET and succeeds.
            r416_dest = tmp / "r416.iso"
            (tmp / "r416.iso.part").write_bytes(iso_bytes[:512])
            with server.lock:
                server.artifacts[(job_id, "arch-minimal-x86_64.iso")]["force_416_once"] = True
            dl_416 = run_kilnc(
                ["image", *base_args, "download", str(job_id), "-o", str(r416_dest), "--json"]
            )
            assert dl_416.returncode == 0, dl_416.stderr
            assert json.loads(dl_416.stdout)["restarted"] is True
            assert r416_dest.read_bytes() == iso_bytes

            # 7b) Persistent unrecoverable 416 (both Range and full retry return 416) -> exit 6 (table & --json).
            with server.lock:
                server.artifacts[(job_id, "arch-minimal-x86_64.iso")]["force_416_always"] = True
            try:
                for as_json in (False, True):
                    p416_dest = tmp / (f"p416-{'json' if as_json else 'table'}.iso")
                    (tmp / (p416_dest.name + ".part")).write_bytes(iso_bytes[:512])
                    server.download_requests.clear()
                    flags = ["--json"] if as_json else []
                    dl_p416 = run_kilnc(
                        ["image", *base_args, "download", str(job_id), "-o", str(p416_dest), *flags]
                    )
                    assert dl_p416.returncode == 6, (as_json, dl_p416.returncode, dl_p416.stderr)
                    assert dl_p416.stdout == "", dl_p416.stdout
                    assert not p416_dest.exists()
                    assert len(server.download_requests) == 2, server.download_requests
                    assert server.download_requests[0]["range"] == "bytes=512-"
                    assert server.download_requests[1]["range"] is None
                    if as_json:
                        err = json.loads(dl_p416.stderr)["error"]
                        assert err["code"] == "RANGE_NOT_SATISFIABLE", err
                        assert err["http_status"] == 416, err
                        assert err["exit_code"] == 6, err
                    else:
                        assert "RANGE_NOT_SATISFIABLE" in dl_p416.stderr, dl_p416.stderr
            finally:
                with server.lock:
                    server.artifacts[(job_id, "arch-minimal-x86_64.iso")]["force_416_always"] = False

            # 8) SHA-256 mismatch -> exit 6, never publishes, never corrupts existing dest even with --force!
            with server.lock:
                server.artifacts[(job_id, "arch-minimal-x86_64.iso")]["corrupt"] = True
            bad_dest = tmp / "should-not-exist.iso"
            dl_bad = run_kilnc(
                ["image", *base_args, "download", str(job_id), "-o", str(bad_dest), "--json"]
            )
            assert dl_bad.returncode == 6, (dl_bad.returncode, dl_bad.stderr)
            assert not bad_dest.exists()
            assert not (tmp / "should-not-exist.iso.part").exists()
            assert json.loads(dl_bad.stderr)["error"]["code"] == "INTEGRITY_MISMATCH"

            # Even with --force, SHA-256 failure must NOT overwrite existing destination file!
            dl_bad_force = run_kilnc(
                ["image", *base_args, "download", str(job_id), "-o", str(out_iso), "--force"]
            )
            assert dl_bad_force.returncode == 6, dl_bad_force.stderr
            assert out_iso.read_bytes() == b"KEEP-ME-UNTOUCHED"

            # Restore clean artifact and verify --force replaces atomically after SHA-256 passes.
            with server.lock:
                server.artifacts[(job_id, "arch-minimal-x86_64.iso")]["corrupt"] = False
            dl_force_ok = run_kilnc(
                ["image", *base_args, "download", str(job_id), "-o", str(out_iso), "--force"]
            )
            assert dl_force_ok.returncode == 0, dl_force_ok.stderr
            assert out_iso.read_bytes() == iso_bytes

            # 9) Multi-artifact selection & cancel & failed job logs --follow exit 5.
            sub2 = run_kilnc(
                ["image", *base_args, "submit", "--recipe", "arch-minimal", "--recipe-version", "1", "--json"]
            )
            assert sub2.returncode == 0, sub2.stderr
            job2 = json.loads(sub2.stdout)["id"]
            c_res = run_kilnc(["image", *base_args, "cancel", str(job2), "--json"])
            assert c_res.returncode == 0, c_res.stderr
            assert json.loads(c_res.stdout)["status"] == "cancelled"
            # Cancel already succeeded job -> 409 CONFLICT (exit 4).
            c_conflict = run_kilnc(["image", *base_args, "cancel", str(job_id), "--json"])
            assert c_conflict.returncode == 4, c_conflict.stderr
            assert json.loads(c_conflict.stderr)["error"]["code"] == "CONFLICT"

            # Failed job: logs --follow exits 5, download exits 5.
            sub3 = run_kilnc(["image", *base_args, "submit", "--json"])
            assert sub3.returncode == 0
            job3 = json.loads(sub3.stdout)["id"]
            server.set_running(job3, 1)
            server.append_log(job3, 1, "boom\n")
            server.seal_and_fail(job3, 1, "BACKEND_FAILED", "simulated failure")
            f_log = run_kilnc(["image", *base_args, "logs", str(job3), "--follow"])
            assert f_log.returncode == 5 and "boom\n" in f_log.stdout
            f_dl = run_kilnc(["image", *base_args, "download", str(job3), "-o", str(tmp / "nope.iso")])
            assert f_dl.returncode == 5

            # Multi-artifact manifest: requires --artifact when >1 artifact.
            sub4 = run_kilnc(["image", *base_args, "submit", "--json"])
            job4 = json.loads(sub4.stdout)["id"]
            a2_bytes = b"SECOND-ARTIFACT"
            a2_file = tmp / "second.iso"
            a2_file.write_bytes(a2_bytes)
            a2_sha = hashlib.sha256(a2_bytes).hexdigest()
            server.set_running(job4, 1)
            server.seal_and_succeed(
                job4,
                1,
                [
                    {"name": "one.iso", "path": iso_file, "size": len(iso_bytes), "sha256": iso_sha},
                    {"name": "two.iso", "path": a2_file, "size": len(a2_bytes), "sha256": a2_sha},
                ],
            )
            multi_no_flag = run_kilnc(["image", *base_args, "download", str(job4), "-o", str(tmp / "m.iso")])
            assert multi_no_flag.returncode == 2
            multi_ok = run_kilnc(
                ["image", *base_args, "download", str(job4), "--artifact", "two.iso", "-o", str(tmp / "m.iso")]
            )
            assert multi_ok.returncode == 0 and (tmp / "m.iso").read_bytes() == a2_bytes

            # 10) Constant-memory streaming RSS test (128 MiB streamed fixture).
            stream_size = 128 * 1024 * 1024
            block = (b"KILN-IMAGE-STREAM-BLOCK-01234567" * 2048)  # 64 KiB
            hasher = hashlib.sha256()
            for _ in range(stream_size // len(block)):
                hasher.update(block)
            stream_sha = hasher.hexdigest()

            sub5 = run_kilnc(["image", *base_args, "submit", "--json"])
            job5 = json.loads(sub5.stdout)["id"]
            server.set_running(job5, 1)
            server.seal_and_succeed(
                job5,
                1,
                [
                    {
                        "name": "large-stream.iso",
                        "path": None,
                        "stream_block": block,
                        "size": stream_size,
                        "sha256": stream_sha,
                    }
                ],
            )
            large_dest = tmp / "large-stream.iso"
            env = dict(os.environ)
            for k in list(env):
                if k.startswith("KILN_IMAGE_"):
                    del env[k]
            env["XDG_CONFIG_HOME"] = "/nonexistent-kiln-test-xdg"
            env["HOME"] = "/nonexistent-kiln-test-home"
            proc = subprocess.Popen(
                [str(KILNC), "image", *base_args, "download", str(job5), "-o", str(large_dest), "--json"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=env,
            )
            peak_kib = 0
            while proc.poll() is None:
                peak_kib = max(peak_kib, proc_tree_rss_kib(proc.pid))
                time.sleep(0.02)
            out, err = proc.communicate(timeout=30)
            assert proc.returncode == 0, err
            assert json.loads(out)["sha256"] == stream_sha
            assert large_dest.stat().st_size == stream_size
            assert peak_kib < RSS_LIMIT_KIB, f"streaming download RSS {peak_kib} KiB >= {RSS_LIMIT_KIB} KiB"
            print(f"Mock suite passed: 128 MiB streaming download peak RSS = {peak_kib} KiB (< {RSS_LIMIT_KIB} KiB)")
        finally:
            server.close()


def test_packaging_templates():
    ctrl_unit = (ROOT / "packaging" / "systemd" / "kiln-image-controller.service").read_text()
    worker_unit = (ROOT / "packaging" / "systemd" / "kiln-image-worker.service").read_text()
    sysusers = (ROOT / "packaging" / "systemd" / "kiln-image.sysusers").read_text()
    tmpfiles = (ROOT / "packaging" / "systemd" / "kiln-image.tmpfiles").read_text()
    nginx_conf = (ROOT / "packaging" / "nginx" / "kiln-image-controller.conf").read_text()

    for unit, expected_user in (
        (ctrl_unit, "kiln-image-controller"),
        (worker_unit, "kiln-image-worker"),
    ):
        for directive in (
            f"User={expected_user}",
            f"Group={expected_user}",
            "CapabilityBoundingSet=",
            "AmbientCapabilities=",
            "NoNewPrivileges=yes",
            "RestrictSUIDSGID=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "RequiresMountsFor=/mnt/Storage",
        ):
            assert directive in unit, f"missing {directive!r} in {expected_user} unit"
        # Ensure zero supplementary groups and zero legacy package-builder/root-disk references in active directives.
        active_lines = [
            line.strip()
            for line in unit.splitlines()
            if line.strip() and not line.strip().startswith("#")
        ]
        joined = "\n".join(active_lines)
        assert "SupplementaryGroups=" not in joined, f"SupplementaryGroups forbidden in {expected_user}"
        assert "kilnrunner" not in joined
        assert "/dev/sda2" not in joined

    for directive in (
        "DevicePolicy=closed",
        "DeviceAllow=/dev/kvm rw",
        "DeviceAllow=/dev/null rw",
        "DeviceAllow=/dev/zero rw",
        "DeviceAllow=/dev/urandom r",
        "ReadWritePaths=/mnt/Storage/kiln-image/worker",
        "ReadOnlyPaths=/mnt/Storage/kiln-image/inputs",
    ):
        assert directive in worker_unit, f"missing {directive!r} in worker unit"

    assert "u kiln-image-controller" in sysusers
    assert "u kiln-image-worker" in sysusers
    assert not any(
        line.strip().startswith("m ") for line in sysusers.splitlines()
    ), "sysusers must not assign supplementary groups"
    assert "a+ /dev/kvm" in tmpfiles and "u:kiln-image-worker:rw" in tmpfiles

    for directive in (
        "proxy_buffering off;",
        "proxy_request_buffering off;",
        "proxy_max_temp_file_size 0;",
        "client_max_body_size 0;",
        "proxy_send_timeout 3600s;",
        "proxy_read_timeout 3600s;",
        "gzip off;",
        "ssl_certificate",
        "ssl_certificate_key",
        "Authorization",
        "Range",
        "If-Range",
        "ETag",
        "Content-Range",
        "location /api/build/v1/",
    ):
        assert directive in nginx_conf, f"missing {directive!r} in nginx config"

    # Optional read-only systemd-analyze syntax check if available on host.
    if shutil.which("systemd-analyze"):
        with tempfile.TemporaryDirectory(prefix="kiln-unit-verify-") as td:
            unit_dir = Path(td)
            for name in ("kiln-image-controller.service", "kiln-image-worker.service"):
                src = ROOT / "packaging" / "systemd" / name
                dst = unit_dir / name
                dst.write_text(src.read_text())
            proc = subprocess.run(
                [
                    "systemd-analyze",
                    "verify",
                    str(unit_dir / "kiln-image-controller.service"),
                    str(unit_dir / "kiln-image-worker.service"),
                ],
                capture_output=True,
                text=True,
            )
            # Ignore expected host-independent warnings (missing binaries / non-installed users / uncreated dirs),
            # but fail on any unknown key or syntax parse error.
            for line in (proc.stdout + "\n" + proc.stderr).splitlines():
                lower = line.lower()
                assert "unknown key" not in lower and "unknown lvalue" not in lower, line
                assert "failed to parse" not in lower, line
    print("Packaging templates verified: systemd units, sysusers, tmpfiles, and nginx config")


def can_run_real_controller() -> bool:
    if not CONTROLLER.is_file():
        return False
    storage = Path("/mnt/Storage")
    if not storage.is_dir() or not os.access(storage, os.W_OK | os.X_OK):
        return False
    findmnt = shutil.which("findmnt")
    if not findmnt:
        return False
    res = subprocess.run(
        [findmnt, "-rn", "-M", "/mnt/Storage", "-o", "SOURCE"],
        capture_output=True,
        text=True,
    )
    return res.returncode == 0 and res.stdout.strip() == "/dev/md126p1"


def http_req(port: int, method: str, route: str, token: str, data=None, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    hdrs = dict(headers or {})
    hdrs["Authorization"] = f"Bearer {token}"
    if isinstance(data, dict):
        data = json.dumps(data).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    try:
        conn.request(method, PREFIX + route, data, hdrs)
        resp = conn.getresponse()
        body = resp.read()
        if resp.headers.get("Content-Type") == "application/json":
            body = json.loads(body)
        return resp.status, body
    finally:
        conn.close()


def test_real_controller_suite():
    if not can_run_real_controller():
        print("Skipping real kiln-image-controller check (/mnt/Storage on /dev/md126p1 not writable here)")
        return

    scratch = Path("/mnt/Storage") / f".kiln-image-cli-test-{os.getpid()}-{secrets.token_hex(6)}"
    scratch.mkdir(mode=0o700)
    proc = None
    try:
        storage = scratch / "controller"
        storage.mkdir(mode=0o700)
        client_tok = secrets.token_hex(32)
        worker_tok = secrets.token_hex(32)
        for name, val in (("client.token", client_tok), ("worker.token", worker_tok)):
            p = scratch / name
            with os.fdopen(os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as fh:
                fh.write(val)
        port = free_port()
        cfg = scratch / "controller.toml"
        cfg.write_text(
            f"""
storage = {json.dumps(str(storage))}
listen = "127.0.0.1:{port}"
client_token_file = {json.dumps(str(scratch / "client.token"))}
lease_seconds = 60
min_free_bytes = {1024**3}
max_artifact_bytes = {2 * 1024**3}
[[workers]]
id = "cli-test-worker"
token_file = {json.dumps(str(scratch / "worker.token"))}
"""
        )
        cfg.chmod(0o600)
        with (scratch / "controller.log").open("wb") as log_fh:
            proc = subprocess.Popen(
                [str(CONTROLLER), "--config", str(cfg)],
                stdout=log_fh,
                stderr=subprocess.STDOUT,
            )

        def ready():
            assert proc.poll() is None, "real kiln-image-controller exited early"
            try:
                st, _ = http_req(port, "GET", "recipes/arch-minimal/revisions/1", client_tok)
                return st == 200
            except OSError:
                return False

        wait_for(ready)
        url = f"http://127.0.0.1:{port}"
        base_args = ["--url", url, "--token-file", str(scratch / "client.token")]

        # Real controller synchronous 4xx admission checks -> SQLite jobs=0.
        for extra, code in (
            (["--format", "vhdx"], "UNSUPPORTED_TARGET"),
            (["--package", "../foo"], "INVALID_REQUEST"),
            (["--package", "gnome"], "PACKAGE_GROUP"),
            (["--recipe", "unknown@1"], "UNKNOWN_RECIPE"),
        ):
            r = run_kilnc(["image", *base_args, "submit", *extra, "--json"])
            assert r.returncode == 2, (extra, r.returncode, r.stderr)
            assert json.loads(r.stderr)["error"]["code"] == code
        with sqlite3.connect(storage / "images.sqlite3") as db:
            assert db.execute("SELECT COUNT(*) FROM jobs").fetchone()[0] == 0

        # Real auth checks (401 missing, 403 wrong).
        assert run_kilnc(["image", "--url", url, "status", "1"]).returncode == 3
        assert (
            run_kilnc(["image", "--url", url, "--token", "bad-token-1234", "status", "1"]).returncode
            == 3
        )

        # Real submit -> simulated worker claim/logs/upload/complete -> kilnc status/logs/download.
        sub = run_kilnc(["image", *base_args, "submit", "--package", "tree", "--json"])
        assert sub.returncode == 0, sub.stderr
        job_id = json.loads(sub.stdout)["id"]

        st, claim = http_req(port, "POST", "worker/claim", worker_tok, {"capabilities": [CAPABILITY]})
        assert st == 200 and claim["lease"]["attempt"]["job_id"] == job_id
        attempt = claim["lease"]["attempt"]
        gen = attempt["generation"]
        wroute = f"worker/jobs/{job_id}/attempts/{gen}/"

        st, _ = http_req(port, "POST", wroute + "logs", worker_tok, {"cursor": 0, "text": "hello real controller\n"})
        assert st == 200

        iso_data = b"REAL-CONTROLLER-ISO-PAYLOAD-" * 1024
        iso_sha = hashlib.sha256(iso_data).hexdigest()
        st, receipt = http_req(
            port,
            "PUT",
            wroute + "artifacts/arch-minimal-x86_64.iso",
            worker_tok,
            data=iso_data,
            headers={"Content-Length": str(len(iso_data)), "Content-Type": "application/octet-stream"},
        )
        assert st == 200 and receipt["sha256"] == iso_sha

        manifest = {
            "attempt": attempt,
            "recipe": claim["request"]["recipe"],
            "capability": CAPABILITY,
            "artifacts": [receipt],
        }
        st, _ = http_req(
            port,
            "POST",
            wroute + "complete",
            worker_tok,
            {"outcome": "succeeded", "manifest": manifest},
        )
        assert st == 200

        # kilnc image status, logs --follow, download (full, 206 resume, If-Range mismatch 200).
        st_res = run_kilnc(["image", *base_args, "status", str(job_id), "--json"])
        assert st_res.returncode == 0 and json.loads(st_res.stdout)["status"] == "succeeded"

        lg_res = run_kilnc(["image", *base_args, "logs", str(job_id), "--follow"])
        assert lg_res.returncode == 0 and lg_res.stdout == "hello real controller\n"

        dest1 = scratch / "full.iso"
        assert run_kilnc(["image", *base_args, "download", str(job_id), "-o", str(dest1)]).returncode == 0
        assert dest1.read_bytes() == iso_data

        dest2 = scratch / "resume.iso"
        (scratch / "resume.iso.part").write_bytes(iso_data[:4096])
        r2 = run_kilnc(["image", *base_args, "download", str(job_id), "-o", str(dest2), "--json"])
        assert r2.returncode == 0 and json.loads(r2.stdout)["resumed"] is True
        assert dest2.read_bytes() == iso_data

        dest3 = scratch / "mismatch.iso"
        (scratch / "mismatch.iso.part").write_bytes(b"STALE" * 500)
        (scratch / "mismatch.iso.part.meta").write_text(
            json.dumps(
                {
                    "job_id": job_id,
                    "artifact": "arch-minimal-x86_64.iso",
                    "etag": '"' + ("f" * 64) + '"',
                    "bytes": len(iso_data),
                }
            )
        )
        r3 = run_kilnc(["image", *base_args, "download", str(job_id), "-o", str(dest3), "--json"])
        assert r3.returncode == 0 and json.loads(r3.stdout)["restarted"] is True
        assert dest3.read_bytes() == iso_data

        # Real cancel test.
        sub_c = run_kilnc(["image", *base_args, "submit", "--json"])
        assert sub_c.returncode == 0
        cid = json.loads(sub_c.stdout)["id"]
        can = run_kilnc(["image", *base_args, "cancel", str(cid), "--json"])
        assert can.returncode == 0 and json.loads(can.stdout)["status"] == "cancelled"

        print("Real kiln-image-controller E2E suite passed (SQLite jobs=0, submit/status/logs/cancel/download/resume/mismatch)")
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        shutil.rmtree(scratch, ignore_errors=True)


def test_legacy_kilnc_help_regression():
    res = run_kilnc(["--help"])
    assert res.returncode == 0, res.stderr
    for subcmd in ("submit", "status", "list", "cancel", "logs", "wait", "attach", "download", "diagnose", "gc", "workers", "health", "image"):
        assert subcmd in res.stdout, f"missing subcommand {subcmd!r} in kilnc --help"
    img_help = run_kilnc(["image", "--help"])
    assert img_help.returncode == 0, img_help.stderr
    for subcmd in ("submit", "status", "logs", "cancel", "download"):
        assert subcmd in img_help.stdout, f"missing image subcommand {subcmd!r}"
    print("Legacy kilnc --help and kilnc image --help verified")


def main():
    assert KILNC.is_file(), f"missing built binary {KILNC}; run `cargo build --locked --bins`"
    test_legacy_kilnc_help_regression()
    test_packaging_templates()
    test_mock_suite()
    test_real_controller_suite()


if __name__ == "__main__":
    sys.stdout.reconfigure(line_buffering=True)
    main()
