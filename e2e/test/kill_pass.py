#!/usr/bin/env python3
"""Run a guard pass and kill it with SIGKILL right after it wrote its state for the Nth time.

Usage: kill_pass.py N STATE_FILE OUTPUT COMMAND...
Each write is a rename, so it gives the file another inode. Exit 0 only when the pass died from the signal.
"""

import os
import subprocess
import sys
import time


def mark(path):
    try:
        found = os.stat(path)
        return found.st_ino, found.st_mtime_ns
    except FileNotFoundError:
        return None


def main(writes, state, output, *command):
    left, last = int(writes), mark(state)
    with open(output, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=out)
        end = time.monotonic() + 60
        while process.poll() is None and time.monotonic() < end:
            now = mark(state)
            if now != last:
                last, left = now, left - 1
            if left == 0:
                process.kill()
                break
        if process.wait(timeout=60) != -9:
            sys.exit(f"the pass ended by itself with {process.returncode}, {left} writes too early")


if __name__ == "__main__":
    main(*sys.argv[1:])
