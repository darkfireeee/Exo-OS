#!/usr/bin/env python3
"""Machines of several sizes: all the memory is there, and it works.

Below 4 GiB, a PC leaves a hole for its devices: the memory that is missing there comes back above. The kernel
sees all of it, a program larger than all the low memory keeps each of its pages, forks, and gives them back
(attack VAR-37), and the machine survives an ExoPhoenix switch with such memory in use.

  python3 scripts/qemu/run_memory_check.py --iso target/verify/compat.iso --disk target/verify/compat-disk.img
"""

import argparse
import re
import shutil
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from guest import GuestError, Machine

MIB = 1 << 20
UNITS = {"M": MIB, "G": MIB << 10}


def seen_by(vm: Machine) -> int:
    """The memory of the machine, as its kernel counts it."""
    vm.run("/bin/exo-compliance-runner --sec-helper memory-size", 60)
    return max((int(size) for size in re.findall(rb"memory: (\d+) bytes", vm.log())), default=0)


def check(name: str, ok: bool, detail: object = "") -> bool:
    print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {str(detail)[-500:]}'}", flush=True)
    return ok


def counts(size: str, iso: Path, root: Path, work: Path, large: bool = False) -> bool:
    """Starts a machine of this size. With `large`, also runs the attack and the switch."""
    disk = work / f"{size}.img"
    shutil.copyfile(root, disk)
    given = int(size[:-1]) * UNITS[size[-1]]
    # This computer only has to give what the machine uses.
    memory = ("-object", f"memory-backend-ram,id=memory,size={size},reserve=off", "-machine", "memory-backend=memory")
    try:
        with Machine(iso, disk, mem=size, extra=("-cpu", "max", *memory)) as vm:
            vm.boot()
            seen = seen_by(vm)
            # The kernel and the disk in memory take 160 MiB, the table of pages and the firmware 1 %.
            ok = check(f"{size}: all the memory is there", given * 0.99 - 176 * MIB < seen <= given, f"{seen >> 20} MiB")
            if large:
                out = vm.run("/bin/exo-compliance-runner --sec-helper sec-tier VAR-37; echo status $?", 300)
                ok &= check(f"{size}: a program larger than the low memory", "status 0" in out, out)
                out = vm.run("exo phoenix switch", 120)
                ok &= check(f"{size}: ExoPhoenix switch", "switch completed" in out, out)
                ok &= check(f"{size}: nothing is lost after the switch", seen_by(vm) == seen, seen)
            return ok & check(f"{size}: the machine still answers", "up " in (out := vm.run("uptime")), out)
    except (GuestError, OSError) as err:
        return check(size, False, err)
    finally:
        disk.unlink(missing_ok=True)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, required=True)
    ap.add_argument("--disk", type=Path, required=True, help="root filesystem image, with the attacks")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="exo-memory-") as tmp:
        work = Path(tmp)
        # 3 GiB: only one is above 4 GiB, as large as the hole.
        with ThreadPoolExecutor(2) as pool:
            others = list(pool.map(lambda size: counts(size, args.iso, args.disk, work), ("512M", "3G", "64G")))
        ok = all([*others, counts("6G", args.iso, args.disk, work, large=True)])
    print(f"memory: {'PASS' if ok else 'FAILED'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
