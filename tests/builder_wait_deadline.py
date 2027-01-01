"""Exercise kilnc's local wait deadline against slow Builder HTTP responses."""

from collections import deque
from collections.abc import Callable
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import time


CLIENT = Path("target/debug/kilnc").resolve()


def job(job_id, status):
    return {"id": job_id, "status": status, "arch": "x86_64", "kind": "arch-pkg"}


def response(data, *, code=200, delay=0, body_delay=0):
    def send(handler):
        encoded = json.dumps(data).encode()
        time.sleep(delay)
        handler.send_response(code)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(encoded)))
        try:
            handler.end_headers()
            time.sleep(body_delay)
            handler.wfile.write(encoded)
        except (BrokenPipeError, ConnectionResetError):
            pass  # The client may have reached its local deadline.

    return send


def error_response(code):
    return response({"error": {"message": f"fixture HTTP {code}"}}, code=code)


def main():
    routes: dict[tuple[str, str], deque[Callable[[BaseHTTPRequestHandler], None]]] = {}
    requests = []

    class Builder(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def handle_request(self):
            request = (self.command, self.path)
            requests.append(request)
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            replies = routes.get(request)
            send = replies.popleft() if replies else error_response(500)
            send(self)

        do_GET = do_POST = handle_request

    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Builder) as server:
        root = Path(directory)
        cfg = root / "client.toml"
        url = f"http://127.0.0.1:{server.server_port}"
        cfg.write_text(f'url="{url}"\nkey="{"a" * 64}"\n')
        serving = threading.Thread(target=server.serve_forever, daemon=True)
        serving.start()

        def statuses(job_id, *replies):
            routes["GET", f"/api/v1/jobs/{job_id}"] = deque(replies)

        def cli(*args):
            start = time.monotonic()
            result = subprocess.run(
                [CLIENT, "-c", cfg, *args, "--json"],
                cwd=root, capture_output=True, text=True, timeout=8,
            )
            return result, time.monotonic() - start

        def timeout_payload(result, unfinished):
            assert result.returncode == 124, result
            payload = json.loads(result.stdout)
            assert payload["timed_out"] is True and payload["ok"] is False, payload
            assert payload["unfinished"] == unfinished, payload
            assert payload["summary"]["pending"] == len(unfinished), payload
            return payload

        try:
            statuses(1, response(job(1, "success"), delay=0.7))
            result, elapsed = cli("wait", "1", "--timeout", "100ms")
            payload = timeout_payload(result, [1])
            assert payload["jobs"] == [] and payload["summary"]["total"] == 1, payload
            assert elapsed < 0.55, elapsed

            statuses(2, response(job(2, "success")))
            statuses(3, response(job(3, "running"), delay=0.2))
            statuses(4, response(job(4, "success"), delay=0.25))
            statuses(5, response(job(5, "success")))
            result, _ = cli("wait", "2", "3", "4", "5", "5", "--timeout", "350ms")
            payload = timeout_payload(result, [3, 4, 5])
            assert [(item["id"], item["status"]) for item in payload["jobs"]] == [(2, "success"), (3, "running")], payload
            assert payload["summary"]["total"] == 4 and payload["summary"]["succeeded"] == 1, payload
            assert ("GET", "/api/v1/jobs/5") not in requests, requests

            statuses(6, response(job(6, "running")), response(job(6, "success"), body_delay=0.7))
            result, elapsed = cli("wait", "6", "--timeout", "550ms")
            payload = timeout_payload(result, [6])
            assert payload["jobs"][0]["status"] == "running", payload
            assert requests.count(("GET", "/api/v1/jobs/6")) == 2, requests
            assert elapsed < 0.9, elapsed

            statuses(7, response(job(7, "running")), response(job(7, "success")))
            result, elapsed = cli("wait", "7", "--timeout", "100ms")
            payload = timeout_payload(result, [7])
            assert payload["jobs"][0]["status"] == "running", payload
            assert requests.count(("GET", "/api/v1/jobs/7")) == 1, requests
            assert elapsed < 0.3, elapsed

            routes["GET", "/api/v1/health"] = deque([response({"features": ["job_kinds"]})])
            accepted = {"id": 8, "status": "queued", "url": f"{url}/api/v1/jobs/8"}
            routes["POST", "/api/v1/jobs"] = deque([response(accepted, code=202, delay=0.2)])
            statuses(8, response(job(8, "success"), delay=0.7))
            result, elapsed = cli(
                "submit", "--kind", "platform-upgrade", "--arch", "x86_64", "--name", "submitted",
                "--entrypoint", "upgrade.sh", "--tag", "test", "--wait", "--wait-timeout", "100ms",
            )
            assert result.returncode == 124, result
            assert json.loads(result.stdout) == {
                **accepted, "arch": "x86_64", "kind": "platform-upgrade", "name": "submitted",
                "tags": ["test"], "duration_seconds": None, "timed_out": True,
            }, result
            assert ("GET", "/api/v1/jobs/8") in requests and elapsed < 0.75, (requests, elapsed)

            for job_id, terminal, code in [(9, "success", 0), (10, "failed", 1)]:
                statuses(job_id, response(job(job_id, "running")), response(job(job_id, terminal), delay=0.02))
                result, _ = cli("wait", str(job_id), "--timeout", "2s")
                assert result.returncode == code, result
                payload = json.loads(result.stdout)
                assert payload["timed_out"] is False and payload["unfinished"] == [], payload
                assert payload["jobs"][0]["status"] == terminal, payload

            for job_id, code in [(11, 404), (12, 401), (13, 500)]:
                statuses(job_id, error_response(code))
                statuses(9, response(job(9, "success")))
                result, _ = cli("wait", "9", str(job_id), "--timeout", "2s")
                assert result.returncode == 2 and not result.stdout and f"HTTP {code}" in result.stderr, result

            statuses(14, response(job(14, "success")))
            result, _ = cli("wait", "14", "--timeout", "0")
            assert result.returncode == 2 and not result.stdout, result
            assert ("GET", "/api/v1/jobs/14") not in requests, requests
            assert all(method == "GET" or path == "/api/v1/jobs" for method, path in requests), requests
        finally:
            server.shutdown()
            serving.join()

    print("Builder wait deadline regression tests passed")


if __name__ == "__main__":
    main()
