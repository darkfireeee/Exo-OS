#!/usr/bin/env python3
"""Checks how the machine stops, and `/var/log/system.log`: what is said is on the disk after a sudden stop, and the next start
tells that the machine did not stop properly. What is typed at the console never gets there.

Usage (after `make iso-release`):

    python3 scripts/qemu/run_journal_check.py [--iso exo-os.iso] [--root target/iso/exofs-root.img]
"""
from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from guest import REPO, GuestError, Machine

LOG = "/var/log/system.log"
WRONG = "did not stop properly last time"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--root", type=Path, default=REPO / "target/iso/exofs-root.img", help="root image")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {detail[-600:]}'}", flush=True)

    with tempfile.TemporaryDirectory(prefix="exo-journal-") as tmp:
        disk = Path(tmp) / "root.img"
        shutil.copyfile(args.root, disk)
        try:
            with Machine(args.iso, disk) as vm:
                vm.boot()
                vm.run("echo secretword")
                time.sleep(5)
                text = vm.run(f"cat {LOG}")
                check("the start of the servers is in it", text.count("=== start") == 1 and "boot_display: stage ok FS" in text and "init: ready exosh" in text, text)
                check("a first start is not a bad stop", WRONG not in text, text)
                check("what is typed is not in it", "secretword" not in text and "s e c r e t" not in text, text)
            # `close` cuts the power.
            with Machine(args.iso, disk) as vm:
                vm.boot()
                time.sleep(4)
                text = vm.run(f"cat {LOG}")
                check("the messages before the cut are still there", text.count("=== start") == 2, text)
                check("the bad stop is told", text.count(WRONG) >= 1, text)
                vm.start("poweroff")
                check("poweroff switches the machine off", vm.proc.wait(30) == 0)
            with Machine(args.iso, disk) as vm:
                vm.boot()
                time.sleep(4)
                text = vm.run(f"cat {LOG}")
                check("a proper stop is recognised", "=== clean stop ===" in text and WRONG not in text.split("=== clean stop ===")[-1], text)
                owner = vm.run(f"find {LOG} -type f")
                vm.start("reboot")
                check("reboot restarts it", vm.proc.wait(30) == 0)  # QEMU ends instead of restarting
                check("one file", owner.strip().endswith(LOG), owner)
        except (GuestError, OSError, subprocess.TimeoutExpired) as err:
            check("the machine answers", False, repr(err))
    print(f"journal: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
