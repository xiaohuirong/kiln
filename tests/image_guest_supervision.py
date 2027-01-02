#!/usr/bin/env python3
"""Exercise the guest process-group cleanup with unprivileged stand-ins."""
import ctypes
import importlib.util
from pathlib import Path
import signal
import subprocess
import sys
import time


root = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("guest_build", root / "src/image/recipe/guest-build.py")
guest = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guest)
assert ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) == 0

for phase, ignore_term in (("pacstrap", False), ("xorriso", True)):
    # Both descendants stay in the guest supervisor's real process group.
    child_program = """
import os,signal,sys,time
if sys.argv[1] == 'True':
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
pid = os.fork()
if pid:
    print(f'ready:{pid}', flush=True)
while True:
    time.sleep(1)
"""
    start = time.monotonic()
    with subprocess.Popen([sys.executable, "-c", child_program, str(ignore_term)],
                          start_new_session=True, stdout=subprocess.PIPE, text=True) as process:
        try:
            record = process.stdout.readline().strip()
            assert record.startswith("ready:")
            child = int(record.split(":")[1])
            assert (Path("/proc") / str(child)).exists()
            guest.stop_group(process)
            assert process.returncode == (-signal.SIGKILL if ignore_term else -signal.SIGTERM)
            assert not guest.group_running(process.pid)
            assert not (Path("/proc") / str(child)).exists()
        finally:
            if guest.group_running(process.pid):
                guest.stop_group(process)
    print(f"{phase} stand-in: process group and descendants reaped in {time.monotonic() - start:.3f}s")
