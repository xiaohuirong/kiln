"""Two architectures in one process, independent queues and shared authentication."""
from pathlib import Path
import socket, tempfile, time, subprocess, json, urllib.request, urllib.error

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        addr="127.0.0.1:%d"%s.getsockname()[1]
    pkg=root/"packages/sample"
    pkg.mkdir(parents=True)
    (pkg/"PKGBUILD").write_text("arch=(any)")
    (root/"config").write_text(f'''listen="{addr}"
source="packages"
arch="x86_64"
builder="archive"
[targets.aarch64]
builder="archive"
''')
    p=subprocess.Popen([Path("target/debug/kiln").resolve(),"serve","config"],cwd=root)
    try:
        def api(path, body=None, reader=False, status=200):
            key=(root/"state"/("reader-token" if reader else "token")).read_text().strip()
            req=urllib.request.Request(f"http://{addr}/"+path, None if body is None else json.dumps(body).encode(),{"Authorization":"Bearer "+key})
            try:
                res=urllib.request.urlopen(req)
            except urllib.error.HTTPError as e:
                res=e
            assert res.code==status,(res.code,path)
            return json.load(res)
        for _ in range(100):
            if (root/"state/token").exists():break
            time.sleep(.05)
        arm="targets/aarch64/api/v1/"
        assert api("api/v1/health")["architectures"]==["x86_64","aarch64"]
        assert api(arm+"jobs",reader=True)["arch"]=="aarch64"
        api(arm+"jobs",{"package":"sample"},reader=True,status=401)
        api("targets/nope/api/v1/jobs",status=404)
        nodes=api("api/v1/nodes",reader=True)
        assert len(nodes)==2 and nodes[0]["sample"]["online"]
        base="api/v1/nodes/aarch64/"
        api(base+"pause",{},reader=True,status=401)
        assert api(base+"pause",{})["paused"]
        assert not api("api/v1/nodes")[0]["paused"]
        api(arm+"jobs",{"package":"sample"},status=202)
        time.sleep(.8)
        assert api(arm+"jobs/1")["status"]=="queued"
        p.terminate()
        p.wait()
        p=subprocess.Popen([Path("target/debug/kiln").resolve(),"serve","config"],cwd=root)
        time.sleep(.7)
        assert api(base+"probe",{})["paused"]
        assert api(arm+"jobs/1")["status"]=="queued"
        assert not api(base+"resume",{})["paused"]
        for _ in range(40):
            if api(arm+"jobs/1")["status"]=="success":break
            time.sleep(.1)
        assert api(arm+"jobs/1")["status"]=="success"
        assert not api("api/v1/jobs")["jobs"]
        assert api(arm+"jobs/1")["name"]=="sample"
        print("architecture routing and isolation OK")
    finally:
        p.terminate()
        p.wait()
