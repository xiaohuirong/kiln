"""Exercise the two demo recipes through the real local Clean Chroot Worker."""
import json
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

binary, source = map(lambda p: Path(p).resolve(), sys.argv[1:])
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    packages = root / "packages"
    packages.mkdir()
    for recipe in source.glob("demo-lilac-*"):
        shutil.copytree(recipe, packages / recipe.name)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{sock.getsockname()[1]}"
    (root / "config").write_text(f"""listen = "{address}"
source = "packages"
builder = "arch"
node = "local"
daemon_worker = true
worker_config = "/etc/kiln/native.toml"
rootfs = "/srv/kiln/rootfs"
mirror_dir = "/www/mirrors/archlinux"
compat = ["demo-lilac-trigger", "demo-lilac-consumer"]
rebuild_dependents = true
check_updates = true
watch = ["demo-lilac-trigger"]
interval = 900
""")
    p = subprocess.Popen([binary, "serve", "config"], cwd=root)
    try:
        key_file = root / "state/token"
        for _ in range(100):
            if key_file.exists():
                break
            time.sleep(.05)
        key = key_file.read_text().strip()

        def api(path):
            req = urllib.request.Request(
                f"http://{address}/api/v1/{path}", headers={"Authorization": f"Bearer {key}"}
            )
            with urllib.request.urlopen(req, timeout=5) as res:
                return json.load(res)

        for _ in range(200):
            jobs = api("jobs")["jobs"]
            if any(j["status"] == "failed" for j in jobs):
                raise AssertionError([(job, api(f"jobs/{job['id']}/log")["tail"][-2500:]) for job in jobs])
            if len(jobs) == 2 and all(j["status"] == "success" for j in jobs):
                break
            time.sleep(1)
        consumer, trigger = jobs
        assert trigger["name"] == "demo-lilac-trigger"
        assert {a["pkgver"] for a in trigger["artifacts"]} == {"2-1"}
        assert consumer["name"] == "demo-lilac-consumer" and consumer["status"] == "success"
        assert any(a["pkgname"] == "demo-lilac-consumer" and a["pkgver"] == "1-2" for a in consumer["artifacts"])
        log = api(f"jobs/{consumer['id']}/log")["tail"]
        assert "-I " in log and "/deps/demo-lilac-marker-2-1-" in log
        assert "/deps/demo-lilac-extra-" not in log
        assert all(not j["published"] for j in jobs)
        print("Scheduled version, Python hook, rebuild trigger and split dependency passed")
    finally:
        p.terminate()
        p.wait()
