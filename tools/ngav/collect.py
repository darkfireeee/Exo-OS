#!/usr/bin/env python3
"""Real traces of Exo-OS, for the model of ExoShield (`tools/ngav/README.md`).

    python3 tools/ngav/collect.py --iso ISO --disk DISK --seconds 60 --machines 3 >> tools/ngav/traces.csv

Each example is one command that has run in the system, good or bad, of any size (`tests/exo-compliance/src/ngav.rs`), with what
the kernel has counted for it (`exo shield activity`). Nothing is made up here.
"""
from __future__ import annotations

import argparse
import re
import shutil
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts/qemu"))
from guest import GuestError, Machine  # noqa: E402

NAME_IT = "N='/bin/exo-compliance-runner --sec-helper ngav'"
RUN = "$N"
COLUMNS = ("folders", "start", "read", "read_kib", "make", "change", "spoil", "convert", "noise", "remove", "rename", "send_kib", "connect", "erase")
LOST = ("spoil", "convert", "noise", "erase")
ROUND = "a b c d e f g h i j k l m n o p q r s t u v"
# There are more than enough of the ordinary ones: one round out of this many.
ORDINARY_EACH = 4
# What people type, on the same files: it is good, whatever it does.
ORDINARY = (
    "cp -r {f} {g}", "/bin/cp -r {f} {g}2", "/bin/cat {f}/*/* > {g}.all", "/bin/wc {f}/*/*", "/bin/grep -r letter {f}", "/bin/find {f}", "/bin/sort {g}.all > {g}.sorted",
    "/bin/sha256sum {f}/*/*", "/bin/mv {g}2 {g}3", "/bin/rm -r {g}3", "/bin/touch {f}/*/*", "/bin/sed -i s/hours/days/ {f}/letters/*",
)


def rows_of(out: str) -> dict[int, tuple[float, list[int]]]:
    """What `exo shield activity` shows: the age in seconds and the counts of each command."""
    rows = {}
    for line in out.splitlines():
        # Without a name if it has ended before anybody asked.
        found = re.match(r"\s*(\d+)\s(?:.*\s)?(\d+\.\d)\s+((?:\d+\s+){13}\d+)$", line)
        if found:
            rows.setdefault(int(found[1]), (float(found[2]), [int(word) for word in found[3].split()]))
    return rows


def collect(iso: Path, disk: Path, until: float, seen: list[str], number: int, extra: tuple[str, ...]) -> None:
    with tempfile.TemporaryDirectory(prefix="exo-traces-") as tmp:
        copy = Path(tmp) / "disk.img"
        shutil.copyfile(disk, copy)
        try:
            with Machine(iso, copy, smp=1, extra=("-cpu", "max", *extra)) as vm:
                vm.boot()
                vm.run(NAME_IT)
                vm.run(f"{RUN} sink . &")
                turn, known = 0, set()
                while time.time() < until:
                    folder = f"/home/t{turn}"
                    turn += 1
                    vm.run(f"mkdir {folder}")
                    out = vm.run(f"for i in {ROUND}; do {RUN} prepare {folder}/$i; {RUN} random {folder}/$i; done", 300)
                    labels = {int(pid): (label, name) for pid, label, name in re.findall(r"ngav-label (\d+) (good|bad) ([a-z -]+?)\s*$", out, re.M)}
                    for command in ORDINARY if turn % ORDINARY_EACH == 1 else ():
                        vm.run(command.format(f=f"{folder}/a", g=f"{folder}/again"), 60)
                    shield = vm.run("exo shield")
                    held = {int(pid) for pid in re.findall(r"ago\s+(\d+) .*(?:HELD|exo shield end)", shield)}
                    for pid, (age, counts) in rows_of(vm.run("exo shield activity")).items():
                        if pid in known:
                            continue
                        known.add(pid)
                        # `prepare` is never held: the line of this one was lost on a busy console.
                        label, name = labels.get(pid, ("bad", "held") if pid in held else ("good", "ordinary"))
                        if name == "after-a-long-day" and not any(counts[COLUMNS.index(lost)] for lost in LOST):
                            # Held before its attack: all that it has done is an honest day.
                            label, name = "good", "a long day"
                        seen.append(",".join(map(str, (label, name, int(pid in held), age, *counts))))
                    for pid in held:
                        vm.run(f"exo shield end {pid}")
                    vm.run(f"rm -r {folder}", 60)
        except GuestError as err:
            print(f"machine {number}: {err}", file=sys.stderr)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, required=True)
    ap.add_argument("--disk", type=Path, required=True)
    ap.add_argument("--seconds", type=float, default=60)
    ap.add_argument("--machines", type=int, default=3)
    args = ap.parse_args()
    seen: list[str] = []
    until = time.time() + args.seconds
    work = [threading.Thread(target=collect, args=(args.iso, args.disk, until, seen, i, ())) for i in range(args.machines)]
    for thread in work:
        thread.start()
    for thread in work:
        thread.join()
    print("\n".join(seen))
    print(f"{len(seen)} examples", file=sys.stderr)
    return 0 if seen else 1


if __name__ == "__main__":
    sys.exit(main())
