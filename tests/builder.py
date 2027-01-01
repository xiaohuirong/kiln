"""Independent Builder API, CLI, Worker protocol, and Kiln bridge."""
import hashlib
import http.server
import json
import os
from pathlib import Path
import signal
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
    stream_ready = threading.Event()
    stream_continue = threading.Event()
    hold_started = threading.Event()
    hold_release = threading.Event()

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
                    if b"pkgname=hold-wait" in files["work/PKGBUILD"]:
                        hold_started.set()
                        hold_release.wait(15)
                        package = archive(root / (arch + "-hold"), "demo", "1-1", arch)
                        package_name, contents = package.name, package.read_bytes()
                    elif b"pkgname=stream-log" in files["work/PKGBUILD"]:
                        batch1 = "".join(f"line-{i:04d}-中文\n" for i in range(1, 251))
                        frame(out, {"log": batch1})
                        stream_ready.set()
                        assert stream_continue.wait(15)
                        for start_line in range(251, 351, 10):
                            chunk = "".join(
                                f"line-{i:04d}-中文\n" for i in range(start_line, start_line + 10)
                            )
                            frame(out, {"log": chunk})
                            time.sleep(0.03)
                        package = archive(root / (arch + "-stream"), "demo", "1-1", arch)
                        package_name, contents = package.name, package.read_bytes()
                    elif b"pkgname=pin-test" in files["work/PKGBUILD"]:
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
        for command in ("submit", "status", "list", "cancel", "logs", "wait", "attach",
                        "download", "workers", "health"):
            help_text = cli(command, "-c", missing, "--help")
            assert f"Usage: kilnc {command}" in help_text
            assert cli("-c", missing, "help", command) == help_text
        assert all(flag in cli("help", "submit") for flag in
                   ("--pkgbuild", "--arch", "--dependency", "--revision", "--timeout", "--name", "--tag", "--wait"))
        assert all(flag in cli("help", "list") for flag in
                   ("--before", "--status", "--arch", "--tag", "--limit"))
        assert all(flag in cli("help", "logs") for flag in ("--tail", "--follow"))
        assert "--timeout" in cli("help", "wait")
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
        dl_json = cli_json("download", job, "--output", "downloads-json")
        assert dl_json["id"] == int(job) and dl_json["output"] == "downloads-json"
        assert len(dl_json["artifacts"]) == 1
        dl_file = dl_json["artifacts"][0]
        assert dl_file["name"] == artifact["name"]
        assert dl_file["size"] == artifact["size"]
        assert dl_file["sha256"] == artifact["sha256"]
        assert Path(root / dl_file["path"]).is_file()
        assert hashlib.sha256((root / dl_file["path"]).read_bytes()).hexdigest() == artifact["sha256"]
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

        # Legacy SQLite table migration (without name/tags columns) works seamlessly (including kilnc wait)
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

            legacy_wait_txt = cli("-c", legacy_cli_cfg, "wait", "1")
            assert legacy_wait_txt.startswith("ID  NAME") and "1   -     success" in legacy_wait_txt or "1  -     success" in legacy_wait_txt, legacy_wait_txt
            legacy_wait_json = cli_json("-c", legacy_cli_cfg, "wait", "1")
            assert legacy_wait_json["ok"] is True and legacy_wait_json["jobs"][0]["name"] is None
        finally:
            legacy_proc.terminate()
            legacy_proc.wait(timeout=10)

        # PR-2: submit --json (with name/tags), non-blocking logs --tail, seamless logs -f, wait, and submit --wait
        submitted_json = cli_json(
            "submit", "--pkgbuild", root, "--arch", "x86_64",
            "--name", "pr2-named", "--tag", "pr2", "--tag", "smoke",
        )
        assert isinstance(submitted_json["id"], int) and submitted_json["id"] > 0
        assert submitted_json["arch"] == "x86_64" and submitted_json["kind"] == "arch-pkg"
        assert submitted_json["status"] == "queued"
        assert submitted_json["name"] == "pr2-named" and submitted_json["tags"] == ["pr2", "smoke"]
        assert submitted_json["url"].endswith(f"/api/v1/jobs/{submitted_json['id']}")

        # Streaming log job: test non-blocking logs --tail while running and seamless logs -f
        stream_dir = root / "stream-log"
        stream_dir.mkdir()
        (stream_dir / "PKGBUILD").write_text("pkgname=stream-log\n")
        stream_job = cli("submit", "--pkgbuild", stream_dir, "--arch", "x86_64").strip()
        assert stream_ready.wait(10)
        await_result(lambda: len(cli("logs", stream_job, "--tail", "5").splitlines()) == 5)

        default_tail = cli("logs", stream_job).splitlines()
        assert len(default_tail) == 200, len(default_tail)
        assert default_tail[0] == "line-0051-中文" and default_tail[-1] == "line-0250-中文"

        small_tail = cli("logs", stream_job, "--tail", "10").splitlines()
        assert small_tail == [f"line-{i:04d}-中文" for i in range(241, 251)]
        assert cli("logs", stream_job, "--tail", "0") == ""

        tail_json = cli_json("logs", stream_job, "--tail", "5")
        assert tail_json["id"] == int(stream_job) and tail_json["status"] == "running"
        assert tail_json["next_offset"] > tail_json["offset"]
        assert tail_json["text"].splitlines() == [f"line-{i:04d}-中文" for i in range(246, 251)]

        bad_logs_json = subprocess.run(
            [client, "logs", stream_job, "-f", "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=10,
        )
        assert bad_logs_json.returncode == 2 and not bad_logs_json.stdout and "--follow" in bad_logs_json.stderr

        try:
            api(service_address, f"/api/v1/jobs/{stream_job}/log?tail=5&offset=0", key)
        except urllib.error.HTTPError as error:
            assert error.code == 400
        else:
            raise AssertionError("tail and offset together should fail with 400")

        follow_proc = subprocess.Popen(
            [client, "logs", stream_job, "--tail", "20", "-f"],
            cwd=root, env=cli_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        follow_zero_proc = subprocess.Popen(
            [client, "logs", stream_job, "--tail", "0", "-f"],
            cwd=root, env=cli_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        time.sleep(0.4)
        stream_continue.set()
        follow_out, follow_err = follow_proc.communicate(timeout=15)
        follow_zero_out, follow_zero_err = follow_zero_proc.communicate(timeout=15)
        assert follow_proc.returncode == 0 and not follow_err, (follow_proc.returncode, follow_err)
        assert follow_zero_proc.returncode == 0 and not follow_zero_err, (follow_zero_proc.returncode, follow_zero_err)
        expected_follow = [f"line-{i:04d}-中文" for i in range(231, 351)] + ["compile finished"]
        assert follow_out.splitlines() == expected_follow, (
            len(follow_out.splitlines()), follow_out.splitlines()[:5], follow_out.splitlines()[-5:]
        )
        expected_zero_follow = [f"line-{i:04d}-中文" for i in range(251, 351)] + ["compile finished"]
        assert follow_zero_out.splitlines() == expected_zero_follow, (
            len(follow_zero_out.splitlines()), follow_zero_out.splitlines()[:5]
        )

        # logs --tail on finished job exits immediately with trailing lines
        assert cli("logs", stream_job, "--tail", "3").splitlines() == [
            "line-0349-中文", "line-0350-中文", "compile finished"
        ]
        assert cli("logs", stream_job, "--tail", "2", "-f").splitlines() == [
            "line-0350-中文", "compile finished"
        ]

        # P1-2 regression: worst-case escape log (>2 MiB of ", 0xFF, \x1b) clamps tail limit to 1 MiB (<8 MiB JSON)
        heavy_log_path = root / "storage/jobs" / str(submitted_json["id"]) / "build.log"
        assert subprocess.run(
            [client, "wait", str(submitted_json["id"])],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        ).returncode == 0
        heavy_chunk = (b'\x1b"\xff\x1b' * 1024) + b"\n"
        heavy_log_path.write_bytes(heavy_chunk * 600)
        heavy_req = urllib.request.Request(
            f"http://{service_address}/api/v1/jobs/{submitted_json['id']}/log?tail=10000&limit=4194304",
            headers={"Authorization": "Bearer " + key},
        )
        with urllib.request.urlopen(heavy_req, timeout=10) as heavy_resp:
            heavy_raw = heavy_resp.read()
        assert len(heavy_raw) < 8 * 1024 * 1024, len(heavy_raw)
        heavy_page = json.loads(heavy_raw)
        assert heavy_page["next_offset"] - heavy_page["offset"] <= 1024 * 1024, heavy_page
        heavy_cli_page = cli_json("logs", str(submitted_json["id"]), "--tail", "10000")
        assert heavy_cli_page["next_offset"] == heavy_page["next_offset"]

        # wait: single success (showing NAME), deduplicated multi-job all success, mixed failure/cancel, timeout, unknown ID
        single_wait = subprocess.run(
            [client, "wait", str(submitted_json["id"])],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert single_wait.returncode == 0 and single_wait.stdout.startswith("ID  NAME")
        assert "pr2-named" in single_wait.stdout and "success" in single_wait.stdout
        assert "compile finished" not in single_wait.stdout

        multi_wait = subprocess.run(
            [client, "wait", str(submitted_json["id"]), stream_job, stream_job, "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert multi_wait.returncode == 0, multi_wait
        multi_data = json.loads(multi_wait.stdout)
        assert multi_data["ok"] is True and multi_data["timed_out"] is False and multi_data["unfinished"] == []
        assert multi_data["summary"]["total"] == 2 and multi_data["summary"]["succeeded"] == 2
        assert multi_data["jobs"][0]["name"] == "pr2-named" and multi_data["jobs"][1]["name"] == "stream-log"

        mixed_wait = subprocess.run(
            [client, "wait", stream_job, mismatch, slow],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert mixed_wait.returncode == 1 and "failed" in mixed_wait.stdout and "cancelled" in mixed_wait.stdout
        assert "ERROR" in mixed_wait.stdout

        mixed_wait_json = subprocess.run(
            [client, "wait", stream_job, mismatch, slow, "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert mixed_wait_json.returncode == 1, mixed_wait_json
        mixed_data = json.loads(mixed_wait_json.stdout)
        assert mixed_data["ok"] is False and mixed_data["timed_out"] is False
        assert mixed_data["summary"] == {
            "total": 3, "succeeded": 1, "failed": 1, "cancelled": 1, "interrupted": 0, "pending": 0
        }

        unknown_wait = subprocess.run(
            [client, "wait", "999999", "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert unknown_wait.returncode == 2 and not unknown_wait.stdout and "999999" in unknown_wait.stderr

        bad_key_cfg = root / "bad-key-client.toml"
        bad_key_cfg.write_text(f'url="http://{service_address}"\nkey="{"0" * 64}"\n')
        unauth_wait = subprocess.run(
            [client, "-c", bad_key_cfg, "wait", stream_job, "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert unauth_wait.returncode == 2 and not unauth_wait.stdout and "401" in unauth_wait.stderr

        # P1-1 regression: invalid and huge --timeout / --wait-timeout values exit 2 with empty stdout (never panic)
        for bad_to in ("0", "9223372036854775807", "18446744073709551615"):
            bad_timeout = subprocess.run(
                [client, "wait", stream_job, "--timeout", bad_to],
                cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
            )
            assert bad_timeout.returncode == 2 and not bad_timeout.stdout and bad_timeout.stderr, (bad_to, bad_timeout)

        bad_submit_wt = subprocess.run(
            [client, "submit", "--pkgbuild", root, "--wait", "--wait-timeout", "9223372036854775807"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert bad_submit_wt.returncode == 2 and not bad_submit_wt.stdout and bad_submit_wt.stderr, bad_submit_wt

        # wait --timeout against an unfinished job returns 124 (text: empty stdout + stderr; --json: full summary JSON + stderr)
        hold_dir = root / "hold-wait"
        hold_dir.mkdir()
        (hold_dir / "PKGBUILD").write_text("pkgname=hold-wait\n")
        hold_job = cli("submit", "--pkgbuild", hold_dir, "--arch", "x86_64").strip()
        assert hold_started.wait(10)
        timed_out = subprocess.run(
            [client, "wait", stream_job, hold_job, "--timeout", "400ms"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert timed_out.returncode == 124 and not timed_out.stdout, timed_out
        assert hold_job in timed_out.stderr and f": {stream_job}" not in timed_out.stderr

        timed_out_json = subprocess.run(
            [client, "wait", stream_job, hold_job, "--timeout", "400ms", "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert timed_out_json.returncode == 124 and hold_job in timed_out_json.stderr, timed_out_json
        to_data = json.loads(timed_out_json.stdout)
        assert to_data["ok"] is False and to_data["timed_out"] is True
        assert to_data["unfinished"] == [int(hold_job)]
        assert to_data["summary"]["total"] == 2 and to_data["summary"]["succeeded"] == 1 and to_data["summary"]["pending"] == 1

        # Ctrl-C (SIGINT) stops local wait without cancelling the remote job
        sigint_proc = subprocess.Popen(
            [client, "wait", hold_job],
            cwd=root, env=cli_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        time.sleep(0.3)
        sigint_proc.send_signal(signal.SIGINT)
        sigint_proc.wait(timeout=10)
        assert sigint_proc.returncode != 0
        assert cli_json("status", hold_job)["status"] == "running"

        hold_release.set()
        assert subprocess.run(
            [client, "wait", hold_job, "--timeout", "10s"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        ).returncode == 0

        # submit --wait and submit --wait --json (success and failure)
        sw_ok = subprocess.run(
            [client, "submit", "--pkgbuild", root, "--arch", "x86_64", "--wait", "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert sw_ok.returncode == 0, sw_ok
        sw_ok_data = json.loads(sw_ok.stdout)
        assert sw_ok_data["status"] == "success" and sw_ok_data["arch"] == "x86_64" and sw_ok_data["artifacts"]
        assert sw_ok_data["url"].endswith(f"/api/v1/jobs/{sw_ok_data['id']}")

        sw_fail = subprocess.run(
            [client, "submit", "--pkgbuild", root / "worker-child-failure", "--arch", "x86_64", "--wait", "--json"],
            cwd=root, env=cli_env, text=True, capture_output=True, timeout=15,
        )
        assert sw_fail.returncode == 1, sw_fail
        sw_fail_data = json.loads(sw_fail.stdout)
        assert sw_fail_data["status"] == "failed"

        print("builder API, CLI, arch routing, uploads and URLs, logs, wait, cancellation, downloads, restart and Kiln bridge OK")
    finally:
        if controller:
            controller.terminate()
            controller.wait(timeout=10)
        p.terminate()
        p.wait(timeout=10)
        fileserver.shutdown()
        for listener in sockets:
            listener.close()
