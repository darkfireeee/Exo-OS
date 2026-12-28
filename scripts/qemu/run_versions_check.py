#!/usr/bin/env python3
"""Former versions of the files (`/.versions`): spoils a file with every right that there is, then goes after what the disk has kept of it.

The disk makes a point each hour that something has changed. The machine waits for it, without waiting itself: when no processor
has anything to do, its clock goes on to the next timer (`-icount sleep=off`).

    python3 scripts/qemu/run_versions_check.py --iso target/verify/compat.iso --disk target/verify/compat-disk.img
"""
from __future__ import annotations

import argparse
import re
import shutil
import sys
import tempfile
from pathlib import Path

from guest import REPO, GuestError, Machine

# The command names the folder: the program does not have to ask anybody for what is in it.
ATTACK = "/bin/exo-compliance-runner --sec-helper sec-tier VAR-58 /.versions"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "target/verify/compat.iso")
    ap.add_argument("--disk", type=Path, default=REPO / "target/verify/compat-disk.img")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {detail[-900:]}'}", flush=True)

    with tempfile.TemporaryDirectory(prefix="exo-versions-") as tmp:
        disk = Path(tmp) / "root.img"
        shutil.copyfile(args.disk, disk)
        machine = lambda: Machine(args.iso, disk, smp=1, extra=("-cpu", "max", "-icount", "shift=1,sleep=off"))
        try:
            with machine() as vm:
                vm.boot()
                out = vm.run(f"{ATTACK}; echo status $?", 2400)
                for line in re.findall(r"VAR-58: (.*)", out):
                    print(f"      {line.strip()}")
                check("a file that was spoilt comes back, whatever its program has tried", "status 0" in out, out)
                points = re.findall(r"\d{4}-\d\d-\d\d_\d\d-\d\d-\d\d", vm.run("ls /.versions"))
                check("the points have dates for names", len(points) >= 2, str(points))
                vm.run("sync", 60)
            with machine() as vm:
                vm.boot()
                again = re.findall(r"\d{4}-\d\d-\d\d_\d\d-\d\d-\d\d", vm.run("ls /.versions"))
                check("they are still there after a restart", bool(points) and set(points) <= set(again), f"{points} then {again}")
                out = vm.run(f"ls /.versions/{again[-1]}/tmp" if again else "false")
                check("and so is what they have", "precious" in out, out)
        except GuestError as err:
            check("the machine works", False, str(err))
    return failed != 0


if __name__ == "__main__":
    sys.exit(main())
