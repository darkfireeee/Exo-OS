#!/usr/bin/env python3
"""Keeps four processors busy while ExoPhoenix switches kernels and programs attack each other.

Each of these works alone. Together, they have shown what no other bench did: a processor interrupted
while it waited for the kernel waited for itself, and the machine froze.

Usage (images of the `compat` profile, built with COMPLIANCE_PROBE=1):

    python3 scripts/qemu/run_load_check.py --iso target/verify/compat.iso --disk target/verify/compat-disk.img
"""
from __future__ import annotations

import argparse
import shutil
import sys
import tempfile
import time
from pathlib import Path

from guest import REPO, GuestError, Machine

LOADS = 3
ATTACKS = ("VAR-30", "VAR-31")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "target/verify/compat.iso")
    ap.add_argument("--disk", type=Path, default=REPO / "target/verify/compat-disk.img")
    ap.add_argument("--rounds", type=int, default=4, help="two switches and the attacks, each time")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {detail[-600:]}'}", flush=True)

    with tempfile.TemporaryDirectory(prefix="exo-load-") as tmp:
        disk = Path(tmp) / "root.img"
        shutil.copyfile(args.disk, disk)
        try:
            with Machine(args.iso, disk, smp=4, extra=("-cpu", "max")) as vm:
                vm.boot()
                for i in range(LOADS):
                    vm.run(f"while true; do seq 1 300 | sort -n | tail -n 1 > /tmp/load{i}; done &")
                for turn in range(1, args.rounds + 1):
                    began = time.monotonic()
                    for _ in range(2):
                        out = vm.run("exo phoenix switch", 120)
                        check(f"round {turn}: ExoPhoenix switch", "switch completed" in out, out)
                    for attack in ATTACKS:
                        out = vm.run(f"/bin/exo-compliance-runner --sec-helper sec-tier {attack}; echo status $?", 300)
                        check(f"round {turn}: {attack}", "status 0" in out, out)
                    print(f"      {time.monotonic() - began:.0f} s", flush=True)
                out = vm.run("jobs")
                check("the programs in the background still work", out.count("while") == LOADS and "done:" not in out, out)
                log = vm.log().decode("utf-8", "replace")
                check("no task was killed", "tâche tuée" not in log and "PANIC" not in log, log)
        except GuestError as err:
            check("the machine answers", False, str(err))
    print(f"load: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
