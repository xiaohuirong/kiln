"""Offline integration coverage for managed builds, artifact reuse and publication."""
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

binary = Path("target/debug/kiln").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    source = root / "repo/packages"
    for name in ("core", "app", "bad", "downstream", "independent"):
        package = source / name
        package.mkdir(parents=True)
        (package / "PKGBUILD").write_text(f"pkgname={name}\npkgver=1\npkgrel=1\narch=(any)\n")
    (source / "app/lilac.yaml").write_text("repo_depends: [core]\n")
    (source / "downstream/lilac.yaml").write_text("repo_depends: [bad]\n")
    plugin = root / "build-package"
    plugin.write_text("""#!/bin/sh
set -eu
sleep .3
[ "$1" != bad ]
cat PKGBUILD > "$3/$1.bin"
""")
    plugin.chmod(0o700)

    def git(*args):
        subprocess.run(["git", "-c", "user.name=Kiln", "-c", "user.email=test@example.invalid", *args],
                       cwd=root / "repo", check=True, stdout=subprocess.DEVNULL)

    git("init", "-q", "-b", "main")
    git("add", ".")
    git("commit", "-qm", "baseline")

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:%d" % sock.getsockname()[1]
    (root / "config.toml").write_text(f"""listen="{addr}"
source="{source}"
git_url="{root / 'repo'}"
git_path="packages"
build_changes=true
builder="plugin"
plugin="{plugin}"
arch="x86_64"

[worker_pool.first]
workers=1

[worker_pool.second]
workers=1

[targets.aarch64]
builder="archive"
publish="manual"
rebuild_missing=false
""")

    def api(path, body=None):
        token = (root / "state/token").read_text().strip()
        req = urllib.request.Request(f"http://{addr}/{path}",
                                     None if body is None else json.dumps(body).encode(),
                                     {"Authorization": "Bearer " + token})
        with urllib.request.urlopen(req, timeout=10) as r:
            return json.load(r)

    def await_result(check):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            value = check()
            if value:
                return value
            time.sleep(.1)
        raise TimeoutError(check)

    def jobs(prefix=""):
        return api(prefix + "api/v1/jobs")["jobs"]

    def finished(id, prefix=""):
        job = api(prefix + f"api/v1/jobs/{id}")
        return job if job["finished"] else None

    def manual(force, *packages):
        return api("api/v1/batches", {"packages": packages, "architectures": ["x86_64"], "force": force})

    process = subprocess.Popen([binary, "serve", "config.toml"], cwd=root)
    try:
        await_result(lambda: (root / "state/token").is_file())
        api("api/v1/sync", {})
        for name in ("app", "downstream", "independent"):
            with (source / name / "PKGBUILD").open("a") as f:
                f.write("# sync change\n")
        git("commit", "-qam", "new recipes")
        targets = api("api/v1/sync", {})["batch"]["jobs"]
        one = targets["x86_64"]
        amd64 = {name: await_result(lambda: finished(data["id"])) for name, data in one.items()}
        assert amd64["downstream"]["status"] == "skipped" and "bad" in amd64["downstream"]["error"], amd64
        app = amd64["app"]
        assert app["status"] == "success" and amd64["independent"]["status"] == "success", amd64
        await_result(lambda: api(f"api/v1/jobs/{app['id']}")["published"])
        other = await_result(lambda: finished(targets["aarch64"]["app"]["id"], "targets/aarch64/"))
        assert other["status"] == "success" and not other["published"], other
        assert len({job["worker"] for job in jobs() if job["worker"]}) == 2

        same = manual(False, "app")["jobs"]["x86_64"]["app"]
        assert same["unchanged"] and same["id"] == app["id"], same
        forced = manual(True, "app")["jobs"]["x86_64"]["app"]["id"]
        rebuilt = await_result(lambda: finished(forced))
        assert rebuilt["input_sha256"] == app["input_sha256"] and not rebuilt["published"], rebuilt
        assert rebuilt["artifacts"][0]["sha256"] == app["artifacts"][0]["sha256"]
        inputs = api(f"api/v1/jobs/{forced}/inputs")
        assert inputs["input"]["dependencies"][0]["base"] == "core", inputs
        assert "identical" in api(f"api/v1/jobs/{forced}/log")["tail"]
        (root / f"state/jobs/{forced}/out/app.bin").unlink()
        replacement = manual(False, "app")["jobs"]["x86_64"]["app"]
        assert replacement["id"] > forced and not replacement.get("unchanged"), replacement
        assert await_result(lambda: finished(replacement["id"]))["status"] == "success"

        arm_jobs = "targets/aarch64/api/v1/jobs"
        (root / f"state/targets/aarch64/jobs/{other['id']}/out/app.tar.gz").unlink()
        skipped = api(arm_jobs, {"package": "app", "force": False})
        assert skipped["skipped"] == "artifact missing", skipped
        arm_forced = api(arm_jobs, {"package": "app", "force": True})
        assert arm_forced["id"] > other["id"], arm_forced
        assert await_result(lambda: finished(arm_forced["id"], "targets/aarch64/"))["status"] == "success"

        api("api/v1/nodes/x86_64/pause", {})
        first = manual(True, "app")["jobs"]["x86_64"]["app"]["id"]
        second = manual(True, "app")["jobs"]["x86_64"]["app"]["id"]
        assert second > first
        for job in (first, second):
            assert api(f"api/v1/jobs/{job}")["status"] == "queued"
        api("api/v1/nodes/x86_64/resume", {})
        for job in (first, second):
            assert await_result(lambda: finished(job))["status"] == "success"

        try:
            api("api/v1/jobs", {"package": "app", "force": "false"})
        except urllib.error.HTTPError as error:
            assert error.code == 400
            assert json.load(error)["error"] == "force must be a boolean"
        else:
            raise AssertionError("force accepted a non-boolean value")
        print("managed batches, dependency failures, workers, input identity and publication OK")
    finally:
        process.terminate()
        process.wait()
