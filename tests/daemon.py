"""A worker daemon must survive malformed jobs and report its actual PID."""
import json, subprocess, tempfile, time, struct
from pathlib import Path

binary = Path("target/debug/kiln").resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    cfg = root/"worker.toml"
    cfg.write_text(f'rootfs="/"\nsocket="{root}/worker.sock"\n')
    def run(action, data=b""):
        return subprocess.run([binary, action, cfg], input=data,capture_output=True,timeout=4)
    assert run("worker-status").returncode != 0
    p = subprocess.Popen([binary, "worker",cfg])
    try:
        for _ in range(80):
            if (root/"worker.sock").exists():break
            time.sleep(.05)
        assert json.loads(run("worker-status").stdout)["daemon_pid"]==p.pid
        assert run("worker").returncode!=0
        invalid=b'{"protocol":1,"arch":"wrong"}'
        failure=run("worker-connect",struct.pack(">I",len(invalid))+invalid)
        assert failure.returncode and b"architecture mismatch" in failure.stderr, failure
        assert json.loads(run("worker-status").stdout)["daemon_pid"]==p.pid
    finally:
        p.terminate()
        p.wait()
    assert run("worker-status").returncode != 0
    print("worker daemon lifecycle OK")
