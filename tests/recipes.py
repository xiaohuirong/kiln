"""End-to-end editor checks with an isolated local Git origin."""
import json
import socket
import subprocess
import tempfile
import time
import urllib.request
import urllib.error
from pathlib import Path

binary = Path("target/debug/kiln").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    origin = root / "origin"
    pkg = origin / "packages" / "sample"
    pkg.mkdir(parents=True)
    (pkg / "PKGBUILD").write_text("pkgname=demo\n")
    (pkg / "lilac.yaml").write_text("update_on: []\n")
    (pkg / "bad.link").symlink_to("/etc/passwd")
    (pkg / "sample.patch").write_text("patch\n")
    (pkg / "blob").write_bytes(b"\0binary")
    def git(*args):
        return subprocess.check_output(["git", "-c", "user.name=T", "-c", "user.email=t@example.invalid", *args], cwd=origin)
    git("init", "-q", "-b", "main")
    git("add", ".")
    git("commit", "-qm", "start")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        addr = "127.0.0.1:%d" % sock.getsockname()[1]
    (root/"c.toml").write_text(f'listen="{addr}"\nsource="{origin}/packages"\nbuilder="archive"\ngit_url="{origin}"\ngit_path="packages"\n')
    def api(path, body=None, status=200, reader=False):
        key = "reader-token" if reader else "token"
        token = (root/"state"/key).read_text().strip()
        req = urllib.request.Request(f"http://{addr}/api/v1/{path}", None if body is None else json.dumps(body).encode(), {"Authorization": "Bearer "+token})
        try:
            res = urllib.request.urlopen(req,timeout=10)
        except urllib.error.HTTPError as e:
            res = e
        data = json.load(res)
        assert res.code == status, (path, res.code, data)
        return data
    def start():
        p = subprocess.Popen([binary, "serve", "c.toml"], cwd=root)
        for _ in range(100):
            try:
                urllib.request.urlopen("http://"+addr+"/",timeout=1).close()
                return p
            except OSError:
                time.sleep(.05)
        raise TimeoutError
    p = start()
    try:
        api("sync",{})
        base = "recipes/sample"
        path = base+"/PKGBUILD"
        assert "bad.link" not in api(base,reader=True)["files"]
        api(base+"/bad.link",status=400)
        api(base+"/blob",status=400)
        api(base+"/..",status=400)
        api(base+"/.git",status=400)
        api(base+"/unknown",status=400)
        (pkg/"bad.link").unlink()
        git("commit","-qam","drop link")
        api("sync",{})
        first = api(path)
        change = {"etag":first["etag"],"text":"pkgname=changed\n"}
        api(path,change,401,reader=True)
        yaml = base+"/lilac.yaml"
        api(yaml,{"etag":api(yaml)["etag"],"text":"update_on: ["},400)
        api(path,{**change,"text":"a"*131073},400)
        draft = api(path,change)
        assert draft["draft"]==change["text"]
        assert "draft" not in api(path,reader=True)
        api(path,change,409)
        assert (pkg/"PKGBUILD").read_text()==first["text"]
        p.terminate()
        p.wait()
        with (root/"c.toml").open("a") as config:
            config.write("build_changes=true\n")
        p = start()
        assert api(path)["draft"]==change["text"]
        job=api(path,{"etag":draft["etag"],"action":"build"})
        jid=str(job["id"])
        assert (root/"state/jobs"/jid/"source/sample/PKGBUILD").read_text()==change["text"]
        for _ in range(60):
            j=api("jobs/"+jid)
            if j["status"]=="success": break
            time.sleep(.1)
        assert j["trial"] and j["status"]=="success"
        api("jobs/"+jid+"/publish",{},400)
        api("jobs/"+jid+"/retry",{},400)
        (pkg/"PKGBUILD").write_text("pkgname=remote\n")
        git("commit","-qam","concurrent change")
        api("sync",{})
        api(path,{"etag":draft["etag"],"text":"overwrite"},409)
        conflict=api(path)
        assert conflict["conflict"] and conflict["draft"]==change["text"]
        api(path,{"action":"build","etag":conflict["etag"]},409)
        assert api(path,{"action":"discard","etag":conflict["etag"]})["draft"] is None
        # An identical successful trial must not suppress a production build.
        for _ in range(80):
            if api("jobs")["jobs"][0]["status"]=="success": break
            time.sleep(.1)
        (pkg/"PKGBUILD").write_text(change["text"])
        git("commit","-qam","merge draft")
        api("sync",{})
        official=api("jobs")["jobs"][0]
        assert not official["trial"] and official["sha256"]==j["sha256"]
        print("recipe editor, conflicts, isolated trial and permissions OK")
    finally:
        p.terminate()
        p.wait()
