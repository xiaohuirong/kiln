"""Opt-in real local devtools worker integration, with no publication."""
import tempfile,time,socket,json,subprocess,urllib.request,sys
from pathlib import Path

with tempfile.TemporaryDirectory() as tmp:
    root=Path(tmp)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        addr="127.0.0.1:%d"%sock.getsockname()[1]
    (root/"config").write_text(f"""listen="{addr}"
source="packages"
builder="arch"
node="local"
daemon_worker=true
worker_config="/etc/kiln/native.toml"
""")
    for name in ["kiln-local-provider","kiln-local-consumer"]:
        pkg=root/"packages"/name
        pkg.mkdir(parents=True)
        consumer=name.endswith("consumer")
        extra="makedepends=('kiln-local-lib')\n" if consumer else ""
        if consumer:
            (pkg/"lilac.yaml").write_text("repo_makedepends: [{kiln-local-provider: kiln-local-lib}]\n")
        check="test -f /usr/share/kiln-local-lib/marker" if consumer else "test ! -e /usr/share/kiln-local-lib/marker"
        (pkg/"PKGBUILD").write_text(f"""pkgname={'kiln-local-consumer' if consumer else 'kiln-local-lib'}
pkgver=1
pkgrel=1
arch=(any)
license=(MIT)
{extra}
package() {{
  {check} || return 1
  install -Dm644 /dev/null "$pkgdir/usr/share/$pkgname/marker"
}}
""")
    binary=Path(sys.argv[1]).resolve()
    p=subprocess.Popen([binary,"serve","config"],cwd=root)
    try:
        for _ in range(100):
            if (root/"state/token").exists():break
            time.sleep(.05)
        def api(path,data=None):
            token=(root/"state/token").read_text().strip()
            return json.load(urllib.request.urlopen(urllib.request.Request(f"http://{addr}/api/v1/"+path,None if data is None else json.dumps(data).encode(),{"Authorization":"Bearer "+token})))
        j=api("jobs",{"package":"kiln-local-consumer"})
        path="jobs/"+str(j["id"])
        for _ in range(420):
            time.sleep(1)
            job=api(path)
            if job["finished"]:break
        log=api(path+"/log")["tail"]
        print(log[-2200:])
        assert job["status"]=="success" and len(job["artifacts"])==2,job
        assert "-I " in log and "kiln-local-lib-1-1-any.pkg.tar" in log
        print("Native dependency injection OK")
    finally:
        p.terminate()
        p.wait()
