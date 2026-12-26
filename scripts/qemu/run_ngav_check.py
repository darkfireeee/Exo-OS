#!/usr/bin/env python3
"""ExoShield against programs that take the files of a person hostage, each in its own way, and against work as usual.

    python3 scripts/qemu/run_ngav_check.py --iso ISO --disk DISK [--only in-place]

The attacks only use the rights of whoever starts them (`tests/exo-compliance/src/ngav.rs`): the kernel refuses them nothing.
Each one has 60 files before it. It must be held while nearly all of them are still good, and the machine goes on.
"""
from __future__ import annotations

import argparse
import re
import shutil
import sys
import tempfile
from pathlib import Path

from guest import GuestError, Machine

RUN = "/bin/exo-compliance-runner --sec-helper ngav"
WAYS = ("in-place", "beside", "replace", "elsewhere", "as-text", "masked", "in-part", "memory", "native", "children", "kept-open", "zeros", "cut")
# Six are lost before anybody looks, and a few while it does.
MOST_LOST = 14
HELD = "is held and waits for you"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, required=True)
    ap.add_argument("--disk", type=Path, required=True)
    ap.add_argument("--only", default="", help="attacks, separated by commas")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {detail[-500:]}'}", flush=True)

    with tempfile.TemporaryDirectory(prefix="exo-ngav-") as tmp:
        disk = Path(tmp) / "disk.img"
        shutil.copyfile(args.disk, disk)
        try:
            with Machine(args.iso, disk, smp=2, extra=("-cpu", "max")) as vm:
                vm.boot()
                vm.run("mkdir -p /home/n")
                if args.only in ("", "files"):
                    folder = "/home/n/files"
                    vm.run(f"{RUN} bring {folder}")
                    vm.run("sleep 1")
                    for name, bad in (("test.txt", True), ("large.bin", True), ("shell.py", True), ("bad*program", True),
                                      ("letter.txt", False), ("program", False), ("empty", False)):
                        out = vm.run(f"wc {folder}/{name}")
                        check(f"{name}: {'closed to everybody' if bad else 'left alone'}", ("errno -13" in out) == bad, out)
                    shield = vm.run("exo shield")
                    check("people see what was found", all(word in shield for word in ("Test.EICAR", "Shell.Python", "test.txt")), shield)
                    out = vm.run(f"exo shield scan {folder}")
                    check("a folder is looked at", "3 files looked at, 0 dangerous, 4 that could not be read" in out, out)
                    out = vm.run(f"'{folder}/bad program'; echo status $?") + vm.run(f"{folder}/program; echo status $?")
                    check("a program with an attack in it does not start, another one does", out.count("status 126") + out.count("errno -13") >= 1 and "status 0" in out, out)
                    out = vm.run(f"rm {folder}/test.txt; ls {folder}")
                    check("a dangerous file can be removed", "test.txt" not in out, out)
                if not args.only:
                    vm.run(f"{RUN} prepare /home/n/well")
                    start = len(vm.log())
                    out = vm.run(f"{RUN} use /home/n/well", 60)
                    out += vm.run("cp -r /home/n/well /home/n/again; rm -r /home/n/again", 60)
                    check("work as usual is left alone", "use ended" in out and HELD.encode() not in vm.log()[start:], out)
                for way in [way for way in args.only.split(",") if way != "files"] if args.only else WAYS:
                    folder = f"/home/n/{way}"
                    vm.run(f"{RUN} prepare {folder}")
                    out = vm.run(f"{RUN} {way} {folder}", 60)
                    left = re.search(r"intact: (\d+)", vm.run(f"{RUN} count {folder}"))
                    lost = 60 - int(left[1]) if left else -1
                    held = HELD in out and "is stopped" in out and "ended" not in out
                    check(f"{way}: held, {lost} files lost of 60", held and 0 <= lost <= MOST_LOST, out)
                    shield = vm.run("exo shield")
                    for pid in re.findall(r"ago\s+(\d+) .*HELD", shield):
                        out = vm.run(f"exo shield end {pid}")
                        check(f"{way}: a person ends it", "errno" not in out and "HELD" not in vm.run("exo shield"), out)
                out = vm.run("uptime")
                check("the machine goes on", "up " in out, out)
        except GuestError as err:
            check("the machine answers", False, str(err))
    print(f"ngav: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
