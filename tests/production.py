"""Real, offline Arch build in a disposable, unprivileged test instance."""
import json,os,subprocess,socket,urllib.request,urllib.error,time,sys,tempfile
from pathlib import Path
bin=Path(os.getenv("KILN","target/debug/kiln")).resolve()
with tempfile.TemporaryDirectory() as tmp:
    d=Path(tmp)
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        addr="127.0.0.1:%d"%s.getsockname()[1]
    (d/"prod.toml").write_text(f'''listen="{addr}"
builder="arch"
source="repo"
rootfs="/srv/kiln/rootfs"
mirror_dir="/www/mirrors/archlinux"
compat=["hook"]
aur_cache="{d}/aur"
workers=2
timeout=90
''')
    for name in ["dep","small","other","abort","fail"]:
        p=d/"repo"/name
        p.mkdir(parents=True)
        action=dict(abort="sleep 45",fail="return 1").get(name,"sleep 1")
        (p/"PKGBUILD").write_text(f"""pkgname=kiln-{name}
pkgver=1
pkgrel=1
arch=(x86_64)
license=(MIT)
options=(!debug)
build() {{
  test ! -r '{d}/state/token' || return 2
  {action}
  echo 'int main(void){{return 0;}}' > test.c
  gcc -o hello test.c
}}
package() {{ install -Dm755 hello "$pkgdir/usr/bin/kiln-{name}"; }}
""")
    (d/"repo/dep/lilac.yaml").write_text("repo_depends: [small]")
    with (d/"repo/dep/PKGBUILD").open("a") as f:
        f.write("\ndepends=(kiln-small)\nmakedepends=(git)\ncheck(){ git --version && /usr/bin/kiln-small; }\n")
    import tarfile
    (d/"repo/hook").mkdir()
    (d/"repo/hook/PKGBUILD").write_text("exit 1")
    (d/"repo/hook/lilac.yaml").write_text("post_build: aur_post_build\nupdate_on: [{source: aur, aur: hook}]")
    (d/"repo/hook/lilac.py").write_text("from lilaclib import aur_pre_build, edit_file\ndef pre_build():\n aur_pre_build()\n for line in edit_file('PKGBUILD'):\n  print(line.replace('pkgver=1','pkgver=23'))\n")
    (d/"aur").mkdir()
    with tarfile.open(d/"aur/hook.tar.gz","w:gz") as f:f.add(d/"repo/small/PKGBUILD",arcname="hook/PKGBUILD")
    if "--remote" in sys.argv:
        (d/"worker.toml").write_text('rootfs="/srv/kiln/rootfs"\nmirror_dir="/www/mirrors/archlinux"\n')
        with (d/"prod.toml").open("a") as f:f.write(f'node="local"\nworker_config="{d}/worker.toml"\n')
    proc=subprocess.Popen([bin,"serve","prod.toml"],cwd=d)
    try:
        for _ in range(80):
            if (d/"state/token").exists():break
            assert proc.poll() is None
            time.sleep(.05)
        token=(d/"state/token").read_text().strip()
        def api(path,body=None):
            r=urllib.request.Request("http://"+addr+"/api/v1/"+path,None if body is None else json.dumps(body).encode(),{"Authorization":"Bearer "+token})
            return json.load(urllib.request.urlopen(r,timeout=10))
        def wait(i,state):
            for _ in range(600):
                j=api(f"jobs/{i}")
                if j["status"]==state:return j
                if j["status"] not in ("running","queued","cancelling"):break
                time.sleep(.2)
            raise AssertionError((j,api(f"jobs/{i}/log")["tail"][-1800:]))
        if "--hook" in sys.argv:
            api("jobs",{"package":"hook"})
            assert "kiln-small-23-1" in wait(1,"success")["artifacts"][0]["file"]
            print("isolated AUR and Python pre-build OK")
            sys.exit()
        if "--remote" in sys.argv:
            assert api("health")["node"]=="local"
        for n in ("small","other"):
            api("jobs",{"package":n})
        wait(1,"running")
        wait(2,"running")
        assert api("jobs/1")["status"]=="running"
        for i in [1,2]:
            j=wait(i,"success")
            assert j["artifacts"][0]["file"].endswith(".pkg.tar.zst")
        if "--remote" in sys.argv:
            assert "kiln-worker" in api("jobs/1/log")["tail"]
        print("parallel isolated C builds OK",flush=True)
        api("jobs",{"package":"abort"})
        wait(3,"running")
        api("jobs/3/cancel",{})
        wait(3,"cancelled")
        api("jobs",{"package":"fail"})
        wait(4,"failed")
        assert api("jobs/4/diagnosis")["code"]=="BUILD_FAILED"
        assert api("jobs/4/retry",{})["id"]==5
        wait(5,"failed")
        assert api("health")["workers"]==2
        api("jobs",{"package":"dep"})
        assert len(wait(6,"success")["artifacts"])==2
        print("signed mirror and local dependency OK")
        print("cancel, diagnosis, retry and health OK")
    finally:
        proc.terminate(); proc.wait()
