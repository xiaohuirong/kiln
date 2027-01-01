"""Exercise multi-architecture submit and Blob refresh via Builder HTTP."""

from collections import Counter
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
from urllib.error import URLError
from urllib.request import Request, urlopen


CLIENT = Path("target/debug/kilnc").resolve()
SERVER = Path("target/debug/kilnd").resolve()
KEY = "a" * 64
ARCHES = ("--arch", "x86_64", "--arch", "aarch64")


def sha256(content):
    return hashlib.sha256(content).hexdigest()


def check_submit():
    calls = []
    rejected = set()
    rejected_blobs = set()
    states = {}
    uploaded = set()
    job_id = 0

    class Builder(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def respond(self, payload, code=200):
            body = json.dumps(payload).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            calls.append(("get", self.path))
            if self.path == "/api/v1/health":
                return self.respond({"features": ["recipe_files", "job_kinds"]})
            job = int(self.path.rsplit("/", 1)[-1])
            if job not in states:
                return self.respond({"error": {"message": "status unavailable"}}, 500)
            self.respond({"id": job, "status": states[job]})

        def do_POST(self):
            nonlocal job_id
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.path == "/api/v1/blobs":
                digest = sha256(body)
                calls.append(("blob", digest))
                if digest in rejected_blobs:
                    return self.respond({"error": {"message": "fixture rejected blob"}}, 503)
                uploaded.add(digest)
                return self.respond({"sha256": digest}, 201)
            assert self.path == "/api/v1/jobs", self.path
            spec = json.loads(body)
            key = self.headers.get("Idempotency-Key")
            calls.append(("job", spec, key))
            if spec["arch"] in rejected:
                return self.respond({"error": {"message": "worker unavailable"}}, 400)
            if spec.get("kind") == "image":
                assert spec["entrypoint"] == "image.sh" and spec["files"][0]["executable"]
            if "pkgbuild" in spec:
                assert spec["pkgbuild"] in uploaded, spec
            for item in spec.get("files", []) + spec["dependencies"]:
                if "sha256" in item:
                    assert item["sha256"] in uploaded, spec
            job_id += 1
            self.respond(
                {"id": job_id, "status": "queued", "url": f"/api/v1/jobs/{job_id}"},
                202,
            )

    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Builder) as server:
        root = Path(directory)
        cfg = root / "client.toml"
        cfg.write_text(f'url="http://127.0.0.1:{server.server_port}"\nkey="{KEY}"\n')
        pkgbuild = root / "PKGBUILD"
        pkgbuild.write_text(
            'pkgname="demo-$CARCH"\npkgver=1\npkgrel=1\narch=(any)\n'
            "source=('common.patch' 'copy.patch' 'https://example.invalid/src')\n"
            "source_aarch64=('arm.patch')\nsource_x86_64=('x86.patch')\n"
        )
        dep = "tool-1-1-any.pkg.tar.zst"
        inputs = {
            "common.patch": b"shared patch",
            "copy.patch": b"shared patch",
            "x86.patch": b"x86 patch",
            "arm.patch": b"arm patch",
            dep: b"local dependency",
            "image.sh": b"#!/usr/bin/bash\n",
        }
        for name, content in inputs.items():
            (root / name).write_bytes(content)
        (root / "copy.patch").chmod(0o755)

        def submit(*args):
            calls.clear()
            uploaded.clear()
            return subprocess.run(
                [CLIENT, "-c", cfg, "submit", *args],
                cwd=root, capture_output=True, text=True, timeout=10,
            )

        def preflight_error(expected, *args):
            result = submit("--json", "--dep", dep, *args)
            assert result.returncode != 0 and not result.stdout, result
            assert expected in result.stderr and not calls, (result, calls)

        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            preflight_error("duplicate architecture x86_64", "--arch", "x86_64", "--arch", "x86_64")
            preflight_error("--profile requires a single target", *ARCHES, "--profile", "extra-x86_64")
            preflight_error("invalid arch", "--arch", "x86_64,aarch64")
            preflight_error("invalid label", *ARCHES, "--label", "bad label")
            preflight_error("invalid recipe revision", *ARCHES, "--source", "demo",
                            "--revision", "main", "--directory", "packages/demo")
            preflight_error("invalid package archive", *ARCHES, "--dep", "https://example.invalid/plain")
            preflight_error("duplicate dependency", *ARCHES, "--dep", f"{dep}=https://example.invalid/tool")
            preflight_error("reading recipe input", *ARCHES, "--file", "missing.patch")
            (root / "arm.patch").unlink()
            preflight_error("arm.patch", *ARCHES)
            (root / "arm.patch").write_bytes(inputs["arm.patch"])

            result = submit(*ARCHES, "--json", "--dep", dep, "--tag", "nightly")
            assert result.returncode == 0 and "same dependencies" in result.stderr, result
            payload = json.loads(result.stdout)
            assert payload["errors"] == [], payload
            assert [
                (job["arch"], job["id"], job["status"], job["name"], job["tags"])
                for job in payload["jobs"]
            ] == [
                ("x86_64", 1, "queued", "demo-x86_64", ["nightly"]),
                ("aarch64", 2, "queued", "demo-aarch64", ["nightly"]),
            ], payload
            sent = [(call[1], call[2]) for call in calls if call[0] == "job"]
            assert len({key for _, key in sent if key}) == 2, sent
            assert [spec["arch"] for spec, _ in sent] == ["x86_64", "aarch64"], sent
            for (spec, _), patch in zip(sent, ("x86.patch", "arm.patch")):
                assert spec["pkgbuild"] == sha256(pkgbuild.read_bytes()), spec
                assert spec["dependencies"] == [{"name": dep, "sha256": sha256(inputs[dep])}], spec
                assert spec["files"] == [
                    {"path": name, "sha256": sha256(inputs[name]), "executable": name == "copy.patch"}
                    for name in sorted(("common.patch", "copy.patch", patch))
                ], spec
            unique_inputs = [pkgbuild.read_bytes(), *(inputs[name] for name in ("common.patch", "arm.patch", "x86.patch", dep))]
            assert Counter(call[1] for call in calls if call[0] == "blob") == Counter(map(sha256, unique_inputs)), calls

            result = submit(*ARCHES, "--name", "same", "--tag", "release")
            assert result.returncode == 0 and result.stdout == "x86_64\t3\naarch64\t4\n", result
            assert {call[2] for call in calls if call[0] == "job"}.isdisjoint({key for _, key in sent}), calls
            result = submit("--arch", "aarch64", "--profile", "extra-custom")
            assert result.returncode == 0 and result.stdout == "5\n", result
            assert calls[-1][1]["profile"] == "extra-custom", calls
            result = submit("--arch", "aarch64", "--json", "--name", "single", "--tag", "test")
            assert result.returncode == 0, result
            assert json.loads(result.stdout) == {
                "id": 6, "arch": "aarch64", "kind": "arch-pkg", "status": "queued",
                "url": "/api/v1/jobs/6", "name": "single", "tags": ["test"],
            }, result

            rejected.add("x86_64")
            result = submit(*ARCHES)
            assert result.returncode == 1 and result.stdout == "aarch64\t7\n", result
            assert "x86_64" in result.stderr and "worker unavailable" in result.stderr, result
            rejected.clear()
            rejected.add("aarch64")
            states[8] = "success"
            result = submit(*ARCHES, "--json", "--wait", "--wait-timeout", "2s")
            payload = json.loads(result.stdout)
            assert result.returncode == 1 and [(job["id"], job["status"]) for job in payload["jobs"]] == [(8, "success")], result
            assert payload["errors"] == [{"arch": "aarch64", "error": "builder HTTP 400: worker unavailable"}], result
            assert calls[-2][0] == "job" and calls[-1] == ("get", "/api/v1/jobs/8"), calls
            rejected.add("x86_64")
            result = submit(*ARCHES, "--json")
            payload = json.loads(result.stdout)
            assert result.returncode == 1 and payload["jobs"] == [], result
            assert [item["arch"] for item in payload["errors"]] == ["x86_64", "aarch64"], result
            rejected.clear()

            states.update({9: "running", 10: "success"})
            result = submit(*ARCHES, "--json", "--wait", "--wait-timeout", "500ms",
                            "--kind", "image", "--entrypoint", "image.sh")
            payload = json.loads(result.stdout)
            assert result.returncode == 124 and payload["timed_out"], result
            assert payload["unfinished"] == [9] and payload["errors"] == [], result
            assert [(job["id"], job["status"]) for job in payload["jobs"]] == [(9, "running"), (10, "success")], result
            assert sum(call[0] == "blob" for call in calls) == 1, calls
            result = submit(*ARCHES, "--json", "--wait")
            payload = json.loads(result.stdout)
            assert result.returncode == 2 and "status unavailable" in payload["wait_error"], result
            assert [job["id"] for job in payload["jobs"]] == [11, 12], result
            assert payload["timed_out"] is False and payload["unfinished"] == [11, 12], result

            rejected_blobs.add(sha256(inputs["x86.patch"]))
            result = submit(*ARCHES, "--json")
            payload = json.loads(result.stdout)
            assert result.returncode == 1, result
            assert [(job["arch"], job["id"]) for job in payload["jobs"]] == [("aarch64", 13)], result
            assert [(call[1]["arch"]) for call in calls if call[0] == "job"] == ["aarch64"], calls
            assert payload["errors"][0]["arch"] == "x86_64" and "fixture rejected blob" in payload["errors"][0]["error"], result
        finally:
            server.shutdown()
            thread.join()


def check_blob_refresh():
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            address = f"127.0.0.1:{sock.getsockname()[1]}"
        cfg = root / "server.toml"
        cfg.write_text(f'listen="{address}"\nstorage="{root / "storage"}"\nkey="{KEY}"\nallow_remote_workers=true\n')

        def api(route, data=None):
            request = Request(f"http://{address}/api/v1/{route}", data=data,
                              headers={"Authorization": f"Bearer {KEY}"})
            with urlopen(request, timeout=5) as response:
                return json.load(response)

        with subprocess.Popen([SERVER, "serve", "-c", cfg]) as server:
            try:
                deadline = time.monotonic() + 10
                while True:
                    try:
                        api("health")
                        break
                    except URLError:
                        if server.poll() is not None or time.monotonic() >= deadline:
                            raise
                        time.sleep(0.05)
                data = b"reused blob"
                receipt = api("blobs", data)
                blob = root / "storage" / "blobs" / receipt["sha256"]
                os.utime(blob, (1, 1))
                assert receipt["sha256"] in api("gc", b'{"dry_run":true,"blobs_days":1}')["removed_blobs"]
                assert api("blobs", data) == receipt
                assert blob.stat().st_mtime > time.time() - 60, blob.stat()
                assert receipt["sha256"] not in api("gc", b'{"blobs_days":1}')["removed_blobs"]
                assert blob.read_bytes() == data
            finally:
                server.terminate()
                server.wait(timeout=10)


if __name__ == "__main__":
    check_submit()
    check_blob_refresh()
    print("Builder multi-architecture submit and Blob refresh tests passed")
