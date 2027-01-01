"""Independent Builder API, CLI, Worker protocol, and Kiln bridge."""
import hashlib
import http.server
import json
import os
from pathlib import Path
import socket
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

builder = Path("target/debug/kilnd").resolve()
client = Path("target/debug/kilnc").resolve()
kiln = Path("target/debug/kiln").resolve()
recipes_dir = Path("src/recipes").resolve()
with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)

    def archive(directory, name, version, arch):
        directory.mkdir(parents=True, exist_ok=True)
        (directory / ".PKGINFO").write_text(
            f"pkgname = {name}\npkgver = {version}\narch = {arch}\npkgdesc = fixture\nsize = 5\n")
        (directory / "marker").write_text("hello")
        archive_path = directory / f"{name}-{version}-{arch}.pkg.tar.xz"
        subprocess.run(["bsdtar", "-cJf", archive_path, ".PKGINFO", "marker"], cwd=directory, check=True)
        return archive_path

    dep = archive(root / "deps", "dep", "1-1", "any")

    def frame(out, value):
        raw = json.dumps(value).encode()
        out.write(struct.pack(">I", len(raw)) + raw)
        out.flush()

    def read(inp):
        size = struct.unpack(">I", inp.read(4))[0]
        return json.loads(inp.read(size))

    calls = []
    modes = {}
    cancelled = threading.Event()
    started = threading.Event()

    def daemon(path, arch):
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(path))
        listener.listen()

        def handle(connection):
            try:
                with connection, connection.makefile("rb") as inp, connection.makefile("wb") as out:
                    if read(inp) == "status":
                        return frame(out, {"online": True, "protocol": 1, "arch": arch, "busy": False, "cancel": True})
                    header = read(inp)
                    assert header["arch"] == arch
                    files = {}
                    while (part := read(inp)) is not None:
                        files[part["path"]] = inp.read(part["len"])
                        modes[part["path"]] = part["mode"]
                    calls.append((arch, files))
                    frame(out, {"log": "compile started\n"})
                    if b"pkgname=worker-disconnect" in files["work/PKGBUILD"]:
                        # Close after one frame so the next response frame ends in EOF.
                        return
                    if b"pkgname=worker-child-failure" in files["work/PKGBUILD"]:
                        return frame(out, {"error": "worker failed exit status: 1"})
                    if b"pkgname=worker-malformed-frame" in files["work/PKGBUILD"]:
                        out.write(struct.pack(">I", 1) + b"{")
                        return out.flush()
                    if b"slow" in files["work/PKGBUILD"]:
                        started.set()
                        assert inp.read(1) == b"\x01"
                        cancelled.set()
                        return frame(out, {"error": "cancel received"})
                    if b"pkgname=pin-test" in files["work/PKGBUILD"]:
                        with tempfile.TemporaryDirectory(dir=root) as build_dir:
                            build_dir = Path(build_dir)
                            (build_dir / "PKGBUILD").write_bytes(files["work/PKGBUILD"])
                            subprocess.run(["makepkg", "--nodeps", "--noconfirm", "--nosign",
                                            "--holdver"], cwd=build_dir, check=True)
                            package = next(build_dir.glob("pin-test-*.pkg.tar.*"))
                            package_name, contents = package.name, package.read_bytes()
                    else:
                        version = "2-1" if b"pkgver=2" in files["work/PKGBUILD"] else "1-1"
                        package = archive(root / (arch + "-package"), "demo", version, arch)
                        package_name, contents = package.name, package.read_bytes()
                    frame(out, {"log": "compile finished\n"})
                    frame(out, {"ready": True})
                    frame(out, {"path": package_name, "len": len(contents)})
                    out.write(contents)
                    frame(out, None)
            except (BrokenPipeError, ConnectionResetError):
                pass

        def accept():
            while True:
                try:
                    connection, _ = listener.accept()
                except OSError:
                    return
                threading.Thread(target=handle, args=(connection,), daemon=True).start()

        threading.Thread(target=accept, daemon=True).start()
        return listener

    sockets = [daemon(root / "x86.sock", "x86_64"), daemon(root / "arm.sock", "aarch64")]

    class Dependencies(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            assert self.path == "/" + dep.name
            self.send_response(200)
            self.end_headers()
            self.wfile.write(dep.read_bytes())

        def log_message(self, *args):
            pass

    fileserver = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Dependencies)
    threading.Thread(target=fileserver.serve_forever, daemon=True).start()

    def address():
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            return "127.0.0.1:%d" % sock.getsockname()[1]

    service_address = address()
    (root / "PKGBUILD").write_text(
        "pkgname=demo\npkgver=1\npkgrel=1\narch=(any)\n"
        "_patch=client.patch\nsource=(\"$_patch\" 'https://example.invalid/src.tar.gz')\n"
        "source_aarch64=('arm.patch')\nsource_x86_64=('x86.patch')\ninstall=demo.install\n")
    for name in ("client.patch", "arm.patch", "x86.patch", "demo.install"):
        (root / name).touch()
    extra = root / "extras" / "script"
    extra.parent.mkdir()
    extra.write_text("#!/usr/bin/bash\n")
    extra.chmod(0o755)
    (root / "private-file").write_text("outside the source list")
    (root / "slow").write_text("# slow")
    recipe = root / "recipe" / "packages" / "demo"
    recipe.mkdir(parents=True)
    (recipe / "PKGBUILD").write_text("pkgver=unmodified")
    (recipe / "local.patch").write_text("recipe context")

    def git(*args, cwd=root / "recipe"):
        return subprocess.check_output(["git", "-c", "user.name=Kiln Test",
            "-c", "user.email=kiln@example.invalid", *args], cwd=cwd, text=True).strip()

    git("init", "-q", "-b", "main")
    git("add", ".")
    git("commit", "-qm", "recipe context")
    revision = git("rev-parse", "HEAD")
    server_cfg = root / "server.toml"
    server_cfg.write_text(f'''listen="{service_address}"
storage="{root / 'storage'}"
key_file="{root / 'key'}"

[recipe_sources]
demo="{root / 'recipe'}"

[workers.native]
arch="x86_64"
socket="{root / 'x86.sock'}"

[workers.qemu-static]
arch="aarch64"
socket="{root / 'arm.sock'}"
''')
    client_cfg = root / "client.toml"
    client_cfg.write_text(f'''url="http://{service_address}"
key_file="{root / 'key'}"
''')
    subprocess.run([builder, "keygen", root / "key"], check=True)
    key = (root / "key").read_text().strip()
    p = subprocess.Popen([builder, "serve", "-c", server_cfg])
    controller = None

    config_home = root / "config-home"
    client_dir = config_home / "kiln-builder"
    client_dir.mkdir(parents=True)
    (client_dir / "client.toml").write_text(
        f'url="http://{service_address}"\nkey_file="../../key"\n')
    cli_env = dict(os.environ, XDG_CONFIG_HOME=str(config_home))

    def cli(*args):
        return subprocess.check_output(
            [client, *args], cwd=root, env=cli_env, text=True, timeout=15)

    def cli_json(*args):
        return json.loads(cli("--json", *args))

    def cli_error(*args):
        result = subprocess.run([client, *args], cwd=root, env=cli_env,
                                text=True, capture_output=True, timeout=15)
        assert result.returncode != 0 and not result.stdout, result
        return result.stderr

    def api(address, path, token=None, body=None, headers=None):
        headers = dict(headers or {})
        if token is not None:
            headers["Authorization"] = "Bearer " + token
        request=urllib.request.Request("http://"+address+path,
            None if body is None else json.dumps(body).encode(),
            headers)
        with urllib.request.urlopen(request, timeout=5) as response:
            return json.load(response)

    def await_result(callback, wait=15):
        end = time.monotonic() + wait
        while time.monotonic() < end:
            try:
                value = callback()
                if value:
                    return value
            except (urllib.error.URLError, FileNotFoundError):
                pass
            time.sleep(.1)
        raise TimeoutError(callback)

    try:
        await_result(lambda: api(service_address,"/api/v1/health",key))
        missing = root / "missing.toml"
        overview = cli("-c", missing, "--help")
        assert "Commands:" in overview and "Examples:" in overview
        assert "key_file" in overview and "inline string" in overview
        assert cli("-c", missing, "help") == overview
        assert cli("-c", missing) == overview
        for command in ("submit", "status", "list", "cancel", "attach",
                        "download", "workers", "health"):
            help_text = cli(command, "-c", missing, "--help")
            assert f"Usage: kilnc {command}" in help_text
            assert cli("-c", missing, "help", command) == help_text
        assert all(flag in cli("help", "submit") for flag in
                   ("--pkgbuild", "--arch", "--dependency", "--revision", "--timeout", "--name", "--tag"))
        assert all(flag in cli("help", "list") for flag in
                   ("--before", "--status", "--arch", "--tag", "--limit"))
        assert "reading config" in cli_error("-c", missing, "submit")
        assert "invalid value" in cli_error("-c", missing, "status", "0")
        assert "unrecognized subcommand" in cli_error("-c", missing, "stat")
        assert cli("--version").startswith("kilnc ")

        assert cli("health").splitlines()[0].split() == ["STATUS", "API", "VERSION"]
        assert cli_json("health")["status"] == "ok"
        assert cli_json("-c", client_cfg, "health")["status"] == "ok"
        assert json.loads(cli("health", "--config", client_cfg, "--json"))["status"] == "ok"
        assert cli("list") == "No jobs.\n"
        workers = cli("workers")
        assert workers.startswith("WORKER") and all(w in workers for w in ("native", "qemu-static"))

        inline_cfg = root / "inline.toml"
        inline = f'url="http://{service_address}"\nkey="{key}"\n'
        inline_cfg.write_text(inline)
        assert cli_json("-c", inline_cfg, "health")["status"] == "ok"
        inline_cfg.write_text(inline + f'key_file="{root / "key"}"\n')
        assert "specify only one of key or key_file" in cli_error("-c", inline_cfg, "health")
        inline_cfg.write_text(inline.rstrip().removesuffix('"'))
        error = cli_error("-c", inline_cfg, "health")
        assert "invalid TOML" in error and key not in error
        inline_cfg.write_text(f'url="http://{service_address}"\nkey=123\n')
        assert "key must be a string" in cli_error("-c", inline_cfg, "health")
        home = root / "home"
        home_dir = home / ".config/kiln-builder"
        home_dir.mkdir(parents=True)
        (home_dir / "client.toml").write_text(client_cfg.read_text())
        home_env = dict(os.environ, HOME=str(home))
        home_env.pop("XDG_CONFIG_HOME", None)
        assert json.loads(subprocess.check_output(
            [client, "health", "--json"], env=home_env))["status"] == "ok"

        try:
            api(service_address,"/api/v1/jobs")
        except urllib.error.HTTPError as error:
            assert error.code == 401 and json.load(error)["error"]["code"] == "unauthorized"
        else:
            raise AssertionError("unauthenticated access")
        assert "reading recipe input" in cli_error("submit", "--arch", "aarch64",
                                                   "--file", "missing.patch")
        assert "invalid recipe input path" in cli_error("submit", "--arch", "aarch64",
                                                       "--file", "../private-file")
        job = cli("submit", "--arch", "aarch64", "--file", "extras/script",
                  "--dep", dep, "--dep", f"remote-1-1-any.pkg.tar.xz=http://127.0.0.1:{fileserver.server_port}/{dep.name}",
                  "--source", "demo", "--revision", revision, "--directory", "packages/demo").strip()
        assert "compile finished" in cli("attach", job)
        result = cli_json("status", job)
        assert result["status"] == "success" and result["worker"] == "qemu-static",result
        assert result["name"] == "demo" and result["tags"] == [], result
        _, files = calls[0]
        assert files["work/PKGBUILD"] == (root / "PKGBUILD").read_bytes()
        assert files["work/local.patch"] == b"recipe context"
        assert files["work/client.patch"] == files["work/arm.patch"] == files["work/demo.install"] == b""
        assert files["work/extras/script"] == extra.read_bytes() and modes["work/extras/script"] & 0o111
        assert "work/x86.patch" not in files and "work/private-file" not in files
        assert files[f"deps/{dep.name}"] == files["deps/remote-1-1-any.pkg.tar.xz"]
        cli("download", job, "--output", "downloads")
        artifact = result["artifacts"][0]
        details = cli("status", job)
        assert details.startswith("FIELD") and artifact["name"] in details
        assert "Name" in details and "demo" in details and "Tags" in details
        assert "Hidden (use --verbose)" in details and "token=" not in details
        assert artifact["url"] in cli("status", job, "--verbose")
        assert cli_json("status", job, "--verbose") == result
        assert hashlib.sha256((root / "downloads" / artifact["name"]).read_bytes()).hexdigest() == artifact["sha256"]
        url = artifact["url"]
        with urllib.request.urlopen(url, timeout=5) as response:
            assert response.headers["Content-Disposition"] == f'attachment; filename="{artifact["name"]}"'
            assert response.headers["Referrer-Policy"] == "no-referrer"
            assert hashlib.sha256(response.read()).hexdigest() == artifact["sha256"]
        with urllib.request.urlopen(urllib.request.Request(url, method="HEAD"), timeout=5) as response:
            assert int(response.headers["Content-Length"]) == artifact["size"] and not response.read()

        def inaccessible(url, code):
            try:
                urllib.request.urlopen(url, timeout=5).close()
            except urllib.error.HTTPError as error:
                assert error.code == code
            else:
                raise AssertionError("resource was accessible without the required credential")

        path, token_query = url.split("?", 1)
        inaccessible(path, 404)
        inaccessible(url[:-1] + ("0" if url[-1] != "0" else "1"), 404)
        inaccessible(f"http://{service_address}/api/v1/jobs/{job}/artifacts/{artifact['name']}", 401)
        inaccessible(f"http://{service_address}/api/v1/jobs/{job}/log?{token_query}", 401)
        assert (root / "storage/jobs" / job / "build.log").is_file()

        slow = cli("submit", "--pkgbuild", "slow", "--arch", "x86_64",
                   "--tag", "slow-run", "--tag", "ci", "--tag", "slow-run").strip()
        assert started.wait(8)
        running_json = cli_json("status", slow)
        assert running_json["status"] == "running", running_json
        assert running_json["name"] == root.name and running_json["tags"] == ["slow-run", "ci"], running_json
        running_table = cli("status", slow)
        assert root.name in running_table and "slow-run, ci" in running_table, running_table
        running_list = cli("list", "--status", "running", "--tag", "slow-run")
        assert root.name in running_list and "slow-run, ci" in running_list, running_list
        queued = cli("submit", "--pkgbuild", root, "--arch", "x86_64").strip()
        cancellation = cli("cancel", queued)
        assert cancellation.startswith("FIELD") and "cancelled" in cancellation
        assert cli_json("cancel", slow)["status"] in ("cancelling", "cancelled")
        assert cancelled.wait(8)
        await_result(lambda: cli_json("status", slow)["status"] == "cancelled")
        listing = cli("list")
        assert listing.startswith("ID") and "DURATION" in listing and "cancelled" in listing
        assert len(cli_json("list")["jobs"]) == 3
        assert len(cli_json("list", "--before", queued)["jobs"]) == 2

        recipes = root / "controller-source" / "demo"
        recipes.mkdir(parents=True)
        (recipes / "PKGBUILD").write_text(
            "pkgname=demo\npkgver=2\npkgrel=1\narch=(any)\nsource=(hook.patch)\n")
        (recipes / "hook.patch").write_bytes(b"updated recipe input")
        controller_address = address()
        controller_cfg = root / "kiln.toml"
        controller_cfg.write_text(f'''name="bridge"
source="{recipes.parent}"
state="{root / 'kiln-state'}"
listen="{controller_address}"
arch="aarch64"
builder="arch"

[builder_service]
url="http://{service_address}"
key="{key}"
''')
        controller = subprocess.Popen([kiln, "serve", controller_cfg])
        token=lambda: (root / "kiln-state/token").read_text().strip()
        await_result(lambda: api(controller_address,"/api/v1/health",token()))
        queued=api(controller_address,"/api/v1/jobs",token(),{"package":"demo","force":True})
        route=f"/api/v1/jobs/{queued['id']}"
        def finished():
            response=api(controller_address,route,token())
            return response if response["finished"] else None
        job_info=await_result(finished)
        assert job_info["status"]=="success",job_info
        assert job_info["artifacts"][0]["pkgver"]=="2-1"
        service_job=job_info["builder_jobs"]["demo"]
        bridge_status = cli_json("status",str(service_job))
        assert bridge_status["status"]=="success" and bridge_status["name"]=="demo", bridge_status
        assert calls[-1][1]["work/hook.patch"] == b"updated recipe input"
        other_path = cli_json("status", str(service_job))["artifacts"][0]["url"].split("?", 1)[0]
        inaccessible(f"{other_path}?{token_query}", 404)

        payload={"arch":"x86_64","pkgbuild":hashlib.sha256((root/"PKGBUILD").read_bytes()).hexdigest()}
        headers={"Idempotency-Key":"fixture"}
        same=lambda input:api(service_address,"/api/v1/jobs",key,input,headers)
        requested=same(payload)
        assert same(payload)["id"]==requested["id"]
        try:
            same({**payload,"arch":"aarch64"})
        except urllib.error.HTTPError as error:
            assert error.code==409 and json.load(error)["error"]["code"]=="idempotency_conflict"
        else:
            raise AssertionError("different requests shared an idempotency key")
        await_result(lambda: cli_json("status",str(requested["id"]))["status"]=="success")
        p.terminate()
        p.wait(timeout=10)
        server_cfg.write_text(server_cfg.read_text().replace(
            f'key_file="{root / "key"}"', f'key="{key}"'))
        p=subprocess.Popen([builder,"serve",server_cfg])
        await_result(lambda: api(service_address,"/api/v1/health",key))
        assert same(payload)["id"]==requested["id"]
        assert cli_json("status",job)["artifacts"]==result["artifacts"]
        assert "compile finished" in cli("attach",job)

        upstream = root / "upstream"
        upstream.mkdir()
        git("init", "-qb", "main", cwd=upstream)
        (upstream / "value").write_text("old commit\n")
        git("add", "value", cwd=upstream)
        git("commit", "-qm", "old", cwd=upstream)
        old = git("rev-parse", "HEAD", cwd=upstream)
        pkg = root / "pin-test"
        pkg.mkdir()
        (pkg / "PKGBUILD").write_text(f"""pkgname=pin-test
pkgver=0
pkgrel=1
arch=(any)
license=(MIT)
source=('upstream::git+{upstream.as_uri()}#branch=main')
sha256sums=(SKIP)
pkgver() {{ git -C upstream rev-list --count HEAD; }}
package() {{ install -Dm644 upstream/value "$pkgdir/usr/share/pin-test/value"; }}
""")
        env = dict(os.environ, KILN_RECIPE='{"name":"pin-test","yaml":{}}',
                   KILN_STAGE="prepare_update", KILN_PKGBUILD_INFO=(recipes_dir / "pkgbuild-info.sh").read_text(),
                   KILN_PIN_GIT=(recipes_dir / "pin-git.sh").read_text())
        subprocess.run(["python", "-I", recipes_dir / "compat.py"], cwd=pkg, env=env, check=True)
        pins = json.loads((pkg / ".kiln-git-sources.json").read_text())
        expected = (pkg / ".kiln-prepared-version").read_text()
        assert pins[0]["commit"] == old and pins[0]["ref"] == "refs/heads/main"
        assert expected == "1-1" and "#branch=main" in (pkg / "PKGBUILD").read_text()

        (upstream / "value").write_text("new commit\n")
        git("commit", "-qam", "new", cwd=upstream)
        with urllib.request.urlopen(urllib.request.Request(
            f"http://{service_address}/api/v1/blobs", (pkg / "PKGBUILD").read_bytes(),
            {"Authorization": f"Bearer {key}", "Content-Type": "application/octet-stream"}),
            timeout=5,
        ) as response:
            pin_blob = json.load(response)["sha256"]
        pin_input = {"arch": "x86_64", "pkgbuild": pin_blob, "git_sources": pins,
                     "expected_version": expected}
        pinned = str(api(service_address, "/api/v1/jobs", key, pin_input)["id"])
        assert old in cli("attach", pinned)
        outcome = cli_json("status", pinned)
        assert outcome["status"] == "success" and outcome["artifacts"][0]["pkgver"] == expected, outcome
        cli("download", pinned, "--output", "pinned")
        with (root / "pinned" / outcome["artifacts"][0]["name"]).open("rb") as package:
            assert subprocess.check_output(
                ["bsdtar", "-xOf", "-", "usr/share/pin-test/value"], stdin=package
            ) == b"old commit\n"

        floating = cli("submit", "--pkgbuild", pkg / "PKGBUILD").strip()
        cli("attach", floating)
        outcome = cli_json("status", floating)
        assert outcome["arch"] == os.uname().machine and outcome["artifacts"][0]["pkgver"] == "2-1"
        mismatch = str(api(service_address, "/api/v1/jobs", key,
                           dict(pin_input, expected_version="2-1"))["id"])
        cli("attach", mismatch)
        outcome = cli_json("status", mismatch)
        assert outcome["status"] == "failed" and not outcome["artifacts"]
        assert "expected package version 2-1, built 1-1" in outcome["error"]
        failed_worker_ids = []
        for idx, (name, category, cause) in enumerate((
            ("worker-disconnect", "TRANSPORT_ERROR", "failed to fill whole buffer"),
            ("worker-child-failure", "COMPILE_ERROR", "worker failed exit status: 1"),
            ("worker-malformed-frame", "COMPILE_ERROR", "EOF while parsing an object"),
        )):
            worker_fixture = root / name
            worker_fixture.mkdir()
            (worker_fixture / "PKGBUILD").write_text(f"pkgname={name}\n")
            extra_tags = ["--tag", "fail-check"] + (["--tag", "batch-a"] if idx < 2 else [])
            worker_job = cli("submit", "--pkgbuild", worker_fixture, "--arch", "x86_64", *extra_tags).strip()
            failed_worker_ids.append(int(worker_job))
            cli("attach", worker_job)
            diagnosis = cli_json("diagnose", worker_job)
            assert diagnosis["status"] == "failed" and cause in diagnosis["job"]["error"], diagnosis
            assert diagnosis["job"]["name"] == name and "fail-check" in diagnosis["job"]["tags"], diagnosis
            assert diagnosis["analysis"]["category"] == category, diagnosis
            assert ("read Worker socket frame" in diagnosis["job"]["error"]) == (category == "TRANSPORT_ERROR"), diagnosis
            if category == "TRANSPORT_ERROR":
                assert cause in diagnosis["analysis"]["error_excerpt"], diagnosis
            failed_status_table = cli("status", worker_job)
            assert name in failed_status_table and "fail-check" in failed_status_table, failed_status_table

        # Split package auto-naming (pkgbase > first pkgname > directory fallback) & --name/--tag override
        split_base_dir = root / "split-base-dir"
        split_base_dir.mkdir()
        (split_base_dir / "PKGBUILD").write_text("pkgbase=split-base\npkgname=(split-a split-b)\npkgver=1\npkgrel=1\narch=(any)\n")
        split_base_job = cli("submit", "--pkgbuild", split_base_dir, "--arch", "x86_64").strip()
        cli("attach", split_base_job)
        sb = cli_json("status", split_base_job)
        assert sb["status"] == "success" and sb["name"] == "split-base" and sb["tags"] == [], sb

        split_nobase_dir = root / "split-nobase-dir"
        split_nobase_dir.mkdir()
        (split_nobase_dir / "PKGBUILD").write_text("pkgname=(first-sub second-sub)\npkgver=1\npkgrel=1\narch=(any)\n")
        split_nobase_job = cli("submit", "--pkgbuild", split_nobase_dir, "--arch", "x86_64").strip()
        cli("attach", split_nobase_job)
        sn = cli_json("status", split_nobase_job)
        assert sn["status"] == "success" and sn["name"] == "first-sub", sn

        fallback_local_dir = root / "fallback-local"
        fallback_local_dir.mkdir()
        (fallback_local_dir / "PKGBUILD").write_text("# comment only without pkgname\n")
        fallback_local_job = cli("submit", "--pkgbuild", fallback_local_dir, "--arch", "x86_64").strip()
        cli("attach", fallback_local_job)
        fl = cli_json("status", fallback_local_job)
        assert fl["status"] == "success" and fl["name"] == "fallback-local", fl

        fallback_remote_job = cli(
            "submit", "--pkgbuild", fallback_local_dir / "PKGBUILD", "--arch", "aarch64",
            "--source", "demo", "--revision", revision, "--directory", "packages/demo",
        ).strip()
        cli("attach", fallback_remote_job)
        fr = cli_json("status", fallback_remote_job)
        assert fr["status"] == "success" and fr["name"] == "demo", fr

        override_job = cli(
            "submit", "--pkgbuild", split_base_dir, "--arch", "x86_64",
            "--name", "  custom-override  ",
            "--tag", "env=prod", "--tag", "tier:alpha", "--tag", "env=prod",
        ).strip()
        cli("attach", override_job)
        ov = cli_json("status", override_job)
        assert ov["status"] == "success" and ov["name"] == "custom-override", ov
        assert ov["tags"] == ["env=prod", "tier:alpha"], ov
        eq_filtered = cli_json("list", "--tag", "env=prod", "--tag", "tier:alpha")
        assert [j["id"] for j in eq_filtered["jobs"]] == [int(override_job)], eq_filtered

        # Validation rejects bad names, tags, status, and out-of-range limits
        assert "invalid job name" in cli_error("submit", "--pkgbuild", split_base_dir, "--name", "   ")
        assert "invalid job name" in cli_error("submit", "--pkgbuild", split_base_dir, "--name", "bad\nname")
        assert "invalid tag" in cli_error("submit", "--pkgbuild", split_base_dir, "--tag", "bad tag")
        assert "invalid tag" in cli_error("submit", "--pkgbuild", split_base_dir, "--tag", "team/core")
        assert "invalid tag" in cli_error("submit", "--pkgbuild", split_base_dir, "--tag", "a,b")
        assert "invalid value" in cli_error("list", "--status", "FAILED")
        assert "invalid value" in cli_error("list", "--limit", "0")
        assert "invalid value" in cli_error("list", "--limit", "101")
        for bad_spec in (
            {**payload, "name": "   "},
            {**payload, "name": "a" * 129},
            {**payload, "name": "bad\x1bname"},
            {**payload, "tags": ["bad tag"]},
            {**payload, "tags": ["team/core"]},
            {**payload, "tags": ["t" + str(i) for i in range(33)]},
        ):
            try:
                api(service_address, "/api/v1/jobs", key, bad_spec)
            except urllib.error.HTTPError as err:
                assert err.code == 400, (bad_spec, err.code)
            else:
                raise AssertionError(f"accepted invalid spec: {bad_spec}")

        # Filtered list & cursor pagination (status + arch + tag + limit + before)
        page1_table = cli("list", "--status", "failed", "--arch", "x86_64", "--tag", "fail-check", "--limit", "2")
        page1 = cli_json("list", "--status", "failed", "--arch", "x86_64", "--tag", "fail-check", "--limit", "2")
        assert len(page1["jobs"]) == 2 and page1["next_before"] == page1["jobs"][-1]["id"], page1
        assert f"Next page: kilnc list --status failed --arch x86_64 --tag fail-check --limit 2 --before {page1['next_before']}" in page1_table, page1_table
        page2 = cli_json(
            "list", "--status", "failed", "--arch", "x86_64", "--tag", "fail-check",
            "--limit", "2", "--before", str(page1["next_before"]),
        )
        assert len(page2["jobs"]) == 1 and page2["next_before"] is None, page2
        collected_ids = [j["id"] for j in page1["jobs"]] + [j["id"] for j in page2["jobs"]]
        assert collected_ids == sorted(failed_worker_ids, reverse=True), (collected_ids, failed_worker_ids)
        multi_tag_list = cli_json("list", "--status", "failed", "--arch", "x86_64", "--tag", "fail-check", "--tag", "batch-a")
        assert [j["id"] for j in multi_tag_list["jobs"]] == sorted(failed_worker_ids[:2], reverse=True), multi_tag_list
        for bad_status in ("bogus", "FAILED"):
            try:
                api(service_address, f"/api/v1/jobs?status={bad_status}", key)
            except urllib.error.HTTPError as err:
                assert err.code == 400, (bad_status, err.code)
            else:
                raise AssertionError(f"accepted invalid status filter: {bad_status}")

        # Legacy SQLite table migration (without name/tags columns) works seamlessly
        legacy_storage = root / "legacy-storage"
        legacy_storage.mkdir()
        legacy_db = legacy_storage / "builder.db"
        with sqlite3.connect(legacy_db) as conn:
            conn.executescript("""
                create table builder_jobs (
                    id integer primary key autoincrement, arch text not null, profile text not null, spec text not null,
                    status text not null default 'queued', created integer not null default(unixepoch()),
                    started integer, finished integer, worker text, error text, artifacts text not null default '[]'
                );
                insert into builder_jobs(arch, profile, spec, status, worker)
                values('x86_64', 'extra-x86_64', '{}', 'success', 'legacy-worker');
            """)
        legacy_addr = address()
        legacy_srv_cfg = root / "legacy-server.toml"
        legacy_srv_cfg.write_text(f'''listen="{legacy_addr}"
storage="{legacy_storage}"
key="{key}"
allow_remote_workers=true
''')
        legacy_cli_cfg = root / "legacy-client.toml"
        legacy_cli_cfg.write_text(f'url="http://{legacy_addr}"\nkey="{key}"\n')
        legacy_proc = subprocess.Popen([builder, "serve", "-c", legacy_srv_cfg])
        try:
            await_result(lambda: api(legacy_addr, "/api/v1/health", key))
            legacy_job = cli_json("-c", legacy_cli_cfg, "status", "1")
            assert legacy_job["name"] is None and legacy_job["tags"] == [], legacy_job
            legacy_status_txt = cli("-c", legacy_cli_cfg, "status", "1")
            assert any(line.startswith("Name") and line.endswith("  -") for line in legacy_status_txt.splitlines()), legacy_status_txt
            assert any(line.startswith("Tags") and line.endswith("  -") for line in legacy_status_txt.splitlines()), legacy_status_txt
            legacy_list_txt = cli("-c", legacy_cli_cfg, "list")
            legacy_row = next(line for line in legacy_list_txt.splitlines() if line.startswith("1 "))
            assert "1   -" in legacy_row or "1  -" in legacy_row, legacy_row
            assert "legacy-worker  -" in legacy_row, legacy_row
            assert cli_json("-c", legacy_cli_cfg, "list", "--tag", "release")["jobs"] == []
        finally:
            legacy_proc.terminate()
            legacy_proc.wait(timeout=10)
        print("builder API, CLI, arch routing, uploads and URLs, logs, cancellation, downloads, restart and Kiln bridge OK")
    finally:
        if controller:
            controller.terminate()
            controller.wait(timeout=10)
        p.terminate()
        p.wait(timeout=10)
        fileserver.shutdown()
        for listener in sockets:
            listener.close()
