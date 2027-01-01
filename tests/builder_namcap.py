"""Worker-side namcap integration tests across socket workers, remote agents, policy, API, diagnosis, and CLI."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

BUILDER = Path("target/debug/kilnd").resolve()
CLIENT = Path("target/debug/kilnc").resolve()
ARCH = os.uname().machine
KEY = "builder-namcap-integration-test-key"

assert BUILDER.is_file() and CLIENT.is_file(), "build kilnd and kilnc first"
for tool in ("bwrap", "prlimit", "timeout", "makepkg", "namcap"):
    assert shutil.which(tool), f"missing required host tool: {tool}"


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_req(base: str, path: str, body=None, headers=None, timeout=15):
    req_headers = {"Authorization": f"Bearer {KEY}"}
    if headers:
        req_headers.update(headers)
    data = None
    if isinstance(body, bytes):
        req_headers.setdefault("Content-Type", "application/octet-stream")
        data = body
    elif body is not None:
        req_headers.setdefault("Content-Type", "application/json")
        data = json.dumps(body).encode()
    req = urllib.request.Request(f"{base}/api/v1/{path}", data, req_headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, json.load(resp)
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        try:
            payload = json.loads(raw)
        except Exception:
            payload = {"raw": raw.decode("utf-8", errors="replace")}
        return exc.code, payload


def wait_health(base: str, proc: subprocess.Popen):
    for _ in range(120):
        try:
            code, body = http_req(base, "health", timeout=2)
            if code == 200 and body.get("status") == "ok":
                assert "namcap" in body.get("features", []), body
                return
        except urllib.error.URLError:
            pass
        assert proc.poll() is None, f"kilnd exited prematurely with {proc.returncode}"
        time.sleep(0.05)
    raise TimeoutError("kilnd did not become healthy")


def wait_job(base: str, job_id: int, timeout: float = 30.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        code, detail = http_req(base, f"jobs/{job_id}", timeout=5)
        assert code == 200, (code, detail)
        if detail["status"] in ("success", "failed", "cancelled", "interrupted"):
            return detail
        time.sleep(0.1)
    raise TimeoutError(f"job {job_id} did not finish within {timeout}s")


def make_pkgbuild(pkgname: str, pkgver: str = "1.0", extra: str = "", split_names=None) -> str:
    if split_names:
        names = " ".join(split_names)
        funcs = "\n".join(
            f'package_{n}() {{\n  mkdir -p "$pkgdir/usr/share/{n}"\n  echo ok > "$pkgdir/usr/share/{n}/data"\n}}'
            for n in split_names
        )
        return (
            f"pkgbase={pkgname}\n"
            f"pkgname=({names})\n"
            f"pkgver={pkgver}\n"
            "pkgrel=1\n"
            f"arch=({ARCH})\n"
            "license=('MIT')\n"
            f"{extra}\n"
            f"{funcs}\n"
        )
    return (
        f"pkgname={pkgname}\n"
        f"pkgver={pkgver}\n"
        "pkgrel=1\n"
        f"arch=({ARCH})\n"
        f"{extra}\n"
        "package() {\n"
        f'  mkdir -p "$pkgdir/usr/share/{pkgname}"\n'
        f'  echo ok > "$pkgdir/usr/share/{pkgname}/data"\n'
        "}\n"
    )


def submit_pkgbuild(base: str, content: str, labels, namcap=None, extra_spec=None):
    code, blob = http_req(base, "blobs", content.encode())
    assert code == 201, (code, blob)
    spec = {
        "arch": ARCH,
        "kind": "arch-pkg",
        "pkgbuild": blob["sha256"],
        "labels": labels,
    }
    if namcap is not None:
        spec["namcap"] = namcap
    if extra_spec:
        spec.update(extra_spec)
    return http_req(base, "jobs", spec)


STUB_NAMCAP = r"""#!/usr/bin/bash
set -euo pipefail
if [[ "${1:-}" != "--" ]]; then
  echo "Error: missing -- option separator (got: $*)" >&2
  exit 91
fi
pkg="${2:-}"
base="$(basename "$pkg")"
if [[ "$(id -u)" == "0" ]]; then
  echo "Error: must never run as root" >&2
  exit 92
fi
# Verify /var/lib/pacman is mounted read-only inside bwrap.
if touch /var/lib/pacman/.write-probe 2>/dev/null; then
  echo "Error: /var/lib/pacman is writable" >&2
  exit 93
fi
case "$base" in
  case-clean-*)
    echo "case-clean I: clean package check"
    exit 0
    ;;
  case-warnonly-*)
    echo "case-warnonly W: No ELF files and not an \"any\" package"
    echo "case-warnonly I: informative note"
    exit 0
    ;;
  case-e-exit0-*)
    printf 'case-e-exit0 W: minor warning\twith\x1b[31mcolor\x1b[0m\n'
    echo "case-e-exit0 E: Missing license"
    echo "case-e-exit0 E: Dependency foo not included"
    echo "case-e-exit0 I: extra info"
    exit 0
    ;;
  case-nonzero-*)
    echo "unexpected internal failure without E prefix" >&2
    exit 1
    ;;
  case-traceback-*)
    echo "Traceback (most recent call last):" >&2
    echo '  File "/usr/bin/namcap", line 42, in <module>' >&2
    echo "RuntimeError: synthetic parser crash" >&2
    exit 0
    ;;
  case-timeout-*)
    exec /usr/bin/sleep 30
    ;;
  case-split-*)
    /usr/bin/sleep 2
    echo "case-split W: slow split check"
    exit 0
    ;;
  case-huge-*)
    # Emit >300 KiB of multi-byte UTF-8 lines + 40 I:, 40 W:, 25 E: (in reverse priority order).
    for i in $(seq 1 40); do
      printf 'case-huge I: 信息条目-%02d-中文🚀-%0100d\n' "$i" "$i"
    done
    for i in $(seq 1 40); do
      printf 'case-huge W: 警告条目-%02d-中文🔧-%0100d\n' "$i" "$i"
    done
    for i in $(seq 1 25); do
      printf 'case-huge E: 错误条目-%02d-中文❌-%0100d\n' "$i" "$i"
    done
    for i in $(seq 1 3500); do
      printf 'raw-noise-line-%04d-中文字符填充数据🚀-0123456789abcdef0123456789abcdef0123456789abcdef\n' "$i"
    done
    exit 0
    ;;
  case-warn-poison-*)
    echo "case-warn-poison W: timed out exit status: 124 connect worker socket"
    echo "CMake Error at fake.txt:1 (project):"
    exit 0
    ;;
  *)
    echo "case-default I: ok"
    exit 0
    ;;
esac
"""


def run_core_suite():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        storage = root / "storage"
        port = free_port()
        base = f"http://127.0.0.1:{port}"

        stub_bin = root / "stub-namcap"
        stub_bin.write_text(STUB_NAMCAP)
        stub_bin.chmod(0o755)

        sock_real = root / "sock-real.sock"
        sock_stub = root / "sock-stub.sock"
        sock_missing = root / "sock-missing.sock"

        # 1. Socket worker with REAL /usr/bin/namcap
        cfg_sock_real = root / "w-sock-real.toml"
        cfg_sock_real.write_text(
            f'id = "sock-real"\n'
            f'arch = "{ARCH}"\n'
            'executor = "sandbox"\n'
            'rootfs = "/"\n'
            f'socket = "{sock_real}"\n'
            'timeout = 120\n'
        )
        # 2. Socket worker with stub namcap + short timeouts for fast timeout/budget tests
        cfg_sock_stub = root / "w-sock-stub.toml"
        cfg_sock_stub.write_text(
            f'id = "sock-stub"\n'
            f'arch = "{ARCH}"\n'
            'executor = "sandbox"\n'
            'rootfs = "/"\n'
            f'socket = "{sock_stub}"\n'
            'timeout = 120\n'
            '[namcap]\n'
            f'binary = "{stub_bin}"\n'
            'per_package_timeout_seconds = 3\n'
            'total_timeout_seconds = 4\n'
        )
        # 3. Socket worker with missing namcap binary
        cfg_sock_missing = root / "w-sock-missing.toml"
        cfg_sock_missing.write_text(
            f'id = "sock-missing"\n'
            f'arch = "{ARCH}"\n'
            'executor = "sandbox"\n'
            'rootfs = "/"\n'
            f'socket = "{sock_missing}"\n'
            'timeout = 120\n'
            '[namcap]\n'
            f'binary = "{root / "does-not-exist-namcap"}"\n'
        )

        # Builder server config
        server_cfg = root / "server.toml"
        server_cfg.write_text(
            f'listen = "127.0.0.1:{port}"\n'
            f'storage = "{storage}"\n'
            f'key = "{KEY}"\n'
            'allow_remote_workers = true\n'
            'lease_seconds = 30\n'
            '\n'
            '[workers.sock-real]\n'
            f'arch = "{ARCH}"\n'
            f'socket = "{sock_real}"\n'
            'labels = ["sock-real"]\n'
            '\n'
            '[workers.sock-stub]\n'
            f'arch = "{ARCH}"\n'
            f'socket = "{sock_stub}"\n'
            'labels = ["sock-stub"]\n'
            '\n'
            '[workers.sock-missing]\n'
            f'arch = "{ARCH}"\n'
            f'socket = "{sock_missing}"\n'
            'labels = ["sock-missing"]\n'
        )

        client_cfg = root / "client.toml"
        client_cfg.write_text(f'url = "{base}"\nkey = "{KEY}"\n')

        # 4. Remote agent with stub namcap + short timeouts
        cfg_agent_stub = root / "w-agent-stub.toml"
        cfg_agent_stub.write_text(
            'id = "agent-stub"\n'
            f'arch = "{ARCH}"\n'
            'executor = "sandbox"\n'
            'rootfs = "/"\n'
            f'server = "{base}"\n'
            f'key = "{KEY}"\n'
            'labels = ["agent-stub"]\n'
            'poll_seconds = 1\n'
            'heartbeat_seconds = 5\n'
            'timeout = 120\n'
            '[namcap]\n'
            f'binary = "{stub_bin}"\n'
            'per_package_timeout_seconds = 3\n'
            'total_timeout_seconds = 4\n'
        )
        # 5. Remote agent with REAL /usr/bin/namcap
        cfg_agent_real = root / "w-agent-real.toml"
        cfg_agent_real.write_text(
            'id = "agent-real"\n'
            f'arch = "{ARCH}"\n'
            'executor = "sandbox"\n'
            'rootfs = "/"\n'
            f'server = "{base}"\n'
            f'key = "{KEY}"\n'
            'labels = ["agent-real"]\n'
            'poll_seconds = 1\n'
            'heartbeat_seconds = 5\n'
            'timeout = 120\n'
        )

        procs = []
        try:
            for wcfg in (cfg_sock_real, cfg_sock_stub, cfg_sock_missing):
                procs.append(subprocess.Popen([BUILDER, "worker", "-c", wcfg]))
            for spath in (sock_real, sock_stub, sock_missing):
                for _ in range(100):
                    if spath.exists():
                        break
                    time.sleep(0.05)
                assert spath.exists(), f"socket not ready: {spath}"

            server = subprocess.Popen([BUILDER, "serve", "-c", server_cfg])
            procs.append(server)
            wait_health(base, server)

            procs.append(subprocess.Popen([BUILDER, "agent", "-c", cfg_agent_stub]))
            procs.append(subprocess.Popen([BUILDER, "agent", "-c", cfg_agent_real]))

            # Wait for remote agents to register
            for _ in range(100):
                code, ws = http_req(base, "workers")
                assert code == 200
                online = {w["id"] for w in ws["workers"] if w.get("online")}
                if {"agent-stub", "agent-real"}.issubset(online):
                    break
                time.sleep(0.1)
            else:
                raise TimeoutError("remote agents did not register")

            # --- 1. CLI pre-upload validation (exit code 2, empty stdout, zero blobs) ---
            pb_dir = root / "cli-pkg"
            pb_dir.mkdir()
            (pb_dir / "PKGBUILD").write_text(make_pkgbuild("cli-demo"))
            (pb_dir / "build.sh").write_text("#!/bin/sh\necho hi\n")
            blobs_dir = storage / "blobs"
            assert list(blobs_dir.iterdir()) == []

            for bad_args in (
                ["submit", "--pkgbuild", str(pb_dir), "--namcap", "invalid"],
                ["submit", "--pkgbuild", str(pb_dir), "--kind", "image", "--entrypoint", "build.sh", "--namcap", "warn"],
                ["submit", "--pkgbuild", str(pb_dir), "--kind", "image", "--entrypoint", "build.sh", "--namcap", "strict"],
            ):
                res = subprocess.run(
                    [CLIENT, "-c", client_cfg, *bad_args],
                    text=True,
                    capture_output=True,
                    timeout=10,
                )
                assert res.returncode == 2, (bad_args, res)
                assert res.stdout == "", (bad_args, res.stdout)
                assert list(blobs_dir.iterdir()) == [], f"uploaded blobs on rejected CLI args {bad_args}"

            # Server HTTP 400 validation for invalid namcap mode and non-arch-pkg
            code, err = submit_pkgbuild(base, make_pkgbuild("bad-mode"), ["sock-stub"], namcap="always")
            assert code == 400, (code, err)
            code, err = http_req(
                base,
                "jobs",
                {"arch": ARCH, "kind": "image", "entrypoint": "build.sh", "namcap": "warn"},
            )
            assert code == 400, (code, err)

            # Multi-arch submit propagates --namcap cleanly to both arches
            multi = subprocess.run(
                [
                    CLIENT,
                    "-c",
                    client_cfg,
                    "submit",
                    "--pkgbuild",
                    str(pb_dir),
                    "--arch",
                    ARCH,
                    "--arch",
                    "aarch64" if ARCH != "aarch64" else "x86_64",
                    "--namcap",
                    "warn",
                    "--label",
                    "unmatched-multi-check",
                    "--json",
                ],
                text=True,
                capture_output=True,
                timeout=15,
            )
            assert multi.returncode == 0, multi
            multi_data = json.loads(multi.stdout)
            assert len(multi_data["jobs"]) == 2 and not multi_data["errors"], multi_data
            with sqlite3.connect(storage / "builder.db") as db:
                for item in multi_data["jobs"]:
                    (mode_val,) = db.execute(
                        "select namcap_mode from builder_jobs where id=?", (item["id"],)
                    ).fetchone()
                    assert mode_val == "warn", (item, mode_val)
                    http_req(base, f"jobs/{item['id']}/cancel", {})

            # --- 2. Real /usr/bin/namcap on BOTH socket worker and remote agent ---
            # Package missing license triggers real namcap `E: Missing license` with exit code 0!
            real_pb = make_pkgbuild("real-nolicense")
            for label in ("sock-real", "agent-real"):
                # warn mode: real namcap reports E: Missing license, build still succeeds
                code, acc = submit_pkgbuild(base, real_pb, [label], namcap="warn")
                assert code == 202, (label, code, acc)
                det = wait_job(base, acc["id"])
                assert det["status"] == "success", (label, det)
                assert len(det["artifacts"]) == 1, det
                nc = det["namcap"]
                assert nc["mode"] == "warn" and nc["status"] == "failed", (label, nc)
                assert nc["error_count"] >= 1, (label, nc)
                assert any("Missing license" in m for m in nc["messages"]), (label, nc)
                _, log_body = http_req(base, f"jobs/{acc['id']}/log")
                assert "==> [kiln:stage=namcap]" in log_body["text"], log_body

                # strict mode: real namcap exit 0 + E: -> fail-closed, artifacts=[], NAMCAP_FAILED
                code, acc_s = submit_pkgbuild(base, real_pb, [label], namcap="strict")
                assert code == 202, (label, code, acc_s)
                det_s = wait_job(base, acc_s["id"])
                assert det_s["status"] == "failed", (label, det_s)
                assert det_s["artifacts"] == [], (label, det_s)
                # Ensure artifacts were blocked BEFORE upload/storage on server!
                art_dir = storage / "jobs" / str(acc_s["id"]) / "artifacts"
                assert not art_dir.exists() or list(art_dir.iterdir()) == [], (label, list(art_dir.iterdir()))
                assert det_s["namcap"]["mode"] == "strict", (label, det_s)
                assert det_s["namcap"]["status"] == "failed" and det_s["namcap"]["error_count"] >= 1, det_s
                _, diag = http_req(base, f"jobs/{acc_s['id']}/diagnosis")
                assert diag["analysis"]["category"] == "NAMCAP_FAILED", (label, diag)
                assert diag["analysis"]["code"] == "NAMCAP_FAILED", (label, diag)
                assert diag["analysis"]["stage"] == "namcap", (label, diag)
                assert diag["job"]["namcap"] == det_s["namcap"], diag

            # --- 3. Stub namcap matrix across BOTH socket worker and remote agent ---
            for label in ("sock-stub", "agent-stub"):
                # 3a. off mode -> zero namcap stage, no namcap field
                code, acc = submit_pkgbuild(base, make_pkgbuild("case-e-exit0"), [label], namcap="off")
                assert code == 202
                det = wait_job(base, acc["id"])
                assert det["status"] == "success" and "namcap" not in det, (label, det)
                _, log_body = http_req(base, f"jobs/{acc['id']}/log")
                assert "[kiln:stage=namcap]" not in log_body["text"]

                # 3b. strict + clean -> passed
                code, acc = submit_pkgbuild(base, make_pkgbuild("case-clean"), [label], namcap="strict")
                assert code == 202
                det = wait_job(base, acc["id"])
                assert det["status"] == "success" and len(det["artifacts"]) == 1, (label, det)
                assert det["namcap"]["status"] == "passed" and det["namcap"]["info_count"] == 1, det

                # 3c. strict + warnings only (0 E:) -> warnings, succeeds!
                code, acc = submit_pkgbuild(base, make_pkgbuild("case-warnonly"), [label], namcap="strict")
                assert code == 202
                det = wait_job(base, acc["id"])
                assert det["status"] == "success" and len(det["artifacts"]) == 1, (label, det)
                assert det["namcap"]["status"] == "warnings" and det["namcap"]["warning_count"] == 1, det

                # 3d. warn + exit 0 with E:/W:/I: -> succeeds, summary preserved, CLI display check
                code, acc = submit_pkgbuild(base, make_pkgbuild("case-e-exit0"), [label], namcap="warn")
                assert code == 202
                det = wait_job(base, acc["id"])
                assert det["status"] == "success" and len(det["artifacts"]) == 1, (label, det)
                nc = det["namcap"]
                assert (nc["status"], nc["error_count"], nc["warning_count"], nc["info_count"]) == (
                    "failed", 2, 1, 1
                ), (label, nc)
                # List API omits namcap & pkginfo
                _, listed = http_req(base, "jobs?limit=5")
                row = next(j for j in listed["jobs"] if j["id"] == acc["id"])
                assert "namcap" not in row, row
                assert all("pkginfo" not in a for a in row["artifacts"]), row
                # CLI status default vs --verbose vs --json
                st_default = subprocess.check_output(
                    [CLIENT, "-c", client_cfg, "status", str(acc["id"])], text=True, timeout=10
                )
                assert "Namcap" in st_default and "warn / failed (2E, 1W, 1I)" in st_default, st_default
                assert "Hidden (use --verbose)" in st_default and "token=" not in st_default, st_default
                assert "Namcap Summary" not in st_default and "Missing license" not in st_default, st_default
                st_verbose = subprocess.check_output(
                    [CLIENT, "-c", client_cfg, "status", str(acc["id"]), "--verbose"], text=True, timeout=10
                )
                assert "Namcap Summary" in st_verbose and "Missing license" in st_verbose, st_verbose
                assert "\x1b" not in st_verbose and "\t" not in st_verbose, repr(st_verbose)
                st_json = json.loads(
                    subprocess.check_output(
                        [CLIENT, "-c", client_cfg, "status", str(acc["id"]), "--json"], text=True, timeout=10
                    )
                )
                assert st_json["namcap"] == nc

                # 3e. Non-zero exit without E: -> warn succeeds (error), strict fails closed (NAMCAP_FAILED)
                code, acc_w = submit_pkgbuild(base, make_pkgbuild("case-nonzero"), [label], namcap="warn")
                assert code == 202
                det_w = wait_job(base, acc_w["id"])
                assert det_w["status"] == "success" and det_w["namcap"]["status"] == "error", (label, det_w)

                code, acc_s = submit_pkgbuild(base, make_pkgbuild("case-nonzero"), [label], namcap="strict")
                assert code == 202
                det_s = wait_job(base, acc_s["id"])
                assert det_s["status"] == "failed" and det_s["artifacts"] == [], (label, det_s)
                assert det_s["namcap"]["status"] == "error" and det_s["namcap"]["error_count"] == 0, det_s
                _, diag_s = http_req(base, f"jobs/{acc_s['id']}/diagnosis")
                assert diag_s["analysis"]["category"] == "NAMCAP_FAILED", (label, diag_s)
                assert diag_s["analysis"]["stage"] == "namcap", (label, diag_s)

                # 3f. Python traceback (even with exit 0 and no E:) -> warn succeeds, strict fails closed
                code, acc_w = submit_pkgbuild(base, make_pkgbuild("case-traceback"), [label], namcap="warn")
                assert code == 202
                det_w = wait_job(base, acc_w["id"])
                assert det_w["status"] == "success" and det_w["namcap"]["status"] == "error", (label, det_w)

                code, acc_s = submit_pkgbuild(base, make_pkgbuild("case-traceback"), [label], namcap="strict")
                assert code == 202
                det_s = wait_job(base, acc_s["id"])
                assert det_s["status"] == "failed" and det_s["artifacts"] == [], (label, det_s)
                assert det_s["namcap"]["status"] == "error", det_s
                _, diag_s = http_req(base, f"jobs/{acc_s['id']}/diagnosis")
                assert diag_s["analysis"]["category"] == "NAMCAP_FAILED", diag_s

                # 3g. Single-package timeout (per_package_timeout_seconds = 3)
                code, acc_w = submit_pkgbuild(base, make_pkgbuild("case-timeout"), [label], namcap="warn")
                assert code == 202
                det_w = wait_job(base, acc_w["id"])
                assert det_w["status"] == "success" and det_w["namcap"]["status"] == "timeout", (label, det_w)
                _, log_w = http_req(base, f"jobs/{acc_w['id']}/log")
                lower_log = log_w["text"].lower()
                assert "timed out" not in lower_log and "exit status: 124" not in lower_log and "timeout:" not in lower_log, log_w

                code, acc_s = submit_pkgbuild(base, make_pkgbuild("case-timeout"), [label], namcap="strict")
                assert code == 202
                det_s = wait_job(base, acc_s["id"])
                assert det_s["status"] == "failed" and det_s["artifacts"] == [], (label, det_s)
                assert det_s["namcap"]["status"] == "timeout", det_s
                _, diag_s = http_req(base, f"jobs/{acc_s['id']}/diagnosis")
                assert diag_s["analysis"]["category"] == "NAMCAP_FAILED", (label, diag_s)
                assert diag_s["analysis"]["stage"] == "namcap", diag_s

                # 3h. Multi-split-package total job budget (3 packages * 2s > total_timeout_seconds=4)
                split_pb = make_pkgbuild(
                    "case-split",
                    split_names=["case-split-a", "case-split-b", "case-split-c"],
                )
                code, acc_sp = submit_pkgbuild(base, split_pb, [label], namcap="strict")
                assert code == 202
                det_sp = wait_job(base, acc_sp["id"])
                assert det_sp["status"] == "failed" and det_sp["artifacts"] == [], (label, det_sp)
                assert det_sp["namcap"]["status"] == "timeout", (label, det_sp)

                # 3i. 256 KiB UTF-8 raw log truncation + 16 KiB socket frame protection + E:-first trimming
                code, acc_h = submit_pkgbuild(base, make_pkgbuild("case-huge"), [label], namcap="warn")
                assert code == 202
                det_h = wait_job(base, acc_h["id"])
                assert det_h["status"] == "success", (label, det_h)
                nc_h = det_h["namcap"]
                assert nc_h["error_count"] == 25 and nc_h["warning_count"] == 40 and nc_h["info_count"] == 40, (label, nc_h)
                assert nc_h["truncated"] is True, nc_h
                assert len(nc_h["messages"]) <= 64, nc_h
                # All 25 E: findings must be prioritized ahead of W:/I:
                assert all(" E: " in m for m in nc_h["messages"][:25]), nc_h["messages"][:26]
                assert len(json.dumps({"namcap": nc_h}).encode()) < 16384
                _, log_h = http_req(base, f"jobs/{acc_h['id']}/log?offset=0&limit=262144")
                # Read full log in chunks
                full_log = log_h["text"]
                offset = log_h["next_offset"]
                while True:
                    _, page = http_req(base, f"jobs/{acc_h['id']}/log?offset={offset}&limit=262144")
                    if page["next_offset"] == offset:
                        break
                    full_log += page["text"]
                    offset = page["next_offset"]
                assert "\ufffd" not in full_log, "UTF-8 replacement char found in truncated log"
                assert "truncated at 256 KiB limit" in full_log, (label, full_log[-400:])

                # 3j. Warn namcap containing timeout/transport keywords does NOT pollute post-namcap failure diagnosis
                code, acc_p = submit_pkgbuild(
                    base,
                    make_pkgbuild("case-warn-poison", pkgver="2.0"),
                    [label],
                    namcap="warn",
                    extra_spec={"expected_version": "1.0-1"},
                )
                assert code == 202
                det_p = wait_job(base, acc_p["id"])
                assert det_p["status"] == "failed", (label, det_p)
                _, diag_p = http_req(base, f"jobs/{acc_p['id']}/diagnosis")
                assert diag_p["analysis"]["category"] == "VERSION_MISMATCH", (label, diag_p)

            # --- 4. Missing binary -> skipped in warn, fail-closed in strict ---
            code, acc_mw = submit_pkgbuild(base, make_pkgbuild("case-clean"), ["sock-missing"], namcap="warn")
            assert code == 202
            det_mw = wait_job(base, acc_mw["id"])
            assert det_mw["status"] == "success" and det_mw["namcap"]["status"] == "skipped", det_mw

            code, acc_ms = submit_pkgbuild(base, make_pkgbuild("case-clean"), ["sock-missing"], namcap="strict")
            assert code == 202
            det_ms = wait_job(base, acc_ms["id"])
            assert det_ms["status"] == "failed" and det_ms["artifacts"] == [], det_ms
            assert det_ms["namcap"]["status"] == "skipped", det_ms
            _, diag_ms = http_req(base, f"jobs/{acc_ms['id']}/diagnosis")
            assert diag_ms["analysis"]["category"] == "NAMCAP_FAILED", diag_ms

            # --- 5. Server-side validation of POST /api/v1/jobs/{id}/complete ---
            manual_worker = "manual-validator-worker"
            code, _ = http_req(
                base,
                "worker/register",
                {"id": manual_worker, "arch": ARCH, "kinds": ["arch-pkg"], "labels": ["manual-val"]},
            )
            assert code == 200
            # Create a dummy valid package via makepkg to test complete() responses
            pkg_tmp = root / "manual-pkg"
            pkg_tmp.mkdir()
            (pkg_tmp / "PKGBUILD").write_text(make_pkgbuild("manual-pkg", extra="license=('MIT')"))
            subprocess.run(
                ["makepkg", "-f", "--nodeps", "--noconfirm", "--nosign"],
                cwd=pkg_tmp,
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            pkg_file = next(pkg_tmp.glob("manual-pkg-*.pkg.tar.*"))
            pkg_bytes = pkg_file.read_bytes()

            code, acc_v = submit_pkgbuild(base, make_pkgbuild("manual-pkg"), ["manual-val"], namcap="strict")
            assert code == 202
            job_v = acc_v["id"]
            code, claim = http_req(base, "worker/claim", {"id": manual_worker})
            assert code == 200 and claim["job"]["id"] == job_v and claim["job"]["namcap_mode"] == "strict", claim
            code, receipt = http_req(
                base,
                f"jobs/{job_v}/artifacts/upload/{pkg_file.name}",
                pkg_bytes,
                headers={"X-Worker-Id": manual_worker},
            )
            assert code == 201

            bad_summaries = [
                # Unknown extra key
                {
                    "mode": "strict", "status": "passed", "error_count": 0,
                    "warning_count": 0, "info_count": 0, "truncated": False,
                    "messages": [], "extra_forged": 1,
                },
                # Invalid status enum
                {
                    "mode": "strict", "status": "ok", "error_count": 0,
                    "warning_count": 0, "info_count": 0, "truncated": False,
                    "messages": [],
                },
                # Mode mismatch (warn on strict job)
                {
                    "mode": "warn", "status": "passed", "error_count": 0,
                    "warning_count": 0, "info_count": 0, "truncated": False,
                    "messages": [],
                },
                # > 64 messages
                {
                    "mode": "strict", "status": "warnings", "error_count": 0,
                    "warning_count": 65, "info_count": 0, "truncated": False,
                    "messages": ["m W: x"] * 65,
                },
                # Message > 512 bytes
                {
                    "mode": "strict", "status": "warnings", "error_count": 0,
                    "warning_count": 1, "info_count": 0, "truncated": False,
                    "messages": ["x" * 513],
                },
                # Total JSON > 16 KiB
                {
                    "mode": "strict", "status": "warnings", "error_count": 0,
                    "warning_count": 64, "info_count": 0, "truncated": False,
                    "messages": ["x" * 400] * 64,
                },
                # Contradictory passed with errors
                {
                    "mode": "strict", "status": "passed", "error_count": 1,
                    "warning_count": 0, "info_count": 0, "truncated": False,
                    "messages": ["m E: bad"],
                },
            ]
            for bad in bad_summaries:
                code, err = http_req(
                    base,
                    f"jobs/{job_v}/complete",
                    {"worker": manual_worker, "status": "success", "artifacts": [receipt], "namcap": bad},
                )
                assert code == 400, (bad, code, err)

            # Valid complete returns 200 AND omits namcap & pkginfo from complete response!
            valid_nc = {
                "mode": "strict",
                "status": "passed",
                "error_count": 0,
                "warning_count": 0,
                "info_count": 0,
                "truncated": False,
                "messages": [],
            }
            code, comp = http_req(
                base,
                f"jobs/{job_v}/complete",
                {"worker": manual_worker, "status": "success", "artifacts": [receipt], "namcap": valid_nc},
            )
            assert code == 200 and comp["status"] == "success", (code, comp)
            assert "namcap" not in comp, comp
            assert all("pkginfo" not in a for a in comp["artifacts"]), comp
            _, det_v = http_req(base, f"jobs/{job_v}")
            assert det_v["namcap"] == valid_nc, det_v

            # Strict job claiming success WITHOUT namcap summary -> server fails closed!
            code, acc_bypass = submit_pkgbuild(base, make_pkgbuild("manual-pkg"), ["manual-val"], namcap="strict")
            assert code == 202
            job_b = acc_bypass["id"]
            code, claim_b = http_req(base, "worker/claim", {"id": manual_worker})
            assert code == 200 and claim_b["job"]["id"] == job_b
            code, receipt_b = http_req(
                base,
                f"jobs/{job_b}/artifacts/upload/{pkg_file.name}",
                pkg_bytes,
                headers={"X-Worker-Id": manual_worker},
            )
            assert code == 201
            code, comp_b = http_req(
                base,
                f"jobs/{job_b}/complete",
                {"worker": manual_worker, "status": "success", "artifacts": [receipt_b]},
            )
            assert code == 200 and comp_b["status"] == "failed" and comp_b["artifacts"] == [], (code, comp_b)
            _, det_b = http_req(base, f"jobs/{job_b}")
            assert det_b["status"] == "failed" and det_b["artifacts"] == [] and det_b["namcap"]["status"] == "skipped", det_b

            # Off job receiving unexpected namcap summary -> HTTP 400!
            code, acc_off = submit_pkgbuild(base, make_pkgbuild("manual-pkg"), ["manual-val"], namcap="off")
            assert code == 202
            job_off = acc_off["id"]
            code, claim_off = http_req(base, "worker/claim", {"id": manual_worker})
            assert code == 200 and claim_off["job"]["id"] == job_off
            code, err_off = http_req(
                base,
                f"jobs/{job_off}/complete",
                {
                    "worker": manual_worker,
                    "status": "failed",
                    "error": "x",
                    "artifacts": [],
                    "namcap": {
                        "mode": "warn", "status": "passed", "error_count": 0,
                        "warning_count": 0, "info_count": 0, "truncated": False, "messages": [],
                    },
                },
            )
            assert code == 400, (code, err_off)

            # --- 6. Legacy DB record without namcap works smoothly ---
            with sqlite3.connect(storage / "builder.db") as db:
                legacy_id = db.execute(
                    "insert into builder_jobs(arch, profile, spec, status, artifacts) values(?, ?, '{}', 'success', '[]')",
                    (ARCH, f"extra-{ARCH}"),
                ).lastrowid
            _, legacy_det = http_req(base, f"jobs/{legacy_id}")
            assert "namcap" not in legacy_det and legacy_det["status"] == "success", legacy_det
            legacy_out = subprocess.check_output(
                [CLIENT, "-c", client_cfg, "status", str(legacy_id), "--verbose"], text=True, timeout=10
            )
            assert "Namcap" not in legacy_out, legacy_out
        finally:
            for p in procs:
                p.terminate()
            for p in procs:
                try:
                    p.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait(timeout=5)


def run_policy_suite():
    """Verify server/profile minimum namcap mode policy and anti-downgrade enforcement."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        storage = root / "storage"
        port = free_port()
        base = f"http://127.0.0.1:{port}"
        server_cfg = root / "policy-server.toml"
        server_cfg.write_text(
            f'listen = "127.0.0.1:{port}"\n'
            f'storage = "{storage}"\n'
            f'key = "{KEY}"\n'
            'allow_remote_workers = true\n'
            '\n'
            '[namcap]\n'
            'min_mode = "warn"\n'
            '[namcap.profiles]\n'
            f'strict-{ARCH} = "strict"\n'
        )
        client_cfg = root / "client.toml"
        client_cfg.write_text(f'url = "{base}"\nkey = "{KEY}"\n')

        server = subprocess.Popen([BUILDER, "serve", "-c", server_cfg])
        try:
            wait_health(base, server)
            worker_id = "policy-worker"
            code, _ = http_req(
                base,
                "worker/register",
                {
                    "id": worker_id,
                    "arch": ARCH,
                    "profiles": [f"extra-{ARCH}", f"strict-{ARCH}"],
                    "kinds": ["arch-pkg", "custom"],
                },
            )
            assert code == 200

            pb_dir = root / "pkg"
            pb_dir.mkdir()
            (pb_dir / "PKGBUILD").write_text(make_pkgbuild("policy-demo"))

            # 1. Client omits --namcap on default profile -> inherits server min_mode ("warn")!
            out = subprocess.check_output(
                [CLIENT, "-c", client_cfg, "submit", "--pkgbuild", str(pb_dir), "--arch", ARCH, "--json"],
                text=True,
                timeout=15,
            )
            job1 = json.loads(out)["id"]
            code, claim1 = http_req(base, "worker/claim", {"id": worker_id})
            assert code == 200 and claim1["job"]["id"] == job1
            assert claim1["job"]["namcap_mode"] == "warn", claim1

            # 2. Client explicitly downgrades to --namcap off on warn profile -> HTTP 400 rejected!
            downgrade = subprocess.run(
                [CLIENT, "-c", client_cfg, "submit", "--pkgbuild", str(pb_dir), "--arch", ARCH, "--namcap", "off"],
                text=True,
                capture_output=True,
                timeout=15,
            )
            assert downgrade.returncode != 0 and "minimum policy" in downgrade.stderr, downgrade

            # 3. Client upgrades to --namcap strict on warn profile -> accepted as strict!
            out2 = subprocess.check_output(
                [
                    CLIENT, "-c", client_cfg, "submit",
                    "--pkgbuild", str(pb_dir), "--arch", ARCH, "--namcap", "strict", "--json",
                ],
                text=True,
                timeout=15,
            )
            job2 = json.loads(out2)["id"]
            code, claim2 = http_req(base, "worker/claim", {"id": worker_id})
            assert code == 200 and claim2["job"]["id"] == job2
            assert claim2["job"]["namcap_mode"] == "strict", claim2

            # 4. Client omits --namcap on strict-<arch> profile -> inherits profile min_mode ("strict")!
            out3 = subprocess.check_output(
                [
                    CLIENT, "-c", client_cfg, "submit",
                    "--pkgbuild", str(pb_dir), "--arch", ARCH, "--profile", f"strict-{ARCH}", "--json",
                ],
                text=True,
                timeout=15,
            )
            job3 = json.loads(out3)["id"]
            code, claim3 = http_req(base, "worker/claim", {"id": worker_id})
            assert code == 200 and claim3["job"]["id"] == job3
            assert claim3["job"]["namcap_mode"] == "strict", claim3

            # 5. Explicit downgrade to warn or off on strict-<arch> profile -> HTTP 400 rejected!
            for lower in ("off", "warn"):
                code, err = submit_pkgbuild(
                    base,
                    make_pkgbuild("policy-demo"),
                    [],
                    namcap=lower,
                    extra_spec={"profile": f"strict-{ARCH}"},
                )
                assert code == 400 and "minimum policy" in err["error"]["message"], (lower, code, err)

            # 6. Non-arch-pkg job is unaffected by arch-pkg namcap minimum policy.
            code, custom_acc = http_req(
                base,
                "jobs",
                {"arch": ARCH, "kind": "custom", "entrypoint": "run.sh"},
            )
            assert code == 202, (code, custom_acc)
        finally:
            server.terminate()
            server.wait(timeout=10)


if __name__ == "__main__":
    run_core_suite()
    run_policy_suite()
    print("builder namcap ok")
