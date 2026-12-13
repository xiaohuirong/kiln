import hashlib,shlex,subprocess,sys
from pathlib import Path
worker=sys.argv[1]
binary=Path("target/release/kiln").read_bytes()
cmd=shlex.join(["bash","-c",Path("deploy/user-worker.sh").read_text(),"--",hashlib.sha256(binary).hexdigest()])
subprocess.run(["ssh","-oBatchMode=yes","-oStrictHostKeyChecking=yes","--",worker,cmd],input=binary,check=True,timeout=180)
