#!/usr/bin/env python3
"""Run the real PR-B ISO matrix from inside the authorized e765 service."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import time

from image_build_http import Harness, wait_for


ROOT = Path("/mnt/Storage/kiln-img-verify")
CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"


def mounted(path):
    source = subprocess.check_output(["findmnt", "-rn", "-T", path, "-o", "SOURCE"], text=True).strip()
    assert source.split("[", 1)[0] == "/dev/md126p1", source
    assert path.stat().st_dev == ROOT.stat().st_dev != Path("/").stat().st_dev
    return source


def sandbox():
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
    assert (os.geteuid(), os.getegid()) == (926, 926)
    assert set(os.getgroups()) <= {926}
    for capability in ("CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"):
        assert int(status[capability], 16) == 0
    assert status["NoNewPrivs"].strip() == "1"
    assert status["Seccomp"].strip() == "2"
    with open("/dev/kvm", "r+b") as device:
        assert fcntl.ioctl(device, 0xAE00, 0) == 12
    print("e765 credentials uid=926 gid=926 capabilities=0 NoNewPrivs=1 Seccomp=2 KVM API=12", flush=True)
    for child in ("work", "out", "ovmf", "logs", "inputs"):
        print(f"{ROOT / child} {mounted(ROOT / child)}", flush=True)


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=40)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def start_worker(harness, candidate, work, logs, snapshot_sha, phase=None):
    config = work / "worker.toml"
    value = {
        "storage": str(work), "system_account": "kiln-img-verify", "inputs": str(candidate),
        "controller": f"http://127.0.0.1:{harness.port}", "token_file": str(harness.scratch / "worker.token"),
        "snapshot_sha256": snapshot_sha,
    }
    if phase is not None:
        value["verification_pause"] = phase
    config.write_text("\n".join(f"{key} = {json.dumps(item)}" for key, item in value.items()) + "\n")
    config.chmod(0o600)
    with logs.open("wb") as log:
        return subprocess.Popen([candidate / "kiln-image-worker", "--config", config],
                                stdout=log, stderr=subprocess.STDOUT)


def job_state(harness, job):
    return harness.request("GET", f"jobs/{job}", status=200)[1]["state"]


def read_log(harness, job, generation, offset):
    response = harness.request("GET", f"jobs/{job}/attempts/{generation}/logs?cursor={offset}")
    if response[0] == 404:
        return "", offset
    assert response[0] == 200, response
    page = response[1]
    return page["text"], page["next_cursor"]


def wait_job(harness, job, worker, log, phase=None, complete_size=0):
    deadline = time.monotonic() + 720
    cursor = 0
    generation = 0
    tail = ""
    cancelled = False
    cancellation_time = None
    with log.open("w") as evidence:
        while time.monotonic() < deadline:
            assert worker.poll() is None, f"image worker exited {worker.returncode}"
            state = job_state(harness, job)
            if state.get("generation") and state["generation"] != generation:
                generation, cursor = state["generation"], 0
            if generation:
                for _ in range(64):
                    text, cursor = read_log(harness, job, generation, cursor)
                    if not text:
                        break
                    evidence.write(text)
                    tail = (tail + text)[-2048:]
                evidence.flush()
            if phase and not cancelled:
                marked = re.search(rf"KILN_VERIFY_PAUSED phase={phase} pid=(\d+) bytes=(\d+)", tail)
                if marked:
                    if phase == "xorriso":
                        assert 0 < int(marked[2]) < complete_size, marked.group()
                    cancellation_time = time.monotonic()
                    print(marked.group(), flush=True)
                    assert harness.request("POST", f"jobs/{job}/cancel", status=200)[1]["state"]["status"] == "cancelling"
                    cancelled = True
            if state["status"] in {"succeeded", "cancelled", "failed"}:
                while generation:
                    text, cursor = read_log(harness, job, generation, cursor)
                    if not text:
                        break
                    evidence.write(text)
                if phase:
                    assert cancelled and state["status"] == "cancelled", state
                    print(f"real {phase}: cancelled after {time.monotonic() - cancellation_time:.3f}s", flush=True)
                else:
                    assert state["status"] == "succeeded", state
                return state
            time.sleep(0.15)
    raise AssertionError(f"real {phase or 'positive'} job timed out")


def verify_qemu(iso, verification, serial_log):
    fresh = verification / "vars.fd"
    shutil.copyfile(VARS, fresh)
    with fresh.open("rb") as file:
        fingerprint = hashlib.file_digest(file, "sha256").hexdigest()
    print(f"fresh OVMF VARS SHA-256 {fingerprint}", flush=True)
    endpoint = verification / "serial.sock"
    with (verification / "qemu.log").open("wb") as log:
        qemu = subprocess.Popen([
            "/usr/bin/qemu-system-x86_64", "-name", "kiln-img-verify-cold-boot",
            "-no-user-config", "-nodefaults", "-machine", "q35,accel=kvm", "-cpu", "host",
            "-smp", "2", "-m", "3072", "-display", "none", "-device", "VGA",
            "-monitor", "none", "-nic", "none", "-no-reboot",
            "-chardev", f"socket,id=serial,path=serial.sock,server=on,wait=off,logfile={serial_log}",
            "-serial", "chardev:serial",
            "-drive", f"if=pflash,format=raw,readonly=on,file={CODE}",
            "-drive", "if=pflash,format=raw,file=vars.fd",
            "-device", "virtio-scsi-pci,id=scsi0",
            "-drive", f"id=iso,if=none,format=raw,media=cdrom,readonly=on,file={iso}",
            "-device", "scsi-cd,bus=scsi0.0,drive=iso,bootindex=1",
            "-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
        ], cwd=verification, stdout=log, stderr=subprocess.STDOUT)

        def connect_console():
            assert qemu.poll() is None, "verification QEMU exited before serial attachment"
            stream = socket.socket(socket.AF_UNIX)
            try:
                stream.connect(str(endpoint))
            except (FileNotFoundError, ConnectionRefusedError):
                stream.close()
                return None
            stream.settimeout(0.5)
            return stream

        try:
            with wait_for(connect_console) as stream:
                status = Path(f"/proc/{qemu.pid}/status").read_text()
                cap = dict(line.split(":", 1) for line in status.splitlines())
                assert int(cap["CapPrm"], 16) == int(cap["CapEff"], 16) == 0
                assert cap["NoNewPrivs"].strip() == "1" and cap["Seccomp"].strip() == "2"
                Path(f"{serial_log}.qemu-status").write_text(status)
                control = re.compile(rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
                start = time.monotonic()
                tail = b""
                sent = set()
                while time.monotonic() - start < 180:
                    try:
                        data = stream.recv(16384)
                    except TimeoutError:
                        continue
                    assert data, "serial console closed before successful independent verification"
                    tail = (tail + control.sub(b"", data))[-32768:]
                    if re.search(rb"(?:^|[\r\n])KILN_VERIFY_PASS[\r\n]", tail):
                        assert b"PROBE_ISO_BOOT_VERIFIED" not in tail
                        assert re.search(rb"(?:^|[\r\n])tree 2\.3\.2-1[\r\n]", tail)
                        print("fresh OVMF cold boot: pacman -Q tree => tree 2.3.2-1", flush=True)
                        break
                    latest = tail.strip().splitlines()[-1] if tail.strip() else b""
                    if b"Please enter" in latest and latest not in sent:
                        sent.add(latest)
                        stream.sendall(b"\r")
                    elif re.search(rb"login:\s*$", latest) and b"root" not in sent:
                        sent.add(b"root")
                        stream.sendall(b"root\r")
                    elif re.search(rb"Password:\s*$", latest) and b"password" not in sent:
                        sent.add(b"password")
                        stream.sendall(b"\r")
                    elif re.search(rb"#\s*$", latest) and b"command" not in sent and b"root" in sent:
                        sent.add(b"command")
                        stream.sendall(
                            b"test -d /sys/firmware/efi && pacman -Q tree && echo KILN_VERIFY_PASS\r"
                        )
                else:
                    raise AssertionError("fresh OVMF console did not reach package proof")
        finally:
            stop(qemu)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", required=True, help="unique short verification identifier")
    parser.add_argument("--snapshot-sha256", required=True)
    args = parser.parse_args()
    assert re.fullmatch(r"[a-z0-9-]{1,16}", args.run)
    assert re.fullmatch(r"[0-9a-f]{64}", args.snapshot_sha256)
    sandbox()
    candidate = Path(__file__).resolve().parent
    assert candidate.parent == ROOT / "inputs"
    assert re.fullmatch(r"[0-9a-f]{40}", candidate.name)
    logs = ROOT / "logs" / args.run
    work = ROOT / "work" / args.run
    out = ROOT / "out" / args.run
    firmware = ROOT / "ovmf" / args.run
    for directory in (logs, work, out, firmware):
        directory.mkdir(mode=0o700)

    harness = Harness(out, candidate / "kiln-image-controller", candidate / "kiln-worker-transfer-test")
    try:
        recipe = wait_for(harness.connect)
        harness.check_admission(recipe)
        job = harness.queue(recipe)
        worker = start_worker(harness, candidate, work, logs / "positive-worker.log", args.snapshot_sha256)
        try:
            report = wait_job(harness, job, worker, logs / "positive-serial.log")
        finally:
            stop(worker)
        assert not list(work.glob(".image-attempt-*"))
        artifact, = report["manifest"]["artifacts"]
        assert "installing tree" in (logs / "positive-serial.log").read_text()
        route = f"jobs/{job}/artifacts/{artifact['name']}"
        harness.request("GET", route, role=None, status=401)
        harness.request("GET", route, role="invalid", status=403)
        iso = out / "verified.iso"

        def download(response):
            digest = hashlib.sha256()
            count = 0
            with iso.open("xb") as file:
                while block := response.read(1024 * 1024):
                    file.write(block)
                    digest.update(block)
                    count += len(block)
            assert count == artifact["bytes"]
            assert digest.hexdigest() == artifact["sha256"]
            print(f"real authenticated ISO {count} bytes SHA-256 {digest.hexdigest()}", flush=True)

        harness.request("GET", route, status=200, reader=download)
        verify_qemu(iso, firmware, logs / "verification-serial.log")
        for phase in ("pacstrap", "xorriso"):
            job = harness.queue(recipe)
            worker = start_worker(harness, candidate, work, logs / f"{phase}-worker.log", args.snapshot_sha256, phase)
            try:
                wait_job(harness, job, worker, logs / f"{phase}-serial.log", phase, artifact["bytes"])
            finally:
                stop(worker)
            assert "KILN_GUEST_CLEANUP status=cancelled" in (logs / f"{phase}-worker.log").read_text()
            assert "KILN_GUEST_CLEANUP work=0 temp=0 mount_delta=0 loop_delta=0" in (
                logs / f"{phase}-serial.log"
            ).read_text()
            assert not list(work.glob(".image-attempt-*"))
            assert not list(harness.storage.glob(f"attempt-{job}-*"))
        sandbox()
    finally:
        harness.close()
        for token in out.glob("*.token"):
            token.unlink()
        # Retain the copied ISO, API database and sanitized console evidence.
        for path in firmware.iterdir():
            if path.name in {"vars.fd", "serial.sock"}:
                path.unlink()
        for path in work.iterdir():
            if path.name in {"worker.toml", "worker.lock"}:
                path.unlink()


if __name__ == "__main__":
    main()
