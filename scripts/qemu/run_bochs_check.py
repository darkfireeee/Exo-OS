#!/usr/bin/env python3
"""Boots the shipped kernel in Bochs, a second and stricter emulator than QEMU, on an older PC.

The root is on an IDE disk. Files must survive a restart, and an ExoPhoenix switch must work
as in QEMU. Then a USB keyboard: Bochs says when a driver breaks a rule that real devices or
controllers rely on, and QEMU does not.

Usage (needs Bochs 3 with the `rfb` display and `--enable-usb-xhci`, see `bochs.py`):

    BOCHS=/path/to/bochs python3 scripts/qemu/run_bochs_check.py [--iso exo-os.iso] [--rootfs target/iso/exofs-root.img]
"""
from __future__ import annotations

import argparse
import re
import shutil
import sys
import tempfile
import time
from pathlib import Path

from bochs import Bochs, kernel_iso
from guest import REPO, GuestError


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--rootfs", type=Path, default=REPO / "target/iso/exofs-root.img", help="root image")
    ap.add_argument("--smp", type=int, default=1)
    ap.add_argument("--attack", type=Path, nargs=2, metavar=("ISO", "DISK"), help="images of the `compat` profile: runs VAR-30")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {detail[-300:]}'}", flush=True)

    with tempfile.TemporaryDirectory(prefix="exo-bochs-check-") as tmp:
        iso, disk = kernel_iso(args.iso, Path(tmp) / "kernel.iso"), Path(tmp) / "root.img"
        shutil.copyfile(args.rootfs, disk)
        try:
            with Bochs(iso, disk, smp=args.smp) as vm:
                vm.boot()
                check("the root is found on the IDE disk", b"root disk: IDE" in vm.log())
                original = vm.run("wc /bin/wc")
                vm.run("cp /bin/wc /home/user/before")
                out = vm.admin("switch")
                check("ExoPhoenix switch", "switch completed" in out, out)
                vm.run("cp /home/user/before /home/user/after")
                out = vm.run("sync")
                check("sync", "errno" not in out, out)
            with Bochs(iso, disk, smp=args.smp) as vm:
                vm.boot()
                for name in ("before", "after"):
                    out = vm.run(f"wc /home/user/{name}")
                    check(f"file written {name} the switch is there after a restart", out == original, out)
            with Bochs(iso, disk, smp=args.smp, config="usb_xhci: enabled=1, port3=keyboard") as vm:
                vm.boot()
                vm.wait(b"usb_server: keyboard", 60)
                out = vm.run("uptime")
                check("USB keyboard", "up " in out, out)
                out = vm.admin("switch")
                check("USB keyboard after an ExoPhoenix switch", "switch completed" in out and "up " in vm.run("uptime"), out)
                complaints = vm.complaints("XHCI", "USBHID")
                check("no rule of USB is broken", not complaints, "\n".join(complaints))
                vm.start("poweroff")
                vm.wait(b"init_server: the machine stops", 60)
                for _ in range(120):
                    if vm.proc.poll() is not None:
                        break
                    time.sleep(1)
                check("poweroff switches the machine off", vm.proc.poll() is not None, "still running")
            if args.attack:
                iso = kernel_iso(args.attack[0], Path(tmp) / "attack.iso")
                shutil.copyfile(args.attack[1], disk)
                with Bochs(iso, disk, smp=2) as vm:
                    vm.boot()
                    out = vm.run("/bin/exo-compliance-runner --sec-helper sec-tier VAR-30", 480)
                    seen = re.search(r"programs seen on processors \[([^]]+)\]", out)
                    check("programs on two processors, and none disturbs another", seen and {"0", "1"} <= set(re.findall(r"\d+", seen[1])), out)
        except GuestError as err:
            check("the machine answers", False, str(err))
    print(f"bochs: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
