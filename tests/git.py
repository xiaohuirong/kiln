"""No network. Exercise two commits and one scheduled reconstruction."""
from pathlib import Path
import tempfile,subprocess,socket,json,urllib.request,time
bin=Path("target/debug/kiln").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root=Path(tmp)
    repo=root/"repo"
    src=repo/"packages"
    folder=src/"example"
    folder.mkdir(parents=True)
    def git(*args):
        return subprocess.check_output(["git","-c","user.name=Kiln","-c","user.email=t@example.invalid",*args],cwd=repo,text=True).strip()
    git("init","-q","-b","main")
    def commit(v):
        (folder/"PKGBUILD").write_text(f"pkgver={v}")
        git("add",".");git("commit","-qm",f"rev{v}")
        return git("rev-parse","HEAD")
    first=commit(1)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        addr="127.0.0.1:%d"%sock.getsockname()[1]
    (root/"c.toml").write_text(f"""listen="{addr}"
source="{src}"
builder="archive"
git_url="{repo}"
git_path="packages"
build_changes=true
""")
    p=subprocess.Popen([bin,"serve","c.toml"],cwd=root)
    try:
        for _ in range(100):
            if (root/"state/token").exists():break
            time.sleep(.05)
        def api(path,data=None):
            t=(root/"state/token").read_text().strip()
            return json.load(urllib.request.urlopen(urllib.request.Request("http://"+addr+"/api/v1/"+path,data,{"Authorization":"Bearer "+t})))
        assert api("sync",b"")["revision"]==first
        second=commit(2)
        assert api("sync",b"")["revision"]==second
        assert api("sync",b"")["changed"]==[]
        assert len(api("jobs")["jobs"])==1
        assert api("jobs/1")["revision"]==second
        assert (root/"state/jobs/1/source/example/PKGBUILD").read_text()=="pkgver=2"
        print("Git scheduling and deduplication OK")
    finally:
        p.terminate();p.wait()
