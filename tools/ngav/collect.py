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

RUN = "/bin/exo-compliance-runner --sec-helper ngav"
COLUMNS = ("folders", "start", "read", "read_kib", "make", "change", "spoil", "convert", "noise", "remove", "rename", "send_kib", "connect", "erase")
ROUND = "a b c d e f g h i j k l"


def rows_of(out: str) -> dict[int, tuple[float, list[int]]]:
    """What `exo shield activity` shows: the age in seconds and the counts of each command."""
    rows = {}
    for line in out.splitlines():
        found = re.match(r"\s*(\d+)\s+\S+\s+([0-9.]+)\s+((?:\d+\s*){14})$", line)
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
                turn, known = 0, set()
                while time.time() < until:
                    folder = f"/home/t{turn}"
                    turn += 1
                    vm.run(f"mkdir {folder}")
                    out = vm.run(f"for i in {ROUND}; do {RUN} prepare {folder}/$i; {RUN} random {folder}/$i; done", 180)
                    labels = {int(pid): (label, name) for pid, label, name in re.findall(r"ngav-label (\d+) (good|bad) ([a-z -]+?)(?: \(failed\))?$", out, re.M)}
                    shield = vm.run("exo shield")
                    held = {int(pid) for pid in re.findall(r"ago\s+(\d+) .*HELD", shield)}
                    for pid, (age, counts) in rows_of(vm.run("exo shield activity")).items():
                        if pid in known:
                            continue
                        known.add(pid)
                        # Held before it could say what it was: only an attack is.
                        label, name = labels.get(pid, ("bad", "held") if pid in held else ("good", "prepare"))
                        seen.append(",".join(map(str, (label, name, age, *counts))))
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
