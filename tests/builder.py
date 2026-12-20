"""Independent Builder API, CLI, Worker protocol, and Kiln bridge."""
import hashlib
import http.server
import json
import os
from pathlib import Path
import socket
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
                    calls.append((arch, files))
                    frame(out, {"log": "compile started\n"})
                    if b"slow" in files["work/PKGBUILD"]:
                        started.set()
                        assert inp.read(1) == b"\x01"
                        cancelled.set()
                        return frame(out, {"error": "cancel received"})
                    version = "2-1" if b"pkgver=2" in files["work/PKGBUILD"] else "1-1"
                    package = archive(root / (arch + "-package"), "demo", version, arch)
                    frame(out, {"log": "compile finished\n"})
                    frame(out, {"ready": True})
                    contents = package.read_bytes()
                    frame(out, {"path": package.name, "len": len(contents)})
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
    (root / "PKGBUILD").write_text("pkgname=demo\npkgver=1\npkgrel=1\narch=(any)\n")
    (root / "slow").write_text("# slow")
    recipe = root / "recipe" / "packages" / "demo"
    recipe.mkdir(parents=True)
    (recipe / "PKGBUILD").write_text("pkgver=unmodified")
    (recipe / "local.patch").write_text("recipe context")

    def git(*args):
        return subprocess.check_output(["git", "-c", "user.name=Kiln Test",
            "-c", "user.email=kiln@example.invalid", *args], cwd=root / "recipe", text=True).strip()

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
        assert json.loads(cli("health"))["status"] == "ok"
        assert json.loads(cli("-c", client_cfg, "health"))["status"] == "ok"
        assert json.loads(cli("health", "--config", client_cfg))["status"] == "ok"
        home = root / "home"
        home_dir = home / ".config/kiln-builder"
        home_dir.mkdir(parents=True)
        (home_dir / "client.toml").write_text(client_cfg.read_text())
        home_env = dict(os.environ, HOME=str(home))
        home_env.pop("XDG_CONFIG_HOME", None)
        assert json.loads(subprocess.check_output([client, "health"], env=home_env))["status"] == "ok"

        try:
            api(service_address,"/api/v1/jobs")
        except urllib.error.HTTPError as error:
            assert error.code == 401 and json.load(error)["error"]["code"] == "unauthorized"
        else:
            raise AssertionError("unauthenticated access")
        job = cli("submit", "--pkgbuild", "PKGBUILD", "--arch", "aarch64",
                  "--dep", dep, "--dep", f"remote-1-1-any.pkg.tar.xz=http://127.0.0.1:{fileserver.server_port}/{dep.name}",
                  "--source", "demo", "--revision", revision, "--directory", "packages/demo").strip()
        assert "compile finished" in cli("attach", job)
        result = json.loads(cli("status", job))
        assert result["status"] == "success" and result["worker"] == "qemu-static",result
        _, files = calls[0]
        assert files["work/PKGBUILD"] == (root / "PKGBUILD").read_bytes()
        assert files["work/local.patch"] == b"recipe context"
        assert files[f"deps/{dep.name}"] == files["deps/remote-1-1-any.pkg.tar.xz"]
        cli("download", job, "--output", "downloads")
        artifact = result["artifacts"][0]
        assert hashlib.sha256((root / "downloads" / artifact["name"]).read_bytes()).hexdigest() == artifact["sha256"]
        assert (root / "storage/jobs" / job / "build.log").is_file()

        slow = cli("submit", "--pkgbuild", "slow", "--arch", "x86_64").strip()
        assert started.wait(8)
        queued = cli("submit", "--pkgbuild", "PKGBUILD", "--arch", "x86_64").strip()
        assert json.loads(cli("cancel", queued))["status"] == "cancelled"
        assert json.loads(cli("cancel", slow))["status"] in ("cancelling", "cancelled")
        assert cancelled.wait(8)
        await_result(lambda: json.loads(cli("status", slow))["status"] == "cancelled")
        assert len(json.loads(cli("list"))["jobs"]) == 3

        recipes = root / "controller-source" / "demo"
        recipes.mkdir(parents=True)
        (recipes / "PKGBUILD").write_text("pkgname=demo\npkgver=2\npkgrel=1\narch=(any)\n")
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
key_file="{root / 'key'}"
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
        assert json.loads(cli("status",str(service_job)))["status"]=="success"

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
        await_result(lambda: json.loads(cli("status",str(requested["id"])))["status"]=="success")
        p.terminate()
        p.wait(timeout=10)
        p=subprocess.Popen([builder,"serve",server_cfg])
        await_result(lambda: api(service_address,"/api/v1/health",key))
        assert same(payload)["id"]==requested["id"]
        assert json.loads(cli("status",job))["artifacts"]==result["artifacts"]
        assert "compile finished" in cli("attach",job)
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
