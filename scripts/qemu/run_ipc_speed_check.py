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
    "TCP, a question in two parts": 170.0,
}
# Nine others hold the four processors, and ask the same server. Ten programs that wake at once cannot all be first:
# one question in ten may wait for a turn, never most of them.
SELFISH = ("question among the selfish", 50.0)
# In MiB per second, at least.
SPEEDS = {"TCP inside the machine": 230.0, "TCP, 16 KiB at a time": 230.0, "TCP, 1 KiB at a time": 40.0}
# Ways to wait for the network, and the time to see what comes: nobody looks from time to time.
WAKES = ("a connection for accept", "bytes for a read", "bytes for poll", "more bytes for epoll", "two readers",
         "room for a write", "the end for a read", "a datagram")
LONGEST_WAKE = 900


def measure(iso: Path, disk: Path, cores: int) -> str:
    clock = ("-cpu", "max", "-icount", "shift=0,sleep=off")
    with Machine(iso, disk, smp=cores, extra=clock) as vm:
        vm.boot(300)
        return vm.run("/bin/exo-compliance-runner --sec-helper ipc-speed", 300)


def times(out: str, name: str) -> tuple[float, float, float]:
    """What half, 90 % and 95 % of the tries took at most, in microseconds."""
    found = re.search(rf"ipc: {name}: ([0-9.]+) us, 90 % under ([0-9.]+), 95 % under ([0-9.]+)", out)
    return (float(found[1]), float(found[2]), float(found[3])) if found else (float("inf"),) * 3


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
        half, _, most = times(out, name)
        ok = half <= limit and most <= 2 * limit
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}: {half} us, 95 % under {most} (limit {limit})")
    name, limit = SELFISH
    half, many, most = times(out, name)
    ok = half <= limit and many <= 2 * limit
    failed += not ok
    print(f"{'PASS' if ok else 'FAIL'}  {name}: {half} us, 90 % under {many}, 95 % under {most} (limit {limit})")
    for name, least in SPEEDS.items():
        found = re.search(rf"ipc: {name}: ([0-9.]+) MiB/s", out)
        speed = float(found[1]) if found else 0.0
        failed += speed < least
        print(f"{'PASS' if speed >= least else 'FAIL'}  {name}: {speed} MiB/s (at least {least})")
    for name in WAKES:
        found = re.search(rf"ipc: wake, {name}: ([0-9]+) us", out)
        time = int(found[1]) if found else None
        ok = time is not None and time <= LONGEST_WAKE
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  wake, {name}: {time} us (limit {LONGEST_WAKE})")
    if failed:
        print(out[-2500:])
    print(f"ipc speed: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
