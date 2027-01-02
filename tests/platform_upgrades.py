"""End-to-end tests for Kiln platform upgrades:
1. Strict config schema validation, typo hints, config-check, doctor, init-worker, GC
2. Structured failure diagnosis, 3-role auth (admin/agent/reader), /api/v1/overview,
   multi-arch MCP + safe --allow-trial agent draft/trial loop
3. Distributed pull-based kilnd agent, multi-kind image (qcow2/iso) & custom drivers,
   label routing, separate worker_key, pause/resume, kilnd diagnosis, GC, and dashboard UI
"""
import hashlib
import json
import os
from datetime import datetime, timedelta, timezone
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

kiln = Path("target/debug/kiln").resolve()
kilnd = Path("target/debug/kilnd").resolve()
kilnc = Path("target/debug/kilnc").resolve()


def free_addr():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return "127.0.0.1:%d" % sock.getsockname()[1]


def http_req(url, token=None, body=None, method=None, raw=False, expected=None):
    headers = {}
    if token is not None:
        headers["Authorization"] = "Bearer " + token
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        resp = urllib.request.urlopen(req, timeout=10)
    except urllib.error.HTTPError as err:
        resp = err
    if expected is not None:
        assert resp.code == expected, (url, resp.code, expected, resp.read())
    with resp:
        payload = resp.read()
        return payload if raw else json.loads(payload)


def await_until(fn, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            val = fn()
            if val:
                return val
        except Exception:
            pass
        time.sleep(0.15)
    raise TimeoutError(f"timed out waiting for condition: {fn}")


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)

    # ------------------------------------------------------------------
    # 1. Config schema validation, typo hints, doctor, init-worker
    # ------------------------------------------------------------------
    bad_cfg = root / "bad.toml"
    bad_cfg.write_text('source = "."\nbuilder = "archive"\nsinging_key = "ABC"\n')
    res = subprocess.run([kiln, "config-check", bad_cfg], capture_output=True, text=True)
    assert res.returncode != 0 and "signing_key" in res.stderr, res

    scaffold_dir = root / "scaffold"
    subprocess.run([kiln, "init-worker", scaffold_dir], check=True)
    assert (scaffold_dir / "worker.toml").is_file()
    assert os.access(scaffold_dir / "qemu-user/arch-nspawn", os.X_OK)
    assert os.access(scaffold_dir / "qemu-user/prepare-build", os.X_OK)

    # ------------------------------------------------------------------
    # 2. Kiln controller: 3-role auth, diagnosis, overview, MCP trial loop, GC
    # ------------------------------------------------------------------
    pkgs = root / "pkgs"
    for name in ("hello", "broken"):
        (pkgs / name).mkdir(parents=True)
        (pkgs / name / "PKGBUILD").write_text(
            f"pkgname={name}\npkgver=1.0\npkgrel=1\narch=(any)\n"
        )

    plugin = root / "test-plugin"
    plugin.write_text(
        """#!/bin/sh
set -eu
pkg="$1"
out="$3"
if [ "$pkg" = "broken" ] && ! grep -q "FIXED" PKGBUILD; then
    echo "==> [kiln:stage=deps]"
    echo "error: target not found: libmagic-dev"
    echo "==> ERROR: 'pacman' failed to install missing dependencies."
    exit 8
fi
cp PKGBUILD "$out/$pkg.bin"
"""
    )
    plugin.chmod(0o755)

    kiln_addr = free_addr()
    kiln_cfg = root / "kiln.toml"
    kiln_cfg.write_text(
        f"""name = "ci"
source = "{pkgs}"
state = "{root / 'kiln-state'}"
listen = "{kiln_addr}"
arch = "x86_64"
builder = "plugin"
plugin = "{plugin}"
publish = "manual"

[retention]
jobs_per_package = 1
releases = 1

[targets.aarch64]
builder = "plugin"
plugin = "{plugin}"
publish = "manual"
"""
    )
    cc = subprocess.check_output([kiln, "config-check", kiln_cfg], text=True)
    assert json.loads(cc)["ok"] is True
    doc = subprocess.check_output([kiln, "doctor", kiln_cfg, "--json"], text=True)
    assert json.loads(doc)["ok"] is True

    server = subprocess.Popen([kiln, "serve", kiln_cfg], env={**os.environ, "TZ": "Asia/Kathmandu"})
    try:
        admin_tok = await_until(
            lambda: (root / "kiln-state/token").read_text().strip()
            if (root / "kiln-state/token").is_file()
            else None
        )
        agent_tok = (root / "kiln-state/agent-token").read_text().strip()
        reader_tok = (root / "kiln-state/reader-token").read_text().strip()
        base = f"http://{kiln_addr}"

        await_until(lambda: http_req(f"{base}/api/v1/health", admin_tok, expected=200))
        assert http_req(f"{base}/api/v1/health", agent_tok, expected=200)["role"] == "agent"
        assert http_req(f"{base}/api/v1/health", reader_tok, expected=200)["role"] == "reader"

        # Agent cannot call admin endpoints (returns 403), reader gets 401
        http_req(f"{base}/api/v1/nodes/x86_64/pause", agent_tok, body={}, expected=403)
        http_req(f"{base}/api/v1/gc", agent_tok, body={"dry_run": True}, expected=403)
        http_req(f"{base}/api/v1/nodes/x86_64/pause", reader_tok, body={}, expected=401)

        # Run broken + hello on x86_64 via batch
        batch = http_req(
            f"{base}/api/v1/batches",
            admin_tok,
            body={"packages": ["hello", "broken"], "architectures": ["x86_64"], "force": True},
            expected=202,
        )
        hello_id = batch["jobs"]["x86_64"]["hello"]["id"]
        broken_id = batch["jobs"]["x86_64"]["broken"]["id"]
        await_until(
            lambda: http_req(f"{base}/api/v1/jobs/{hello_id}", reader_tok)["status"] == "success"
        )
        await_until(
            lambda: http_req(f"{base}/api/v1/jobs/{broken_id}", reader_tok)["status"] == "failed"
        )

        # Structured diagnosis check
        diag = http_req(f"{base}/api/v1/jobs/{broken_id}/diagnosis", reader_tok, expected=200)
        assert diag["code"] == "BUILD_FAILED", diag
        assert diag["analysis"]["category"] == "DEPENDENCY_MISSING", diag
        assert diag["analysis"]["stage"] == "deps", diag
        assert "libmagic-dev" in diag["analysis"]["missing_dependencies"], diag
        assert len(diag["analysis"]["suggested_actions"]) > 0, diag

        # Cross-arch overview check
        overview = http_req(f"{base}/api/v1/overview", reader_tok, expected=200)
        assert overview["repo"] == "ci"
        assert set(overview["architectures"]) == {"x86_64", "aarch64"}
        assert overview["summary"]["failed_recent"] >= 1
        assert len(overview["matrix"]) >= 2

        # MCP read-only vs --allow-trial safe agent workflow
        def mcp_rpc(extra_args, requests):
            inp = "\n".join(json.dumps(r) for r in requests) + "\n"
            out = subprocess.check_output(
                [kiln, "mcp", kiln_cfg, *extra_args], input=inp, text=True, timeout=15
            )
            return [json.loads(line) for line in out.strip().splitlines()]

        ro_res = mcp_rpc(
            [],
            [
                {"id": 1, "method": "tools/list"},
                {"id": 2, "method": "tools/call", "params": {"name": "overview", "arguments": {}}},
                {
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": "diagnose", "arguments": {"id": broken_id}},
                },
                {
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "save_draft",
                        "arguments": {"package": "broken", "file": "PKGBUILD", "etag": "x", "text": "y"},
                    },
                },
            ],
        )
        ro_names = {t["name"] for t in ro_res[0]["result"]["tools"]}
        assert {"overview", "nodes", "read_recipe", "batches", "service_logs", "job_inputs"} <= ro_names
        assert "save_draft" not in ro_names and "trial_build" not in ro_names
        assert json.loads(ro_res[1]["result"]["content"][0]["text"])["repo"] == "ci"
        assert (
            json.loads(ro_res[2]["result"]["content"][0]["text"])["analysis"]["category"]
            == "DEPENDENCY_MISSING"
        )
        assert "error" in ro_res[3]

        # Now run MCP with --allow-trial: read -> save_draft -> trial_build on aarch64 -> verify success!
        rw_init = mcp_rpc(
            ["--allow-trial"],
            [
                {"id": 1, "method": "tools/list"},
                {
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "read_recipe",
                        "arguments": {"package": "broken", "file": "PKGBUILD"},
                    },
                },
            ],
        )
        rw_names = {t["name"] for t in rw_init[0]["result"]["tools"]}
        assert {"save_draft", "discard_draft", "trial_build", "check_upstream"} <= rw_names
        recipe_doc = json.loads(rw_init[1]["result"]["content"][0]["text"])
        etag = recipe_doc["etag"]
        fixed_text = recipe_doc["text"] + "# FIXED\n"

        rw_save = mcp_rpc(
            ["--allow-trial"],
            [
                {
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "save_draft",
                        "arguments": {
                            "package": "broken",
                            "file": "PKGBUILD",
                            "etag": etag,
                            "text": fixed_text,
                        },
                    },
                }
            ],
        )
        saved_doc = json.loads(rw_save[0]["result"]["content"][0]["text"])
        assert saved_doc["draft"] == fixed_text

        rw_trial = mcp_rpc(
            ["--allow-trial"],
            [
                {
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "trial_build",
                        "arguments": {
                            "package": "broken",
                            "file": "PKGBUILD",
                            "etag": saved_doc["etag"],
                            "arch": "aarch64",
                        },
                    },
                }
            ],
        )
        trial_job_id = json.loads(rw_trial[0]["result"]["content"][0]["text"])["id"]
        trial_status = await_until(
            lambda: (
                j
                if (
                    j := http_req(
                        f"{base}/targets/aarch64/api/v1/jobs/{trial_job_id}", reader_tok
                    )
                )["status"]
                == "success"
                else None
            )
        )
        assert trial_status["trial"] is True

        # Agent still cannot publish the successful hello job or remove published packages
        http_req(f"{base}/api/v1/jobs/{hello_id}/publish", agent_tok, body={}, expected=403)
        http_req(f"{base}/api/v1/releases/remove", agent_tok, body={"package": "hello"}, expected=403)

        # Admin publishes hello, inspects /api/v1/releases/detail, then removes it cleanly
        http_req(f"{base}/api/v1/jobs/{hello_id}/publish", admin_tok, body={}, expected=200)
        rel_detail = http_req(f"{base}/api/v1/releases/detail", reader_tok, expected=200)
        assert any(p["pkgbase"] == "hello" for p in rel_detail["packages"]), rel_detail
        assert len(rel_detail["generations"]) >= 1 and rel_detail["generations"][0]["active"] is True
        # Wrong typed confirmation must be rejected
        http_req(
            f"{base}/api/v1/releases/remove",
            admin_tok,
            body={"package": "hello", "confirm": "wrong-name"},
            expected=400,
        )
        after_rm = http_req(
            f"{base}/api/v1/releases/remove",
            admin_tok,
            body={"package": "hello", "confirm": "hello"},
            expected=200,
        )
        assert not any(p["pkgbase"] == "hello" for p in after_rm["packages"]), after_rm

        # Build hello two more times and test GC retention (jobs_per_package = 1)
        for _ in range(2):
            r = http_req(
                f"{base}/api/v1/batches",
                admin_tok,
                body={"packages": ["hello"], "architectures": ["x86_64"], "force": True},
                expected=202,
            )
            jid = r["jobs"]["x86_64"]["hello"]["id"]
            await_until(
                lambda: http_req(f"{base}/api/v1/jobs/{jid}", reader_tok)["status"] == "success"
            )
        gc_dry = http_req(f"{base}/api/v1/gc", admin_tok, body={"dry_run": True}, expected=200)
        assert len(gc_dry["results"][0]["removed_jobs"]) >= 1, gc_dry
        gc_real = http_req(f"{base}/api/v1/gc", admin_tok, body={"dry_run": False}, expected=200)
        assert len(gc_real["results"][0]["removed_jobs"]) >= 1, gc_real

        # Settings & config management API (admin-only, validation, etag conflict, backup, doctor)
        http_req(f"{base}/api/v1/settings", reader_tok, expected=401)
        http_req(f"{base}/api/v1/settings", agent_tok, expected=403)
        http_req(f"{base}/api/v1/settings/doctor", reader_tok, expected=401)
        http_req(f"{base}/api/v1/settings/doctor", agent_tok, expected=403)
        http_req(f"{base}/api/v1/settings", agent_tok, body={"etag": "x", "text": ""}, expected=403)

        st0 = http_req(f"{base}/api/v1/settings", admin_tok, expected=200)
        assert st0["writable"] is True and st0["parsed"]["name"] == "ci", st0
        orig_text = st0["text"]
        orig_etag = st0["etag"]

        # Reject invalid typo key in raw TOML validation
        http_req(
            f"{base}/api/v1/settings/validate",
            admin_tok,
            body={"text": orig_text + '\nsinging_key = "BAD"\n'},
            expected=400,
        )
        # Validate and save structured patch
        val_ok = http_req(
            f"{base}/api/v1/settings/validate",
            admin_tok,
            body={"patch": {"workers": 3, "targets": {"aarch64": {"workers": 2}}, "retention": {"releases": 4}}},
            expected=200,
        )
        assert val_ok["ok"] is True and val_ok["parsed"]["workers"] == 3, val_ok
        assert val_ok["schedule_preview"] is None, val_ok

        validate = f"{base}/api/v1/settings/validate"
        sparse = 'schedule = "0 7 29 2 *"\n' + orig_text
        preview = http_req(validate, admin_tok, body={"text": sparse}, expected=200)
        assert preview["text"] == sparse and preview["parsed"]["schedule"] == "0 7 29 2 *", preview
        schedule = preview["schedule_preview"]
        offset = timedelta(hours=5, minutes=45)
        assert schedule["tz_offset_seconds"] == offset.total_seconds(), schedule
        local_run = datetime.fromtimestamp(schedule["next_run"], timezone(offset))
        assert (local_run.month, local_run.day, local_run.hour, local_run.minute) == (2, 29, 7, 0), schedule

        unreachable = http_req(validate, admin_tok, body={"patch": {"schedule": "0 0 31 2 *"}}, expected=400)
        assert "never matches" in unreachable["error"] and "schedule_preview" not in unreachable, unreachable
        no_cron = http_req(validate, admin_tok, body={"patch": {"schedule": None, "interval": 60}}, expected=200)
        assert no_cron["schedule_preview"] is None, no_cron
        invalid = http_req(validate, admin_tok, body={"patch": {"schedule": "0 25 * * *"}}, expected=400)
        assert "invalid cron expression" in invalid["error"] and "schedule_preview" not in invalid, invalid
        assert kiln_cfg.read_text() == orig_text

        saved = http_req(
            f"{base}/api/v1/settings",
            admin_tok,
            body={
                "etag": orig_etag,
                "patch": {"workers": 3, "targets": {"aarch64": {"workers": 2}}, "retention": {"releases": 4}},
            },
            expected=200,
        )
        assert saved["saved"] is True and saved["etag"] != orig_etag, saved
        assert saved["parsed"]["workers"] == 3
        assert saved["parsed"]["targets"]["aarch64"]["workers"] == 2
        assert saved["parsed"]["retention"]["releases"] == 4
        assert saved["backup"] and any(b["name"] == saved["backup"] for b in saved["backups"]), saved

        # Stale etag must return 409 Conflict
        http_req(
            f"{base}/api/v1/settings",
            admin_tok,
            body={"etag": orig_etag, "text": orig_text},
            expected=409,
        )
        # Read backup and restore via raw text editor API
        bak = http_req(f"{base}/api/v1/settings/backups/{saved['backup']}", admin_tok, expected=200)
        assert bak["text"] == orig_text, bak
        restored = http_req(
            f"{base}/api/v1/settings",
            admin_tok,
            body={"etag": saved["etag"], "text": bak["text"]},
            expected=200,
        )
        assert restored["text"] == orig_text
        doc_api = http_req(f"{base}/api/v1/settings/doctor", admin_tok, expected=200)
        assert doc_api["ok"] is True, doc_api

        # Recipe deletion API (admin-only + typed confirmation required)
        http_req(
            f"{base}/api/v1/recipe-delete",
            reader_tok,
            body={"package": "broken", "confirm": "broken"},
            expected=401,
        )
        http_req(
            f"{base}/api/v1/recipe-delete",
            agent_tok,
            body={"package": "broken", "confirm": "broken"},
            expected=403,
        )
        http_req(
            f"{base}/api/v1/recipe-delete",
            admin_tok,
            body={"package": "broken", "confirm": "wrong"},
            expected=400,
        )
        del_res = http_req(
            f"{base}/api/v1/recipe-delete",
            admin_tok,
            body={"package": "broken", "confirm": "broken"},
            expected=200,
        )
        assert del_res["deleted"] == "broken" and del_res["mode"] == "local", del_res
        pkgs_after = http_req(f"{base}/api/v1/packages", reader_tok, expected=200)
        assert not any(p["name"] == "broken" for p in pkgs_after), pkgs_after

        print("Part 1 & 2 (config, doctor, 3-role auth, diagnosis, overview, MCP trial loop, GC, settings, delete) OK")
    finally:
        server.terminate()
        server.wait(timeout=10)

    # ------------------------------------------------------------------
    # 3. Distributed Pull-Based kilnd Agent + Multi-Kind (qcow2 / iso / custom)
    # ------------------------------------------------------------------
    builder_addr = free_addr()
    api_key_file = root / "builder.key"
    worker_key_file = root / "worker.key"
    subprocess.run([kilnd, "keygen", api_key_file], check=True)
    subprocess.run([kilnd, "keygen", worker_key_file], check=True)
    api_key = api_key_file.read_text().strip()
    worker_key = worker_key_file.read_text().strip()

    image_driver = root / "image-driver"
    image_driver.write_text(
        """#!/bin/sh
set -eu
echo "==> [kiln:stage=prepare]"
echo "Image build for arch=$KILN_ARCH kind=$KILN_KIND"
test -f "$KILN_WORK_DIR/image.conf"
echo "==> [kiln:stage=build]"
printf "QCOW2-TEST-IMAGE-%s\\n" "$KILN_ARCH" > "$KILN_OUT_DIR/arch-cloud.qcow2"
printf "ISO9660-TEST-IMAGE-%s\\n" "$KILN_ARCH" > "$KILN_OUT_DIR/arch-live.iso"
echo "==> [kiln:stage=package]"
echo "Done generating VM images"
"""
    )
    image_driver.chmod(0o755)

    kilnd_cfg = root / "kilnd.toml"
    kilnd_cfg.write_text(
        f"""listen = "{builder_addr}"
storage = "{root / 'builder-storage'}"
key_file = "{api_key_file}"
worker_key_file = "{worker_key_file}"
allow_remote_workers = true
lease_seconds = 30
max_retries = 1
"""
    )
    bdoc = subprocess.check_output([kilnd, "doctor", "-c", kilnd_cfg, "--json"], text=True)
    assert json.loads(bdoc)["ok"] is True

    img_worker_cfg = root / "img-worker.toml"
    img_worker_cfg.write_text(
        f"""id = "img-kvm-01"
arch = "x86_64"
executor = "driver"
server = "http://{builder_addr}"
key_file = "{worker_key_file}"
kinds = ["image"]
labels = ["kvm", "fast"]
poll_seconds = 1
heartbeat_seconds = 2

[drivers]
image = "{image_driver}"
"""
    )

    arm_worker_cfg = root / "arm-worker.toml"
    arm_worker_cfg.write_text(
        f"""id = "arm-native-01"
arch = "aarch64"
executor = "driver"
server = "http://{builder_addr}"
key_file = "{worker_key_file}"
kinds = ["custom"]
labels = ["native"]
allow_custom_entrypoint = true
poll_seconds = 1
heartbeat_seconds = 2
"""
    )

    client_cfg = root / "client.toml"
    client_cfg.write_text(f'url = "http://{builder_addr}"\nkey = "{api_key}"\n')

    bserver = subprocess.Popen([kilnd, "serve", "-c", kilnd_cfg])
    w1 = subprocess.Popen([kilnd, "agent", "-c", img_worker_cfg])
    w2 = subprocess.Popen([kilnd, "agent", "-c", arm_worker_cfg])
    try:
        burl = f"http://{builder_addr}"
        health = await_until(lambda: http_req(f"{burl}/api/v1/health", api_key, expected=200))
        assert {"job_kinds", "remote_workers", "diagnosis", "gc", "log_tail"} <= set(health["features"]), health

        # Verify built-in kilnd Dashboard HTML at GET /
        dash = http_req(f"{burl}/", raw=True, expected=200)
        assert b"Kiln Builder" in dash

        # Wait for both remote pull agents to register
        def both_online():
            ws = http_req(f"{burl}/api/v1/workers", api_key, expected=200)["workers"]
            ids = {w["id"]: w for w in ws if w["status"].get("online")}
            return ids if {"img-kvm-01", "arm-native-01"} <= set(ids) else None

        workers_map = await_until(both_online)
        assert workers_map["img-kvm-01"]["mode"] == "remote"
        assert "kvm" in workers_map["img-kvm-01"]["labels"]
        assert "image" in workers_map["img-kvm-01"]["kinds"]

        # Submit a multi-kind VM image job (qcow2 + iso) via kilnc!
        # Also verify --tag is strictly isolated from --label worker routing:
        # 'unmatched-display-tag' is NOT a worker label, yet img-kvm-01 must still claim this job.
        job_dir = root / "img-recipe"
        job_dir.mkdir()
        (job_dir / "image.conf").write_text("PROFILE=cloud\n")
        img_job = subprocess.check_output(
            [
                kilnc,
                "-c",
                client_cfg,
                "submit",
                "--kind",
                "image",
                "--arch",
                "x86_64",
                "--label",
                "kvm",
                "--tag",
                "release",
                "--tag",
                "unmatched-display-tag",
                "--tag",
                "release",
                "--pkgbuild",
                str(job_dir),
                "--file",
                "image.conf",
            ],
            text=True,
            timeout=15,
        ).strip()
        log_out = subprocess.check_output(
            [kilnc, "-c", client_cfg, "attach", img_job], text=True, timeout=20
        )
        assert "Done generating VM images" in log_out, log_out

        st = json.loads(
            subprocess.check_output(
                [kilnc, "-c", client_cfg, "--json", "status", img_job], text=True
            )
        )
        assert st["status"] == "success" and st["worker"] == "img-kvm-01", st
        assert st["kind"] == "image"
        assert st["name"] is None, st
        assert st["labels"] == ["kvm"], st
        assert st["tags"] == ["release", "unmatched-display-tag"], st
        img_status_txt = subprocess.check_output(
            [kilnc, "-c", client_cfg, "status", img_job], text=True
        )
        assert any(line.startswith("Name") and line.endswith("  -") for line in img_status_txt.splitlines()), img_status_txt
        assert "release, unmatched-display-tag" in img_status_txt, img_status_txt
        assert "Hidden (use --verbose)" in img_status_txt and "token=" not in img_status_txt, img_status_txt
        img_verbose_txt = subprocess.check_output(
            [kilnc, "-c", client_cfg, "status", img_job, "--verbose"], text=True
        )
        filtered_img = json.loads(
            subprocess.check_output(
                [
                    kilnc,
                    "-c",
                    client_cfg,
                    "--json",
                    "list",
                    "--status",
                    "success",
                    "--arch",
                    "x86_64",
                    "--tag",
                    "unmatched-display-tag",
                    "--limit",
                    "5",
                ],
                text=True,
            )
        )
        assert [j["id"] for j in filtered_img["jobs"]] == [int(img_job)], filtered_img

        # By contrast, passing the same value via --label MUST block matching against img-kvm-01.
        unmatched_submit = json.loads(
            subprocess.check_output(
                [
                    kilnc,
                    "-c",
                    client_cfg,
                    "submit",
                    "--json",
                    "--kind",
                    "image",
                    "--arch",
                    "x86_64",
                    "--label",
                    "unmatched-display-tag",
                    "--pkgbuild",
                    str(job_dir),
                    "--file",
                    "image.conf",
                ],
                text=True,
                timeout=15,
            )
        )
        assert unmatched_submit["kind"] == "image" and unmatched_submit["arch"] == "x86_64"
        assert unmatched_submit["name"] is None and unmatched_submit["tags"] == [], unmatched_submit
        unmatched_label_job = str(unmatched_submit["id"])
        time.sleep(1.5)
        unmatched_st = json.loads(
            subprocess.check_output(
                [kilnc, "-c", client_cfg, "--json", "status", unmatched_label_job], text=True
            )
        )
        assert unmatched_st["status"] == "queued" and unmatched_st["worker"] is None, unmatched_st
        subprocess.run([kilnc, "-c", client_cfg, "cancel", unmatched_label_job], check=True)

        arts = {a["name"]: a for a in st["artifacts"]}
        assert arts["arch-cloud.qcow2"]["url"] in img_verbose_txt, img_verbose_txt
        assert "arch-cloud.qcow2" in arts and arts["arch-cloud.qcow2"]["media_type"] == "application/x-qemu-disk"
        assert "arch-live.iso" in arts and arts["arch-live.iso"]["media_type"] == "application/x-iso9660-image"

        # Shareable HMAC download URL works without auth header!
        qcow_bytes = http_req(arts["arch-cloud.qcow2"]["url"], raw=True, expected=200)
        assert hashlib.sha256(qcow_bytes).hexdigest() == arts["arch-cloud.qcow2"]["sha256"]

        # kilnc download verifies SHA-256 for generic image artifacts (default and --json)
        dl_dir = root / "img-downloads"
        subprocess.run(
            [kilnc, "-c", client_cfg, "download", img_job, "--output", str(dl_dir)],
            check=True,
        )
        assert (dl_dir / "arch-cloud.qcow2").read_bytes() == qcow_bytes

        dl_json_dir = root / "img-downloads-json"
        dl_json = json.loads(
            subprocess.check_output(
                [kilnc, "-c", client_cfg, "download", img_job, "--output", str(dl_json_dir), "--json"],
                text=True,
                timeout=15,
            )
        )
        assert dl_json["id"] == int(img_job) and dl_json["output"] == str(dl_json_dir)
        by_name = {f["name"]: f for f in dl_json["artifacts"]}
        assert set(by_name) == {"arch-cloud.qcow2", "arch-live.iso"}
        assert by_name["arch-cloud.qcow2"]["sha256"] == arts["arch-cloud.qcow2"]["sha256"]
        assert Path(by_name["arch-cloud.qcow2"]["path"]).read_bytes() == qcow_bytes

        # Partial download failure with --json writes error to stderr and emits no partial stdout JSON
        conflict_dir = root / "img-downloads-conflict"
        conflict_dir.mkdir()
        (conflict_dir / "arch-live.iso").write_bytes(b"corrupted-existing-file")
        partial_fail = subprocess.run(
            [kilnc, "-c", client_cfg, "download", img_job, "--output", str(conflict_dir), "--json"],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert partial_fail.returncode != 0 and not partial_fail.stdout, partial_fail
        assert "arch-live.iso" in partial_fail.stderr and "different contents" in partial_fail.stderr

        # Submit failing custom job routed to aarch64 remote agent and verify kilnc diagnose
        custom_dir = root / "custom-recipe"
        custom_dir.mkdir()
        fail_script = custom_dir / "fail.sh"
        fail_script.write_text(
            "#!/bin/sh\ncat <<'LOG'\n"
            "==> Starting build()...\n"
            "configure-probe.c:12:4: fatal error: probe-only.h: No such file or directory\n"
            + "-- Trying fallback configuration\n" * 24 +
            "patching file .clang-format\n"
            "CMake Error at CMakeLists.txt:2 (cmake_minimum_required):\n"
            "  Update the VERSION argument <min> value.\n"
            "  Or, add -DCMAKE_POLICY_VERSION_MINIMUM=3.5 to try configuring anyway.\n"
            "==> ERROR: A failure occurred in build().\n"
            "Error: makechrootpkg: exit status: 255\n"
            "LOG\nexit 1\n"
        )
        fail_script.chmod(0o755)
        fail_job = subprocess.check_output(
            [
                kilnc,
                "-c",
                client_cfg,
                "submit",
                "--kind",
                "custom",
                "--name",
                "custom-fail-job",
                "--arch",
                "aarch64",
                "--label",
                "native",
                "--tag",
                "stage=ci",
                "--pkgbuild",
                str(custom_dir),
                "--entrypoint",
                "fail.sh",
            ],
            text=True,
            timeout=15,
        ).strip()
        subprocess.run([kilnc, "-c", client_cfg, "attach", fail_job], check=True)
        bdiag = json.loads(
            subprocess.check_output(
                [kilnc, "-c", client_cfg, "--json", "diagnose", fail_job], text=True
            )
        )
        assert bdiag["status"] == "failed"
        assert bdiag["job"]["name"] == "custom-fail-job" and bdiag["job"]["tags"] == ["stage=ci"], bdiag
        assert bdiag["analysis"]["category"] == "COMPILE_ERROR", bdiag
        assert bdiag["analysis"]["stage"] == "build", bdiag
        assert bdiag["analysis"]["failed_files"] == ["CMakeLists.txt"], bdiag
        assert "CMake configuration failed" in bdiag["analysis"]["summary"]
        assert "-DCMAKE_POLICY_VERSION_MINIMUM=3.5" in bdiag["analysis"]["error_excerpt"]
        assert "probe-only.h" not in bdiag["analysis"]["error_excerpt"]

        # Pause & resume remote worker
        http_req(f"{burl}/api/v1/workers/img-kvm-01/pause", api_key, body={}, expected=200)
        ws = {w["id"]: w for w in http_req(f"{burl}/api/v1/workers", api_key)["workers"]}
        assert ws["img-kvm-01"]["paused"] is True
        http_req(f"{burl}/api/v1/workers/img-kvm-01/resume", api_key, body={}, expected=200)

        # kilnc gc works
        gc_out = json.loads(
            subprocess.check_output([kilnc, "-c", client_cfg, "--json", "gc", "--dry-run"], text=True)
        )
        assert gc_out["dry_run"] is True
        print("Part 3 (distributed pull kilnd agent, multi-kind qcow2/iso, label routing, diagnose, GC, UI) OK")
    finally:
        for proc in (w1, w2, bserver):
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
