"""Explicit live probes. No writes to the Kiln service, signing key or mirrors."""
import hashlib,json,os,socket,subprocess,sys,tempfile,time,urllib.request
from pathlib import Path
binary=Path(os.getenv("KILN","target/release/kiln")).resolve()
mode=sys.argv[1]
assert mode in ("ssh","aur")
with tempfile.TemporaryDirectory() as tmp:
    d=Path(tmp)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        addr="127.0.0.1:%d"%sock.getsockname()[1]
    name="kiln-host-check" if mode=="ssh" else "pipes.sh"
    pkg=d/"repo"/name
    pkg.mkdir(parents=True)
    config=f'listen="{addr}"\nsource="repo"\nbuilder="arch"\ntimeout=240\n'
    if mode=="ssh":
        node=os.environ["KILN_SSH_NODE"]
        config+=f'node={json.dumps(node)}\nuser_worker=true\n'
        (pkg/"PKGBUILD").write_text("""pkgname=kiln-host-check
pkgver=1
pkgrel=1
arch=(x86_64)
license=(MIT)
options=(!debug)
build() {
  echo 'int main(void){return 0;}' > main.c
  gcc -o check main.c
}
check() { ./check; }
package() { install -Dm755 check "$pkgdir/usr/bin/kiln-host-check"; }
""")
    else:
        config+='rootfs="/srv/kiln/rootfs"\nmirror_dir="/www/mirrors/archlinux"\ncompat=["pipes.sh"]\nnetwork=["pipes.sh"]\n'
        (pkg/"PKGBUILD").write_text("exit 1")
        (pkg/"lilac.yaml").write_text("pre_build: aur_pre_build\npost_build: aur_post_build\nupdate_on: [{source: aur, aur: pipes.sh}]")
    (d/"c.toml").write_text(config)
    proc=subprocess.Popen([binary,"serve","c.toml"],cwd=d)
    try:
        for _ in range(120):
            if (d/"state/token").exists():break
            time.sleep(.05)
        def api(path,payload=None):
            h={"Authorization":"Bearer "+(d/"state/token").read_text().strip()}
            data=None if payload is None else json.dumps(payload).encode()
            return json.load(urllib.request.urlopen(urllib.request.Request("http://"+addr+"/api/v1/"+path,data,h),timeout=100))
        if mode=="aur":
            print("RPC",api("check/"+name,{}),flush=True)
        job=api("jobs",{"package":name})
        assert job["plan"]==[name]
        for _ in range(520):
            j=api("jobs/1")
            if j["status"] not in ("running","queued"):break
            time.sleep(.5)
        log=api("jobs/1/log")["tail"]
        print(log[-1500:],flush=True)
        assert j["status"]=="success",j["error"]
        f=j["artifacts"][0]
        data=(d/"state/jobs/1/out"/f["file"]).read_bytes()
        assert f["sha256"]==hashlib.sha256(data).hexdigest()
        files=subprocess.check_output(["bsdtar","-tf","-"],input=data,text=False).decode()
        if mode=="ssh":
            assert "kiln-worker v1 x86_64" in log and f"worker: {node}" in log
            assert "usr/bin/kiln-host-check" in files
        else:
            assert "usr/bin/pipes.sh" in files
        print(mode,"OK",f)
    finally:
        proc.terminate();proc.wait()
