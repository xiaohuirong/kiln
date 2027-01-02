"""Supervise one trusted archiso transaction inside its disposable guest."""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time


HOME = Path("/var/lib/kiln-image")
PROFILE = Path("/opt/kiln-image/profile")
JOB = HOME / "attempt"
PORT = "/dev/virtio-ports/org.kiln.control"
EXPORT = "/dev/disk/by-id/virtio-kiln-export"
TMP_PATTERN = "pacman.conf.*"


class Cancelled(Exception):
    pass


class Control:
    def __init__(self, seconds):
        self.fd = os.open(PORT, os.O_RDWR | os.O_NONBLOCK)
        self.deadline = time.monotonic() + seconds

    def check(self):
        try:
            request = os.read(self.fd, 64)
        except BlockingIOError:
            request = b""
        if request:
            raise Cancelled()
        if time.monotonic() >= self.deadline:
            raise TimeoutError("guest build deadline elapsed")

    def reply(self, message):
        payload = (json.dumps(message) + "\n").encode()
        os.set_blocking(self.fd, True)
        with os.fdopen(self.fd, "wb", closefd=True) as output:
            output.write(payload)
            output.flush()


def group_running(pid):
    try:
        os.killpg(pid, 0)
    except ProcessLookupError:
        return False
    return True


def group_exit(process, timeout):
    until = time.monotonic() + timeout
    while True:
        leader = process.poll()
        if leader is not None:
            while True:
                try:
                    if not os.waitpid(-1, os.WNOHANG)[0]:
                        break
                except ChildProcessError:
                    break
        if not group_running(process.pid):
            return True
        if time.monotonic() >= until:
            return False
        time.sleep(0.05)


def stop_group(process):
    if group_exit(process, 0):
        return
    for sig, grace in ((signal.SIGTERM, 3), (signal.SIGKILL, 2)):
        try:
            os.killpg(process.pid, sig)
            if sig == signal.SIGTERM:
                os.killpg(process.pid, signal.SIGCONT)
        except ProcessLookupError:
            pass
        if group_exit(process, grace):
            return
    raise RuntimeError("process group survived cancellation")


def loops():
    return {entry.read_text().strip() for entry in Path("/sys/block").glob("loop*/loop/backing_file")}


def cleanup(temporary, before_loops):
    if str(JOB) in Path("/proc/self/mountinfo").read_text():
        raise RuntimeError("job mount escaped the build namespace")
    if loops() != before_loops:
        raise RuntimeError("job left a loop backing")
    for path in set(Path("/tmp").glob(TMP_PATTERN)) - temporary:
        if path.lstat().st_uid == os.getuid() and not path.is_symlink():
            path.unlink()
    subprocess.run(
        ["unshare", "--map-auto", "--map-root-user", "--", "python", "-c",
         "import shutil,sys; shutil.rmtree(sys.argv[1])", JOB],
        check=True, timeout=20,
    )
    if JOB.exists() or set(Path("/tmp").glob(TMP_PATTERN)) != temporary:
        raise RuntimeError("job workspace or pacstrap temporary file survived cleanup")
    print("KILN_GUEST_CLEANUP work=0 temp=0 mount_delta=0 loop_delta=0", flush=True)


def export_iso(image, control, limit):
    size = image.stat().st_size
    if not 0 < size <= limit:
        raise RuntimeError("ISO size exceeds the export limit")
    digest = hashlib.sha256()
    with image.open("rb") as source, open(EXPORT, "wb") as output:
        while chunk := source.read(128 * 1024):
            control.check()
            digest.update(chunk)
            output.write(chunk)
        output.flush()
        os.fsync(output.fileno())
    return {"status": "succeeded", "bytes": size, "sha256": digest.hexdigest()}


def verification_pause(process, phase, control):
    """Let the isolated acceptance driver cancel while the actual tool is active."""
    expected = {"pacstrap": "pacman", "xorriso": "xorriso"}[phase]
    output = 0
    if phase == "xorriso":
        for image in (JOB / "out").glob("*.iso"):
            output = max(output, image.stat().st_size)
        if not output:
            return
    for entry in Path("/proc").iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            if (entry / "comm").read_text().strip() != expected or os.getpgid(int(entry.name)) != process.pid:
                continue
        except (OSError, UnicodeDecodeError):
            continue
        os.killpg(process.pid, signal.SIGSTOP)
        print(f"KILN_VERIFY_PAUSED phase={phase} pid={entry.name} bytes={output}", flush=True)
        until = time.monotonic() + 25
        while time.monotonic() < until:
            control.check()
            time.sleep(0.05)
        raise TimeoutError("no cancellation arrived at the isolated verification checkpoint")


def build(config, control):
    if (os.getuid(), os.getgid(), os.geteuid(), os.getegid()) != (1200,) * 4:
        raise RuntimeError("expected dedicated guest build account")
    for line in Path("/proc/self/status").read_text().splitlines():
        if line.split(":")[0] in ("CapPrm", "CapEff") and int(line.split()[1], 16):
            raise RuntimeError("unexpected guest capabilities")
    # Adopt orphaned grandchildren so termination also reaps their exit status.
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), "setting child subreaper")
    packages = config["packages"]
    if len(packages) > 64 or len(set(packages)) != len(packages) or not all(
        re.fullmatch(r"[a-z0-9][a-z0-9._+@-]{0,127}", name) for name in packages
    ):
        raise ValueError("unvalidated package arguments")
    temporary = set(Path("/tmp").glob(TMP_PATTERN))
    before_loops = loops()
    JOB.mkdir(mode=0o700)
    try:
        control.check()
        argv = ["mkarchiso", "-v", "-m", "iso", "-w", str(JOB / "work"), "-o", str(JOB / "out")]
        if packages:
            # mkarchiso -p accepts a space-separated list in one argv element.
            argv.extend(["-p", " ".join(packages)])
        process = subprocess.Popen([*argv, PROFILE], start_new_session=True)
        try:
            while process.poll() is None:
                control.check()
                if phase := config.get("verification_pause"):
                    verification_pause(process, phase, control)
                time.sleep(0.01 if phase else 0.1)
            if process.returncode:
                raise RuntimeError(f"mkarchiso exited {process.returncode}")
        finally:
            stop_group(process)
        images = list((JOB / "out").glob("*.iso"))
        if len(images) != 1:
            raise RuntimeError("mkarchiso did not produce one ISO")
        return export_iso(images[0], control, config["limit"])
    finally:
        cleanup(temporary, before_loops)


def main():
    config = json.loads(Path("/opt/kiln-image/job.json").read_text())
    control = Control(config["seconds"])
    try:
        result = build(config, control)
    except Cancelled:
        result = {"status": "cancelled"}
    except Exception:
        import traceback
        traceback.print_exc()
        result = {"status": "backend_failed"}
    control.reply(result)


if __name__ == "__main__":
    main()
