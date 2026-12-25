#!/usr/bin/env python3
"""How much work the kernel does to carry a message from one program to another.

    python3 scripts/qemu/run_ipc_speed_check.py --iso ISO --disk DISK

The clock of the machine counts its instructions, one nanosecond each (`-icount`): the figures are the same on any
computer, busy or not. With four processors, a wake-up that nobody announces shows at once: the sleeper waits for the
next tick, 1000 microseconds away.
"""

import argparse
import re
import shutil
import sys
import tempfile
from pathlib import Path

from guest import GuestError, Machine

# What is measured, and the most that half of the times may take, in microseconds. About a third above what it takes.
LIMITS = {
    "system call": 2.4,
    "question to a server": 32.0,
    "two programs, two processors": 30.0,
    "through a pipe": 20.0,
}
LEAST_MIB_PER_SECOND = 30.0


def measure(iso: Path, disk: Path, cores: int) -> str:
    clock = ("-cpu", "max", "-icount", "shift=0,sleep=off")
    with Machine(iso, disk, smp=cores, extra=clock) as vm:
        vm.boot(300)
        return vm.run("/bin/exo-compliance-runner --sec-helper ipc-speed", 300)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, required=True)
    ap.add_argument("--disk", type=Path, required=True)
    args = ap.parse_args()
    failed = 0
    with tempfile.TemporaryDirectory(prefix="exo-ipc-") as tmp:
        disk = Path(tmp) / "disk.img"
        shutil.copyfile(args.disk, disk)
        try:
            out = measure(args.iso, disk, 4)
        except GuestError as err:
            print(f"FAIL  {err}")
            return 1
    for name, limit in LIMITS.items():
        found = re.search(rf"ipc: {name}: ([0-9.]+) us, 95 % under ([0-9.]+)", out)
        half, most = (float(found[1]), float(found[2])) if found else (float("inf"),) * 2
        ok = half <= limit and most <= 2 * limit
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}: {half} us, 95 % under {most} (limit {limit})")
    found = re.search(r"ipc: TCP inside the machine: ([0-9.]+) MiB/s", out)
    speed = float(found[1]) if found else 0.0
    failed += speed < LEAST_MIB_PER_SECOND
    print(f"{'PASS' if speed >= LEAST_MIB_PER_SECOND else 'FAIL'}  TCP inside the machine: {speed} MiB/s (at least {LEAST_MIB_PER_SECOND})")
    if failed:
        print(out[-1500:])
    print(f"ipc speed: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
