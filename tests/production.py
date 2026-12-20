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
compat=["hook","hook-fail"]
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
    (d/"repo/dep/lilac.yaml").write_text("repo_depends: [{small: kiln-small}]")
    with (d/"repo/dep/PKGBUILD").open("a") as f:
        f.write("\ndepends=(kiln-small)\nmakedepends=(git)\ncheck(){ git --version && /usr/bin/kiln-small; }\n")
    import tarfile
    (d/"aur").mkdir()
    with tarfile.open(d/"aur/hook.tar.gz","w:gz") as f:
        f.add(d/"repo/small/PKGBUILD",arcname="hook/PKGBUILD")
    for name in ("hook", "hook-fail"):
        package = d/"repo"/name
        package.mkdir()
        (package/"PKGBUILD").write_text(f"pkgname={name}\npkgver=0\npkgrel=1\narch=(any)\n")
        (package/"lilac.yaml").write_text("post_build: aur_post_build\nupdate_on: [{source: manual, manual: 23}]")
        script = ("from lilaclib import _G, aur_pre_build, edit_file\n"
                  "def pre_build():\n aur_pre_build('hook')\n"
                  " for line in edit_file('PKGBUILD'):\n  print(line.replace('pkgver=1',f'pkgver={_G.newver}'))\n"
                  " with open('prepared.txt','w') as f: f.write('prepared upstream')\n")
        if name == "hook-fail":
            script += " with open('PKGBUILD','a') as f: f.write('\\nbuild() { return 1; }\\n')\n"
        (package/"lilac.py").write_text(script)
    if "--hook" in sys.argv:
        (d/"repo/dep/lilac.yaml").write_text("repo_depends: [{hook: kiln-small}]")
        remote = d/"upstream.git"
        checkout = d/"recipe-checkout"
        checkout.mkdir()
        (d/"repo").rename(checkout/"packages")
        def git(directory,*args):
            return subprocess.check_output(["git","-c","user.name=Kiln","-c","user.email=test@kiln.invalid",*args],
                                           cwd=directory,text=True).strip()
        git(d,"init","--bare","-q",str(remote))
        git(checkout,"init","-q","-b","main")
        git(checkout,"add",".")
        git(checkout,"commit","-qm","initial recipes")
        git(checkout,"push",str(remote),"main")
        with (d/"prod.toml").open("a") as f:
            f.write(f'git_url="{remote}"\ngit_path="packages"\n')
        (d/"repo").symlink_to(checkout/"packages",target_is_directory=True)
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
            built=api("jobs",{"package":"dep","force":True})
            assert wait(built["id"],"success")["artifacts"][0]["pkgname"]=="kiln-dep"
            inputs=api(f"jobs/{built['id']}/inputs")
            dependency=inputs["input"]["dependencies"][0]
            assert dependency["base"]=="hook" and dependency["version"]=="23-1",inputs
            assert "pkgver=23" in git(remote,"show","main:packages/hook/PKGBUILD")
            failed=api("jobs",{"package":"hook-fail","force":True})
            failed=wait(failed["id"],"failed")
            assert "pkgver=23" in git(remote,"show","main:packages/hook-fail/PKGBUILD")
            assert git(remote,"show","main:packages/hook-fail/prepared.txt")=="prepared upstream"
            assert git(remote,"rev-parse","main") == failed["revision"]
            print("isolated Lilac preparation and Git writeback before a failed build OK")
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
        job=api("jobs",{"package":"dep","force":True})
        built=wait(job["id"],"success")
        assert len(built["artifacts"])==1 and built["artifacts"][0]["pkgname"]=="kiln-dep"
        inputs=api(f"jobs/{job['id']}/inputs")
        assert inputs["input"]["dependencies"][0]["package"]=="kiln-small"
        again=api("jobs",{"package":"dep","force":True})
        rebuilt=wait(again["id"],"success")
        assert rebuilt["input_sha256"] == built["input_sha256"]
        identical=rebuilt["artifacts"][0]["sha256"] == built["artifacts"][0]["sha256"]
        assert ("identical" if identical else "different") in api(f"jobs/{again['id']}/log")["tail"]
        print(f"managed dependency and repeated Arch build OK (identical bytes: {identical})")
        print("cancel, diagnosis, retry and health OK")
    finally:
        proc.terminate(); proc.wait()
