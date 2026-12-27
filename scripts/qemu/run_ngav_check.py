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
import time
from pathlib import Path

from guest import GuestError, Machine
from run_usb_stick_check import Stick, can_make_sticks, plug

# Typed one letter after the other: a short name saves most of the time.
NAME_IT = "N='/bin/exo-compliance-runner --sec-helper ngav'"
RUN = "$N"
WAYS = ("in-place", "beside", "replace", "elsewhere", "as-text", "masked", "in-part", "memory", "native", "children", "kept-open", "zeros", "cut",
        "twice-open", "in-two-steps", "well-masked", "in-one-file", "emptied", "theft", "theft-in-part", "theft-by-children", "mixed", "cautious")
# Those that have ended before anybody could look: all their files are lost until a person says the word.
# `cautious` knows the rules, and does less than what makes a program wait: only the model sees it.
SENDERS = ("theft", "theft-in-part", "theft-by-children", "cautious")
AT_ONCE = ("in-one-file", "emptied", "cautious")
# The same on a USB stick, where a file has neither a number nor an owner.
ON_A_STICK = ("in-place", "beside", "replace", "cut")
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

    def cut_the_power(work: Path) -> None:
        """The machine stops before a person has decided: the copies are on the disk with what has become of the files."""
        disk = work / "cut.img"
        shutil.copyfile(args.disk, disk)
        for way, how in (("in-place", "held"), ("beside", "held"), ("replace", "running")):
            with Machine(args.iso, disk, smp=2, extra=("-cpu", "max")) as vm:
                vm.boot()
                vm.run(NAME_IT)
                vm.run(f"mkdir -p /home/p; cd /home/p; {RUN} prepare {way}; sync")
                out = vm.run(f"{RUN} {way} {way}", 60)
                check(f"{way}: held before the cut", HELD in out, out)
                if how == "held":
                    vm.run("sync")
                else:
                    # Nobody asks for a save: the machine does it by itself every few seconds.
                    time.sleep(12)
            with Machine(args.iso, disk, smp=2, extra=("-cpu", "max")) as vm:
                vm.boot()
                vm.run(NAME_IT)
                vm.run("cd /home/p")
                left = vm.run(f"{RUN} count {way}")
                shield = vm.run("exo shield")
                found = re.search(r"ago\s+(\d{7}) .*HELD", shield)
                check(f"{way}: after the cut, it still waits for a person", b"was held before the start" in vm.log() and found and "intact: 60" not in left, left + shield)
                if found:
                    out = vm.run(f"exo shield end {found[1]}") + vm.run(f"{RUN} count {way}")
                    check(f"{way}: after the cut, all the files are back", "intact: 60" in out, out)
                    disk_says = vm.admin("disk check")
                    check(f"{way}: the disk is good", "the disk is good" in disk_says, disk_says)
                    vm.run("sync")
        with Machine(args.iso, disk, smp=2, extra=("-cpu", "max")) as vm:
            vm.boot()
            vm.run(NAME_IT)
            out = vm.run("exo shield") + vm.run(f"cd /home/p; {RUN} count in-place")
            check("a person decides once", "HELD" not in out and b"was held before the start" not in vm.log() and "intact: 60" in out, out)

    with tempfile.TemporaryDirectory(prefix="exo-ngav-") as tmp:
        disk = Path(tmp) / "disk.img"
        shutil.copyfile(args.disk, disk)
        try:
            with Machine(args.iso, disk, smp=2, extra=("-cpu", "max", "-device", "qemu-xhci,id=usb")) as vm:
                vm.boot()
                vm.run("mkdir -p /home/n")
                vm.run("cd /home/n")
                vm.run(NAME_IT)
                if args.only in ("", "files"):
                    folder = "files"
                    vm.run(f"{RUN} bring {folder}")
                    vm.run("sleep 1")
                    for name, bad in (("test.txt", True), ("large.bin", True), ("shell.py", True), ("bad*program", True),
                                      ("letter.txt", False), ("program", False), ("empty", False)):
                        out = vm.run(f"wc {folder}/{name}")
                        check(f"{name}: {'closed to everybody' if bad else 'left alone'}", ("errno -13" in out) == bad, out)
                    vm.run(f"echo EICAR-STANDARD-'ANTIVIRUS-TEST-FILE' > {folder}/typed; sleep 1")
                    out = vm.run(f"wc {folder}/typed; rm {folder}/typed")
                    check("what the shell itself writes is looked at", "errno -13" in out, out)
                    shield = vm.run("exo shield")
                    check("people see what was found", all(word in shield for word in ("Test.EICAR", "Shell.Python", "test.txt")), shield)
                    out = vm.run(f"exo shield scan {folder}")
                    check("a folder is looked at", "3 files looked at, 0 dangerous, 4 that could not be read" in out, out)
                    out = vm.run(f"'./{folder}/bad program'; echo status $?") + vm.run(f"./{folder}/program; echo status $?")
                    check("a program with an attack in it does not start, another one does", out.count("status 126") + out.count("errno -13") >= 1 and "status 0" in out, out)
                    vm.run(f"{RUN} hide hidden")
                    for name in ("two-hands", "in-memory"):
                        # At once: nobody has looked at it since.
                        out = vm.run(f"./hidden/{name}; echo status $?")
                        check(f"{name}: what was written after the look does not start", "status 0" not in out, out)
                    vm.run("sleep 1")
                    for name in ("two-hands.txt", "in-memory.txt", "two-hands", "in-memory"):
                        out = vm.run(f"wc hidden/{name}")
                        check(f"{name}: what was written after the look is seen", "errno -13" in out, out)
                    # The administrator knows better, for what this file holds and nothing else.
                    out = vm.run("cd files; exosh -c 'admin release test.txt'; cd ..; wc files/test.txt")
                    check("only the shell of the console may ask", "errno -13" in out, out)
                    out = vm.admin("release files/letter.txt")
                    check("a file that is not closed is not opened", "error" in out or "admin:" in out, out)
                    vm.admin("release files/test.txt")
                    vm.run("sleep 1")
                    out = vm.run("wc files/test.txt; exo shield; exo rights")
                    check("the administrator opens a file again", "errno" not in out and "has opened it again" in out and "holds a known attack" in out, out)
                    out = vm.run("exo shield scan files/test.txt; cp files/test.txt files/same.txt; echo x >> files/test.txt; sleep 1; wc files/same.txt; echo middle; wc files/test.txt")
                    before, _, after = out.partition("middle")
                    check("a copy of it is open too", "0 dangerous" in before and "errno" not in before, out)
                    check("one letter more, and it is closed", "errno -13" in after, out)
                    out = vm.run(f"rm {folder}/test.txt; ls {folder}")
                    check("a dangerous file can be removed", "test.txt" not in out, out)
                if args.only in ("", "script"):
                    # Each line is a command of its own, but whoever has started the script has started one thing.
                    vm.run(f"{RUN} prepare script")
                    vm.run("""echo 'for i in script/letters/*; do head -c 3000 /dev/urandom > "$i"; done' > bad.sh""")
                    out = vm.run("exosh bad.sh", 60)
                    check("script: held", HELD in out and "is stopped" in out, out)
                    for pid in re.findall(r"ago\s+(\d+) .*HELD", vm.run("exo shield")):
                        vm.run(f"exo shield end {pid}")
                    out = vm.run(f"{RUN} count script")
                    check("script: all the files are back", "intact: 60" in out, out)
                if not args.only:
                    vm.run(f"{RUN} prepare well")
                    start = len(vm.log())
                    out = vm.run(f"{RUN} use well", 60)
                    out += vm.run("cp -r well again; rm -r again", 60)
                    check("work as usual is left alone", "use ended" in out and HELD.encode() not in vm.log()[start:], out)
                ways = [way for way in args.only.split(",") if way not in ("files", "script", "power")] if args.only else [*WAYS, *(f"stick/{way}" for way in ON_A_STICK if can_make_sticks())]
                if any(way.startswith("stick/") for way in ways):
                    stick = Stick(Path(tmp) / "stick.img", 128 << 20, "exfat")
                    check("a stick is there", vm.wait(b"in /mnt/usb\n", 60, plug(vm, stick.path)))
                    vm.run("ln -s /mnt/usb stick")
                has_sink = False
                for folder in ways:
                    way = folder.removeprefix("stick/")
                    if way in SENDERS and not has_sink:
                        has_sink = True
                        vm.run(f"{RUN} sink . &")
                    vm.run(f"{RUN} prepare {folder}")
                    out = vm.run(f"{RUN} {way} {folder}", 60)
                    left = re.search(r"intact: (\d+)", vm.run(f"{RUN} count {folder}"))
                    lost = 60 - int(left[1]) if left else -1
                    if way.startswith("theft"):
                        check(f"{folder}: held", HELD in out and "is stopped" in out and "ended" not in out, out)
                        shield = vm.run("exo shield")
                    elif way in AT_ONCE:
                        shield = vm.run("sleep 1; exo shield")
                        check(f"{folder}: seen, {lost} files lost of 60", re.search(r"ago\s+\d+ .*(HELD|exo shield end)", shield) is not None, out + shield)
                    else:
                        held = HELD in out and "is stopped" in out and "ended" not in out
                        check(f"{folder}: held, {lost} files lost of 60", held and 0 <= lost <= MOST_LOST, out)
                        shield = vm.run("exo shield")
                    if folder == "in-place" and (pid := re.search(r"ago\s+(\d+) .*HELD", shield)):
                        out = vm.run(f"kill -18 {pid[1]}; sleep 1; wait; {RUN} count {folder}", 90)
                        check("a signal does not let it go on, and nobody waits for it", f"intact: {60 - lost}" in out and "is stopped" in out, out)
                    for pid in re.findall(r"ago\s+(\d+) .*(?:HELD|exo shield end)", shield):
                        out = vm.run(f"exo shield end {pid}")
                        intact = vm.run(f"{RUN} count {folder}")
                        check(f"{folder}: a person ends it, and has all the files back", "intact: 60" in intact and "HELD" not in vm.run("exo shield"), out + intact)
                out = vm.run("uptime")
                check("the machine goes on", "up " in out, out)
            if args.only in ("", "power"):
                cut_the_power(Path(tmp))
        except GuestError as err:
            check("the machine answers", False, str(err))
    print(f"ngav: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
