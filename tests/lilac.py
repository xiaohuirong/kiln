"""Disposable, offline compatibility checks, no production builds."""
from pathlib import Path
import subprocess, tempfile, os, json, time, socket, urllib.request
binary=Path("target/debug/kiln").resolve()
helper=Path("src/recipes/compat.py").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root=Path(tmp)
    def recipe(name,yaml):
        folder=root/"packages"/name
        folder.mkdir(parents=True,exist_ok=True)
        (folder/"PKGBUILD").write_text("pkgver=1\npkgrel=4.1\n")
        (folder/"lilac.yaml").write_text(yaml)
        return folder
    lib=recipe("lib","update_on: [{source: manual, manual: 2}]")
    app=recipe("app","update_on_build: [{pkgbase: lib}]\nrepo_depends: [lib]\n")
    recipe("off","managed: false\nupdate_on_build: [{pkgbase: lib}]")
    recipe("aliases","update_on: [{alias: boost}, {alias: protobuf}, {source: git, git: 'https://example.org/code'}, {source: manual, lilac_throttle: 5d}]")
    recipe("unsafe","update_on: [{source: git, git: 'https://example.org/code;false'}]")
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        addr="127.0.0.1:%d"%s.getsockname()[1]
    (root/"config").write_text(f'''listen="{addr}"
builder="archive"
source="packages"
rebuild_dependents=true
''')
    def audit():
        return json.loads(subprocess.check_output([binary,"audit","config"],cwd=root))
    data={r["name"]:r for r in audit()}
    assert data["aliases"]["sources"]==["alpm","alpm","git","manual"]
    assert data["unsafe"]["errors"] and not data["off"]["managed"]
    assert data["app"]["plan"]==["lib","app"]
    def run_hook(script):
        conf={"name":"app","yaml":{"pre_build_script":script}}
        env=dict(os.environ,KILN_RECIPE=json.dumps(conf),KILN_STAGE="pre_build",KILN_VERSION="1")
        subprocess.run(["python","-I",helper],env=env,cwd=app,check=True)
    run_hook("update_pkgver_and_pkgrel(_G.newver, updpkgsums=False)")
    assert "pkgrel=5\n" in (app/"PKGBUILD").read_text()
    run_hook("update_pkgrel(); assert get_pkgver_and_pkgrel()==('1',6)")
    run_hook("update_pkgver_and_pkgrel('2',updpkgsums=False)")
    assert (app/"PKGBUILD").read_text()=="pkgver=2\npkgrel=1\n"
    p=subprocess.Popen([binary,"serve","config"],cwd=root)
    try:
        for _ in range(100):
            if (root/"state/token").exists():break
            time.sleep(.05)
        def api(path,body=None):
            key=(root/"state/token").read_text().strip()
            req=urllib.request.Request("http://"+addr+"/api/v1/"+path,None if body is None else json.dumps(body).encode(),{"Authorization":"Bearer "+key})
            return json.load(urllib.request.urlopen(req,timeout=6))
        def wait(count):
            for _ in range(100):
                jobs=api("jobs")["jobs"]
                if len(jobs)>=count and all(j["finished"] for j in jobs):return jobs
                time.sleep(.1)
            raise AssertionError(jobs)
        assert len(api("lilac")["recipes"])==5
        api("jobs",{"package":"lib"})
        assert [j["name"] for j in wait(2)]==["app","lib"]
        api("jobs",{"package":"lib"})
        wait(3)
        time.sleep(.6)
        assert len(api("jobs")["jobs"])==3
        v=api("recipes/lib/PKGBUILD")
        v=api("recipes/lib/PKGBUILD",{"etag":v["etag"],"text":"pkgver=trial"})
        api("recipes/lib/PKGBUILD",{"etag":v["etag"],"action":"build"})
        wait(4)
        time.sleep(.6)
        assert len(api("jobs")["jobs"])==4
        print("Lilac compatibility checks OK")
    finally:
        p.terminate()
        p.wait()
