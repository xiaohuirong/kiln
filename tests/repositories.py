"""Exercise repository routing, timer startup, independent state and batch logs."""
import json
from io import BytesIO
from pathlib import Path
import socket
import subprocess
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

binary = Path("target/debug/kiln").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    for repo in ("nightly", "testing"):
        source = root / repo / "example"
        source.mkdir(parents=True)
        (source / "PKGBUILD").write_text(f"# {repo}\npkgname=example\npkgver=1\npkgrel=1\n")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:%d" % sock.getsockname()[1]
    (root / "config").write_text(f'''listen="{addr}"
default_repository="testing"

[repositories.nightly]
source="nightly"
arch="x86_64"
builder="archive"
interval=60
watch=["example"]

[repositories.nightly.targets.aarch64]
builder="archive"

[repositories.testing]
source="testing"
arch="x86_64"
builder="archive"
''')

    def call(path, token=None, body=None, status=200, raw=False):
        headers = {} if token is None else {"Authorization": "Bearer " + token}
        request = urllib.request.Request("http://" + addr + "/" + path,
                                        None if body is None else json.dumps(body).encode(), headers)
        try:
            response = urllib.request.urlopen(request, timeout=5)
        except urllib.error.HTTPError as error:
            response = error
        assert response.code == status, (path, response.code, status)
        with response:
            return response.read() if raw else json.load(response)

    def key(repo, kind="token"):
        return (root / "state" / repo / kind).read_text().strip()

    def wait(check):
        end = time.monotonic() + 15
        while time.monotonic() < end:
            try:
                result = check()
                if result:
                    return result
            except (FileNotFoundError, urllib.error.URLError):
                pass
            time.sleep(.1)
        raise TimeoutError(check)

    process = subprocess.Popen([binary, "serve", "config"], cwd=root)
    try:
        wait(lambda: call("api/v1/health", key("testing")))
        prefix = "repositories/nightly/"
        testing = "repositories/testing/"
        main = "api/v1/"
        admin = key("nightly")
        reader = key("nightly", "reader-token")
        assert call(main+"health", key("testing"))["repo"] == "testing"
        assert call(prefix+main+"health", admin)["architectures"] == ["x86_64", "aarch64"]
        assert call(prefix+main+"health", key("testing"), status=401)["error"]
        assert b"repositories/testing/" in call(prefix, raw=True)
        assert call(testing+main+"jobs", key("testing"))["jobs"] == []
        assert call(testing+main+"batches", key("testing")) == []

        def published(api):
            return any(job["published"] for job in call(api+"jobs", admin)["jobs"])

        wait(lambda: published(prefix+main))
        wait(lambda: published(prefix+"targets/aarch64/"+main))
        batch = call(prefix+main+"batches/1", reader)
        assert batch["status"] == "finished" and batch["automatic"] and not batch["force"], batch
        assert sorted(batch["report"]["jobs"]) == ["aarch64", "x86_64"]
        assert "recipe=" in call(prefix+main+"batches/1/logs/example", reader)["tail"]
        assert '"batch":1' in call(prefix+main+"logs/manager", reader)["tail"]
        versions = call(prefix+main+"recipe-versions/example", reader)["versions"]
        assert versions[0]["version"] == "1-1" and versions[0]["batch"] == 1, versions
        release = call(prefix+main+"releases/current", reader)
        assert release["packages"]["example"]["job"] == release["current"], release
        assert "example.tar.gz" in call("mirror/nightly/x86_64/")
        content = call("mirror/nightly/x86_64/example.tar.gz", raw=True)
        with tarfile.open(fileobj=BytesIO(content), mode="r:gz") as tar:
            data = tar.extractfile("./PKGBUILD").read()
            assert b"# nightly" in data

        run = call(testing+main+"batches", key("testing"),
                   {"packages": ["example"], "architectures": ["x86_64"], "force": True}, status=202)
        test_job = run["jobs"]["x86_64"]["example"]["id"]
        wait(lambda: call(testing+main+f"jobs/{test_job}", key("testing"))["status"] == "success")
        assert not call(testing+main+f"jobs/{test_job}", key("testing"))["published"]
        assert call(testing+main+"batches/1", key("testing"))["force"]
        assert call(prefix+main+"batches", reader)[0]["automatic"]
        assert call(prefix+main+"batches", reader, {"packages": ["example"]}, status=401)["error"]
        mcp = subprocess.check_output([binary, "mcp", "config", "nightly"], cwd=root, text=True,
            input='{"id":1,"method":"tools/call","params":{"name":"health"}}\n')
        assert json.loads(json.loads(mcp)["result"]["content"][0]["text"])["repo"] == "nightly"
        print("multi-repository isolation, scheduled builds, batch reports, logs and MCP OK")
    finally:
        process.terminate()
        process.wait()
