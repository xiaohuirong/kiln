#!/usr/bin/env python3
"""Specialized PR-B socket and >2 GiB checks using a nonbootable file fixture."""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import sqlite3
import subprocess
import sys
import threading
import time


PREFIX = "/api/build/v1/"
SIZE = 2 * 1024**3 + 4096
GATE = 256 * 1024
CAPABILITY = {"backend": "arch_image", "arch": "x86_64", "target_format": "iso", "recipe_schema": 1}


def free_port():
    with socket.socket() as server:
        server.bind(("127.0.0.1", 0))
        return server.getsockname()[1]


def wait_for(predicate, deadline=15.0):
    start = time.monotonic()
    while time.monotonic() - start < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError("condition did not reach its expected state")


def rss(pid, children=False):
    path = Path(f"/proc/{pid}")
    try:
        kb = int(next(line.split()[1] for line in (path / "status").read_text().splitlines()
                      if line.startswith("VmRSS:")))
        if children:
            for task in (path / "task").iterdir():
                try:
                    kb += sum(rss(int(child), True) for child in (task / "children").read_text().split())
                except FileNotFoundError:
                    continue
        return kb
    except (FileNotFoundError, ProcessLookupError, StopIteration):
        return 0


def sample(controller, worker, stop, maxima):
    while not stop.wait(0.05):
        maxima[0] = max(maxima[0], rss(controller))
        if worker is not None:
            maxima[1] = max(maxima[1], rss(worker, children=True))


def paths(attempt):
    job, generation = attempt["job_id"], attempt["generation"]
    return (f"worker/jobs/{job}/attempts/{generation}/", f"jobs/{job}/attempts/{generation}/logs")


class Harness:
    def __init__(self, scratch, controller, worker_test):
        self.scratch = scratch
        self.storage = scratch / "controller"
        self.worker = scratch / "worker-fixture"
        for directory in (self.storage, self.worker):
            directory.mkdir(mode=0o700)
        self.port = free_port()
        credentials = {}
        for name in ("client", "worker", "other"):
            token = secrets.token_hex(32)
            path = scratch / f"{name}.token"
            with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as file:
                file.write(token)
            credentials[name] = token
        self.credentials = credentials
        self.worker_test = worker_test
        self.fixture_digest = None
        config = scratch / "controller.toml"
        config.write_text(f"""
storage = {json.dumps(str(self.storage))}
listen = "127.0.0.1:{self.port}"
client_token_file = {json.dumps(str(scratch / "client.token"))}
lease_seconds = 60
min_free_bytes = {1024**3}
max_artifact_bytes = {SIZE * 2}
[[workers]]
id = "fixture"
token_file = {json.dumps(str(scratch / "worker.token"))}
[[workers]]
id = "other"
token_file = {json.dumps(str(scratch / "other.token"))}
""")
        config.chmod(0o600)
        with (scratch / "controller.log").open("wb") as log:
            self.process = subprocess.Popen([controller, "--config", config], stdout=log, stderr=subprocess.STDOUT)
        self.fixture = None

    def close(self):
        for process in (self.fixture, self.process):
            if process is not None and process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()

    def connect(self):
        try:
            reply = self.request("GET", "recipes/arch-minimal/revisions/1")
            return reply[1] if reply[0] == 200 else None
        except OSError:
            assert self.process.poll() is None, "controller exited early"
            return None

    def request(self, method, route, data=None, role="client", status=None, headers=None, reader=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        headers = dict(headers or {})
        if role:
            headers["Authorization"] = f"Bearer {self.credentials.get(role, role)}"
        if isinstance(data, dict):
            data = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        try:
            connection.request(method, PREFIX + route, data, headers)
            response = connection.getresponse()
            if status is not None:
                assert status == response.status, (method, route, status, response.status)
            if reader:
                return reader(response)
            body = response.read()
            if response.headers.get("Content-Type") == "application/json":
                body = json.loads(body)
            return response.status, body, response.headers
        finally:
            connection.close()

    def queue(self, recipe, packages=None):
        body = {"version": 1, "recipe": recipe, "target": {
            "backend": "arch_image", "arch": "x86_64", "target_format": "iso", "packages": packages or ["tree"]
        }}
        job = self.request("POST", "jobs", body, status=202)[1]["id"]
        return job

    def claim(self, role="worker", code=200):
        return self.request("POST", "worker/claim", {"capabilities": [CAPABILITY]}, role, status=code)[1]

    def check_admission(self, recipe):
        cases = [(dict(target_format="vhdx"), "UNSUPPORTED_TARGET"),
                 (dict(arch="aarch64"), "UNSUPPORTED_TARGET"),
                 (dict(packages=["bad name"]), "INVALID_REQUEST"),
                 (dict(packages=["../tree"]), "INVALID_REQUEST"),
                 (dict(packages=["tree=2"]), "INVALID_REQUEST"),
                 (dict(packages=["tree"] * 65), "INVALID_REQUEST"),
                 (dict(packages=["tree", "tree"]), "INVALID_REQUEST"),
                 (dict(packages=["not-an-approved-package"]), "UNKNOWN_PACKAGE"),
                 (dict(packages=["gnome"]), "PACKAGE_GROUP"),
                 (dict(shell="unexpected"), "INVALID_REQUEST")]
        for override, code in cases:
            target = {"backend": "arch_image", "arch": "x86_64", "target_format": "iso", "packages": ["tree"]}
            target.update(override)
            response = self.request("POST", "jobs", {"version": 1, "recipe": recipe, "target": target}, status=400)[1]
            assert response["code"] == code and response.get("field"), response
        target = {"backend": "arch_image", "arch": "x86_64", "target_format": "iso", "packages": ["tree"]}
        self.request("POST", "jobs", {"version": 1, "recipe": {**recipe, "revision": "999"}, "target": target}, status=400)
        self.request("POST", "jobs", {"version": 1, "recipe": recipe, "target": target, "unexpected": 0}, status=400)
        self.claim(code=204)
        with sqlite3.connect(self.storage / "images.sqlite3") as database:
            assert database.execute("select count(*) from jobs").fetchone()[0] == 0
        print("HTTP admission: 12 synchronous 400 responses; SQLite job count 0")

    def check_fencing(self, recipe):
        job = self.queue(recipe)
        queued = self.claim()
        lease = queued["lease"]
        attempt = lease["attempt"]
        route, logs = paths(attempt)
        append = {"cursor": 0, "text": "构建 ISO\n"}
        for _ in range(2):
            ack = self.request("POST", route + "logs", append, "worker", status=200)[1]
            assert ack["next_cursor"] == 11
        self.request("POST", route + "logs", append, "other", status=409)
        self.request("POST", route + "logs", {"cursor": 1, "text": "oops"}, "worker", status=409)
        time.sleep(max(0, lease["expires_at"] - time.time()) + 0.2)
        next_attempt = self.claim("other")["lease"]["attempt"]
        assert next_attempt["job_id"] == job and next_attempt["generation"] == attempt["generation"] + 1
        self.request("POST", route + "heartbeat", role="worker", status=409)
        self.request("POST", route + "logs", append, "worker", status=409)
        self.request("PUT", route + "artifacts/late.iso", b"stale", "worker", status=409)
        self.request("POST", route + "complete", {"outcome": "cancelled"}, "worker", status=409)
        assert self.request("GET", logs + "?cursor=11", status=200)[1] == {"next_cursor": 11, "text": "", "sealed": True}
        assert self.request("POST", f"jobs/{job}/cancel", status=200)[1]["state"]["status"] == "cancelling"
        newer, _ = paths(next_attempt)
        assert self.request("POST", newer + "heartbeat", role="other", status=200)[1]["cancellation_requested"]
        for _ in range(2):
            assert self.request("POST", newer + "complete", {"outcome": "cancelled"}, "other", status=200)[1]["state"]["status"] == "cancelled"
        print("HTTP fencing: generation advanced after expiry; stale heartbeat/log/upload/complete rejected")

    def interrupted(self, recipe):
        job = self.queue(recipe)
        attempt = self.claim()["lease"]["attempt"]
        route, _ = paths(attempt)
        staged = self.storage / f"attempt-{job}-{attempt['generation']}.partial"
        with socket.create_connection(("127.0.0.1", self.port)) as stream:
            stream.sendall((f"PUT {PREFIX}{route}artifacts/drop.iso HTTP/1.1\r\n"
                            f"Host: localhost\r\nAuthorization: Bearer {self.credentials['worker']}\r\n"
                            "Content-Length: 9999999\r\nConnection: close\r\n\r\n").encode())
            stream.sendall(b"incomplete fixture")
            wait_for(staged.exists)
        wait_for(lambda: not staged.exists())
        self.request("GET", f"jobs/{job}/artifacts/drop.iso", status=404)
        self.request("POST", route + "complete", {"outcome": "failed", "error": {
            "code": "BACKEND_FAILED", "message": "simulated backend failure"
        }}, "worker", status=200)
        print("HTTP interrupted upload: partial unlinked, artifact hidden")

    def fixture_worker(self, cancel=False):
        env = dict(os.environ, KILN_IMAGE_TEST_ROOT=str(self.worker),
                   KILN_IMAGE_TEST_BASE=f"http://127.0.0.1:{self.port}",
                   KILN_IMAGE_TEST_TOKEN_FILE=str(self.scratch / "worker.token"))
        if self.fixture_digest is not None:
            env["KILN_IMAGE_TEST_SHA256"] = self.fixture_digest
        if cancel:
            env["KILN_IMAGE_TEST_CANCEL"] = "1"
        filename = "worker-cancel.log" if cancel else "worker-upload.log"
        with (self.scratch / filename).open("wb") as log:
            self.fixture = subprocess.Popen(
                [self.worker_test, "--ignored", "--exact", "image::worker::tests::transfer_fixture", "--nocapture"],
                env=env, stdout=log, stderr=subprocess.STDOUT,
            )
        return self.fixture

    def check_stream(self, recipe):
        fixture = self.worker / "fixture.iso"
        marker = b"kiln-image-fixture-tail"
        with fixture.open("xb") as file:
            file.seek(SIZE - len(marker))
            file.write(marker)
        with fixture.open("rb") as file:
            self.fixture_digest = hashlib.file_digest(file, "sha256").hexdigest()
        job = self.queue(recipe)
        controller_start = rss(self.process.pid)
        assert controller_start > 0
        worker = self.fixture_worker()
        worker_start = wait_for(lambda: rss(worker.pid) or None)
        stop = threading.Event()
        maxima = [controller_start, worker_start]
        sampling = threading.Thread(target=sample, args=(self.process.pid, worker.pid, stop, maxima))
        sampling.start()
        started = time.monotonic()
        try:
            assert worker.wait(timeout=240) == 0
            upload_seconds = time.monotonic() - started
            manifest = self.request("GET", f"jobs/{job}", status=200)[1]["state"]["manifest"]
            artifact, = manifest["artifacts"]
            assert artifact["bytes"] == SIZE and artifact["sha256"] == self.fixture_digest
            href = f"jobs/{job}/artifacts/fixture.iso"
            assert self.request("GET", href, role=None, status=401)[2]["WWW-Authenticate"] == "Bearer"
            self.request("GET", href, role="wrong-credential", status=403)
            tag = f"\"{artifact['sha256']}\""
            assert self.request("GET", href, status=206, headers={
                "Range": f"bytes={SIZE-len(marker)}-", "If-Range": tag
            })[1] == marker
            assert self.request("GET", href, status=416, headers={"Range": f"bytes={SIZE}-"})[2]["Content-Range"] == f"bytes */{SIZE}"

            def download(response):
                assert response.headers["ETag"] == tag and int(response.headers["Content-Length"]) == SIZE
                sha = hashlib.sha256()
                length = 0
                start = time.monotonic()
                while chunk := response.read(1024 * 1024):
                    sha.update(chunk)
                    length += len(chunk)
                    time.sleep(max(0, length / (48 * 1024**2) - (time.monotonic() - start)))
                assert length == SIZE and sha.hexdigest() == artifact["sha256"], (length, sha.hexdigest())
                return time.monotonic() - start

            download_seconds = self.request("GET", href, status=200, headers={
                "Range": "bytes=4-", "If-Range": '"some-other-etag"',
            }, reader=download)
        finally:
            stop.set()
            sampling.join()
        increases = [maxima[0] - controller_start, maxima[1] - worker_start]
        assert max(increases) < GATE, increases
        print(f"Streaming bytes={SIZE} SHA-256={artifact['sha256']}")
        print(f"Upload {upload_seconds:.2f}s and full If-Range mismatch download {download_seconds:.2f}s; "
              f"RSS increase controller={increases[0]} KiB, worker+curl={increases[1]} KiB")
        job = self.queue(recipe)
        worker = self.fixture_worker(cancel=True)
        partial = self.storage / f"attempt-{job}-1.partial"
        wait_for(lambda: partial.exists() and partial.stat().st_size > 0, deadline=120)
        started = time.monotonic()
        self.request("POST", f"jobs/{job}/cancel", status=200)
        assert worker.wait(timeout=30) == 0
        assert self.request("GET", f"jobs/{job}", status=200)[1]["state"]["status"] == "cancelled"
        assert not partial.exists() and not (self.storage / f"attempt-{job}-1.iso").exists()
        self.request("GET", f"jobs/{job}/artifacts/fixture.iso", status=404)
        print(f"Actual worker transfer cancelled in {time.monotonic() - started:.3f}s; no staging or published artifact")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--controller", type=Path, required=True)
    parser.add_argument("--worker-test", type=Path, required=True)
    args = parser.parse_args()
    if not args.scratch.is_absolute() or not args.scratch.is_relative_to("/mnt/Storage"):
        parser.error("fixture scratch must be on dedicated /mnt/Storage")
    if args.scratch.exists():
        parser.error("choose a new fixture directory")
    args.scratch.mkdir(mode=0o700)
    harness = Harness(args.scratch, args.controller.resolve(), args.worker_test.resolve())
    try:
        recipe = wait_for(harness.connect)
        harness.check_admission(recipe)
        harness.check_fencing(recipe)
        harness.interrupted(recipe)
        harness.check_stream(recipe)
    finally:
        harness.close()


if __name__ == "__main__":
    sys.stdout.reconfigure(line_buffering=True)
    main()
