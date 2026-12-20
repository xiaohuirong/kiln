"""Uses isolated state, loopback and a disposable signing key. Run after cargo build."""
from pathlib import Path
from tempfile import TemporaryDirectory
import os, subprocess, json, socket, time, urllib.request, urllib.error, hashlib, sqlite3

binary = Path("target/debug/kiln").resolve()
with TemporaryDirectory() as tmp:
    root = Path(tmp)
    os.environ["GNUPGHOME"] = tmp
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:%d" % sock.getsockname()[1]
    cfg = root / "config.toml"
    src = root / "packages"
    for name in ["app", "lib", "cycle", "hooks"]:
        (src/name).mkdir(parents=True)
        (src/name/"PKGBUILD").write_text("pkgname="+name)
    (src/"app/lilac.yaml").write_text("repo_makedepends: [{lib: sub-lib}]\nupdate_on: [{source: manual, manual: 17}]")
    (src/"lib/lilac.yaml").write_text("update_on: [{source: cmd, cmd: false}]")
    (src/"cycle/lilac.yaml").write_text("repo_depends: [cycle]")
    (src/"hooks/lilac.py").write_text("raise RuntimeError()")
    def api(path, body=None, expected=200, raw=False, key="token"):
        headers = {} if raw else {"Authorization":"Bearer "+(root/"state"/key).read_text().strip()}
        request = urllib.request.Request("http://"+addr+path, None if body is None else json.dumps(body).encode(),headers)
        try:
            res = urllib.request.urlopen(request,timeout=15)
        except urllib.error.HTTPError as err:
            res = err
        data = res.read()
        assert res.code == expected, (path, res.code, data)
        return data if raw else json.loads(data)
    def start():
        global proc
        proc = subprocess.Popen([binary,"serve",cfg],cwd=root)
        for _ in range(80):
            assert proc.poll() is None
            try:
                assert b"Kiln" in api("/",raw=True)
                return
            except urllib.error.URLError:
                time.sleep(.05)
        raise TimeoutError()
    jobs = "/api/v1/jobs"
    def wait(i, expected="success"):
        for _ in range(100):
            j = api(jobs+"/"+str(i))
            if j["status"] not in ("queued","running"):
                assert j["status"]==expected, (j,api(jobs+f"/{i}/log"))
                return j
            time.sleep(.1)
        raise TimeoutError()
    for mode in ("archive","plugin"):
        plugin = root/"fixture"
        plugin.write_text("""#!/bin/sh
set -eu
export SOURCE_DATE_EPOCH=1
touch -d @1 PKGBUILD
printf "pkgname = kiln-%s\\npkgver = 1-1\\narch = any\\npkgdesc = test\\nsize = 8\\n" "$1" > .PKGINFO
touch -d @1 .PKGINFO
bsdtar --format=ustar --zstd -cf "$3/kiln-$1-1-1-any.pkg.tar.zst" .PKGINFO PKGBUILD
""")
        plugin.chmod(0o700)
        if mode=="plugin":
            subprocess.run(["gpg","--batch","--passphrase","","--quick-generate-key","test@kiln.invalid","ed25519","sign","1d"],check=True)
        (root/"history.jsonl").write_text("".join(json.dumps({"id":x,"pkgbase":"legacy" if x%2 else "mono","result":"failed"})+"\n" for x in range(1,107)))
        cfg.write_text(f'''listen="{addr}"
source="packages"
name="test"
history="history.jsonl"
builder="{mode}"
state="state-{mode}"
plugin="{plugin}"
format="arch"
signing_key="test@kiln.invalid"
''')
        link=root/"state"
        if link.is_symlink(): link.unlink()
        link.symlink_to("state-"+mode)
        start()
        try:
            api(jobs,expected=401,raw=True)
            assert api("/api/v1/health",key="reader-token")["role"]=="reader"
            assert api("/api/v1/health")["role"]=="admin"
            page=api("/api/v1/history/0",key="reader-token")
            assert page["count"]==106 and len(page["rows"])==100
            assert page["next"]==7 and api("/api/v1/history/7")["next"] is None
            assert len(api("/api/v1/history/7")["rows"])==6
            assert api("/api/v1/history/0/legacy")["count"]==53
            assert api("/api/v1/check/app",{})["versions"]==["17"]
            api("/api/v1/check/lib",{},400)
            api("/api/v1/check/app",{},401,key="reader-token")
            assert api("/api/v1/plans/app",key="reader-token")["order"]==["lib","app"]
            api(jobs,{"package":"app"},401,key="reader-token")
            for bad in ("cycle","../app","missing"):
                api(jobs,{"package":bad},400)
            j=api(jobs,{"package":"app"},202)
            assert j["plan"]==["lib","app"]
            result=wait(1)
            assert len(result["artifacts"])==2
            assert api(jobs+"/1/log")["tail"]
            catalog=api("/api/v1/builds",key="reader-token")
            assert catalog["packages"]==[{"name":"app","status":"success","count":1}]
            assert catalog["archive"]=={"legacy":53,"mono":53}
            page=api("/api/v1/builds/app/0",key="reader-token")
            assert page["next"] is None and page["builds"][0]["versions"]==(["1-1"] if mode=="plugin" else [])
            raw=jobs+"/1/log/raw"
            api(raw,expected=401,raw=True)
            headers={"Authorization":"Bearer "+(root/"state/reader-token").read_text().strip()}
            def raw_log(path):
                return urllib.request.urlopen(urllib.request.Request("http://"+addr+path,headers=headers),timeout=15)
            with raw_log(raw) as res:
                original=res.read()
                assert res.headers["Content-Type"]=="text/plain; charset=utf-8"
                assert original==(root/"state/jobs/1/log").read_bytes()
            with raw_log(raw+"/8") as res:
                assert res.read()==original[8:]
            requests=[("initialize",{"protocolVersion":"2025-06-18"}),("tools/list",{}),("tools/call",{"name":"diagnose","arguments":{"id":1}}),("tools/call",{"name":"publish","arguments":{"id":1}})]
            rpc="".join(json.dumps({"jsonrpc":"2.0","id":i,"method":m,"params":p})+"\n" for i,(m,p) in enumerate(requests))
            answers=subprocess.check_output([binary,"mcp",cfg],text=True,input=rpc,cwd=root)
            replies=list(map(json.loads,answers.splitlines()))
            assert replies[0]["result"]["capabilities"]["tools"]=={}
            assert "diagnose" in [x["name"] for x in replies[1]["result"]["tools"]]
            assert "success" in replies[2]["result"]["content"][0]["text"]
            assert "error" in replies[3]
            api(jobs,{"package":"hooks"},202)
            wait(2,"failed")
            path=api(jobs+"/1/publish",{})["path"]
            for f in result["artifacts"]:
                assert hashlib.sha256(api(path+f["file"],raw=True)).hexdigest()==f["sha256"]
            if mode=="plugin":
                assert api(path+"test.db",raw=True)
                assert api(path+"test.db.sig",raw=True)
            assert api("/api/v1/releases")["current"]==1
            api(jobs,{"package":"lib"},202)
            wait(3)
            api(jobs+"/3/publish",{})
            assert api("/api/v1/releases")["current"]==3
            api("/api/v1/releases/1/activate",{},401,key="reader-token")
            api("/api/v1/releases/1/activate",{})
            assert api("/api/v1/releases")["current"]==1
            proc.terminate();proc.wait()
            with sqlite3.connect(root/"state/kiln.db") as db:
                db.execute("update jobs set published=0 where id=1")
                db.execute("update jobs set status='running' where id=2")
            start()
            assert wait(1)["published"] and api("/api/v1/releases")["current"]==1
            wait(2,"interrupted")
            assert api("/api/v1/history/0")["count"]==106
            with sqlite3.connect(root/"state/kiln.db") as db:
                db.executemany("insert into jobs(name,status) values(?,'failed')",
                               [("app",)]*21+[("lib",)]*105)
            first=api("/api/v1/builds/app/0")
            assert len(first["builds"])==20
            earlier=api("/api/v1/builds/app/"+str(first["next"]))
            assert len(earlier["builds"])==2 and earlier["builds"][-1]["id"]==1
            print(mode,"OK")
        finally:
            proc.terminate();proc.wait()
