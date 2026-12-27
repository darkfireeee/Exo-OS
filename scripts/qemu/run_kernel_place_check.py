#!/usr/bin/env python3
"""Where the kernel is, and who sees it, read from outside the machine.

The kernel draws its place at each start. The emulator shows the page tables of each processor:
  - no page can be both written and executed, whoever it belongs to;
  - the code and the constants of the kernel cannot be written by any address: neither by the map of the whole memory;
  - with the tables of the kernel, nothing of the kernel is in the half of the programs;
  - with those of a program, only what the processor needs to enter the kernel is there (Meltdown): a few
    pages, and nothing of the memory of the machine.

The functions of the kernel that have an array look at a guard before they return, and this guard is drawn at each start.

  python3 scripts/qemu/run_kernel_place_check.py --iso exo-os.iso --root target/iso/exofs-root.img \\
      --kernel target/x86_64-unknown-none/release/exo-os-kernel
"""

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from guest import GuestError, Machine, slide_of, symbols

UPPER_HALF, PHYSMAP_END = 0xFFFF_8000_0000_0000, 0xFFFF_C000_0000_0000
REGION, STEP = 0xFFFF_FF80_0000_0000, 2 << 20
# Entry code, interrupt table, data and interrupt stacks of two processors, the stack of the thread.
MAX_VISIBLE, MAX_CODE = 40, 3
# Functions with a guard, at least: about a thousand.
MIN_GUARDED = 500
LINE = re.compile(r"^([0-9a-f]{16}): ([0-9a-f]{16}) (\S+)\s*$", re.M)


def pages(tlb: str) -> list[tuple[int, bool, bool, bool]]:
    """(address, a program may use it, writable, executable) of each page of the active tables."""
    return [(int(at, 16), "U" in rights, "W" in rights, "X" not in rights) for at, _, rights in LINE.findall(tlb)]


def rewritable(tlb: str, start: int, end: int) -> list[str]:
    """Addresses where this part of the memory of the machine can be written. `P`: a page of 2 MiB."""
    size = lambda rights: STEP if "P" in rights else 4096
    return [f"{at} writes to {memory}, code or constants of the kernel" for at, memory, rights in LINE.findall(tlb)
            if "W" in rights and int(memory, 16) < end and int(memory, 16) + size(rights) > start]


def faults(tables: list[tuple[int, bool, bool, bool]], of_a_program: bool) -> list[str]:
    bad = [f"{at:#x} can be written and executed" for at, _, writable, executable in tables if writable and executable]
    hidden = [page for page in tables if not page[1]]
    bad += [f"{at:#x} is the kernel's, in the half of the programs" for at, *_ in hidden if at < UPPER_HALF]
    bad += [f"{at:#x} is open to programs, in the half of the kernel" for at, user, *_ in tables if user and at >= UPPER_HALF]
    if not tables:
        bad.append("the emulator shows no page")
    if of_a_program:
        code = [at for at, _, _, executable in hidden if executable]
        bad += [f"a program has {at:#x}, of the memory of the machine" for at, *_ in hidden if UPPER_HALF <= at < PHYSMAP_END][:3]
        if len(hidden) > MAX_VISIBLE or len(code) > MAX_CODE:
            bad.append(f"a program has {len(hidden)} pages of the kernel, {len(code)} of them code")
    elif not any(executable for *_, executable in hidden):
        bad.append("no code of the kernel: these are not its tables")
    return bad


def look(vm: Machine, constants: tuple[int, int]) -> dict[bool, list[str]]:
    """Faults seen in the tables of the kernel (False) and of a program (True)."""
    seen: dict[bool, list[str]] = {}
    deadline = time.time() + 40
    while len(seen) < 2 and time.time() < deadline:
        vm.monitor("stop")
        for cpu, level in enumerate(re.findall(r"CPL=(\d)", vm.monitor("info registers -a"))):
            of_a_program = level == "3"
            if of_a_program not in seen:
                vm.monitor(f"cpu {cpu}")
                tlb = vm.monitor("info tlb")
                tables = pages(tlb)
                # The kernel starts and ends with the tables of the program: not the ones that are looked for.
                if of_a_program or any(UPPER_HALF <= at < PHYSMAP_END for at, *_ in tables):
                    seen[of_a_program] = faults(tables, of_a_program) + rewritable(tlb, *constants)
        vm.monitor("cont")
        time.sleep(0.05)
    return seen


def guarded(kernel: Path) -> int:
    """How many places of the kernel call the end that nobody comes back from."""
    code = kernel.read_bytes()
    listing = subprocess.run(["readelf", "-SW", kernel], capture_output=True, text=True, check=True).stdout
    start, offset, size = (int(number, 16) for number in re.search(r"\] \.text +PROGBITS +(\w+) (\w+) (\w+)", listing).groups())
    text, end = code[offset:offset + size], symbols(kernel).get("__stack_chk_fail")
    # `call`: E8, and the distance from the next instruction.
    calls = re.finditer(rb"(?=\xe8(.{4}))", text, re.S)
    return sum(start + call.start() + 5 + int.from_bytes(call[1], "little", signed=True) == end for call in calls)


def check(name: str, iso: Path, root: Path, kernel: Path, work: Path, model: str) -> tuple[list[str], int, int]:
    disk = work / "disk.img"
    shutil.copyfile(root, disk)
    with Machine(iso, disk, extra=("-cpu", model)) as vm:
        vm.boot()
        bad = []
        slide = slide_of(vm.monitor("info registers"), kernel)
        if slide % STEP or not REGION <= slide < REGION + (1 << 39) - (1 << 30):
            bad.append(f"the kernel has moved by {slide:#x}")
        # Where it was linked is where it is in the memory of the machine.
        guard = int(vm.monitor(f"xp /1gx {symbols(kernel)['__stack_chk_guard']:#x}").split(":")[1], 16)
        if guard == 0 or guard & 0xFF:
            bad.append(f"the guard of the stacks is {guard:#x}")
        if leaks := re.findall(rb"(?i)[^\n]*ffffff[89a-f][0-9a-f]{9}[^\n]*", vm.log()):
            bad.append(f"the journal says where the kernel is: {leaks[:2]}")
        # A program that never waits, so that a processor is found with its tables.
        vm.start("while true; do x=1; done")
        names = symbols(kernel)
        seen = look(vm, (names["__text_start"], names["__relro_end"]))
        for of_a_program, what in ((False, "the kernel"), (True, "a program")):
            if of_a_program not in seen:
                bad.append(f"no processor was found with the tables of {what}")
            bad += seen.get(of_a_program, [])[:5]
    print(f"{'FAIL' if bad else 'PASS'}  {name}: the kernel moved by {slide:#x}" + "".join(f"\n      {line}" for line in bad), flush=True)
    return bad, slide, guard


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, required=True)
    ap.add_argument("--root", type=Path, required=True, help="root filesystem image")
    ap.add_argument("--kernel", type=Path, required=True, help="the kernel of the image, with its symbols")
    args = ap.parse_args()
    failed, slides, guards = 0, [], []
    if (count := guarded(args.kernel)) < MIN_GUARDED:
        failed += 1
        print(f"FAIL  only {count} functions of the kernel have a guard")
    with tempfile.TemporaryDirectory(prefix="exo-place-") as tmp:
        # The first model has no random generator: only the time since the start differs.
        for name, model in (("old processor", "qemu64"), ("old processor again", "qemu64"),
                            ("Intel processor", "Skylake-Client-v1"), ("everything QEMU has", "max")):
            try:
                bad, slide, guard = check(name, args.iso, args.root, args.kernel, Path(tmp), model)
                slides.append(slide)
                guards.append(guard)
            except GuestError as err:
                bad = [str(err)]
                print(f"FAIL  {name}: {err}", flush=True)
            failed += bool(bad)
    if len(set(slides)) != len(slides):
        failed += 1
        print("FAIL  the same place twice")
    if len(set(guards)) != len(guards):
        failed += 1
        print("FAIL  the same guard twice")
    print(f"kernel place: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
