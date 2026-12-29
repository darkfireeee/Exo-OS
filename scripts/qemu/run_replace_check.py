#!/usr/bin/env python3
"""The spare kernel (`kernel/src/exophoenix/spare.rs`), on the kernel that is delivered: nothing in it helps this bench.

The processor is sent again and again to the address 0 while it runs the kernel, from outside. After sixty faults in two seconds
nothing can be done for this kernel any more, and its untouched copy takes its place. Then:

  - a file that was on the disk is there, new programs run, and all the processors work;
  - what had just been written, and was not on the disk yet, is there as well: contents, names, removals;
  - programs go on: one of them looks at all that it has (registers, memory, threads, a child, files, signals, the time) again and
    again, through several kernels, and finds no difference (`tests/exo-compliance/src/survivor.rs`);
  - if the kernel that leaves meets a fault while it writes this down, it gives its place all the same;
  - it works from any processor, and several times, even with an interrupt that nothing holds back (NMI) still to come;
  - a copy that is damaged is not used: the machine starts again as a whole, and says why;
  - nothing can write in the copy, by any address that the kernel has.

    python3 scripts/qemu/run_replace_check.py --iso exo-os.iso --disk target/iso/exofs-root.img \\
        --kernel target/x86_64-unknown-none/release/exo-os-kernel \\
        [--rootfs target/rootfs-pure-staging --runner target/exofs-rootfs/bin/exo-compliance-runner]
"""
from __future__ import annotations

import argparse
import bisect
import random
import re
import shutil
import sys
import tempfile
import time
from pathlib import Path

from guest import GuestError, Machine, slide_of, symbols
from run_fault_campaign import CS, REPLACED, RIP, Gdb
from run_kernel_place_check import rewritable
from run_storage_check import make_disk

AGAIN = "la machine redémarre : pas de noyau de rechange intact"
HOPELESS = "-> arrêt, ".encode()
MOST_FAULTS = 400
# Of the person at the console, who has no right anywhere else.
HOME = "/home/user"


class Bench:
    def __init__(self, args: argparse.Namespace, work: Path) -> None:
        self.args, self.work, self.failed = args, work, 0

    def check(self, name: str, ok: bool, detail: object = "") -> None:
        self.failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {str(detail)[-900:]}'}", flush=True)

    def address(self, name: str) -> int:
        return next(at for symbol, at in symbols(self.args.kernel).items() if symbol.endswith(name))

    def machine(self, name: str, smp: int, root: Path | None = None) -> tuple[Machine, Path]:
        disk, gdb = self.work / f"{name}.img", self.work / f"{name}.gdb"
        shutil.copyfile(root or self.args.disk, disk)
        return Machine(self.args.iso, disk, smp=smp, extra=("-gdb", f"unix:{gdb},server=on,wait=off")), gdb

    def break_down(self, vm: Machine, gdb: Gdb, cpu: int, end: str, late: int | None = None, with_a_fault: bool = False) -> bool:
        """Faults on this processor, one after the other, until the kernel says `end`. Once the first processor is at `late`, that
        it gets to in an NMI, another NMI comes for everybody, or one more fault for this processor."""
        start = len(vm.log())
        if late:
            gdb.stop()
            gdb.ask(f"Z1,{late:x},1")
            gdb.go_on()
        try:
            for _ in range(MOST_FAULTS):
                gdb.stop()
                has_given_up = HOPELESS in vm.log()[start:]
                if late:
                    gdb.look_at(0)
                    if gdb.registers()[RIP] == late:
                        gdb.set_register(RIP, 0) if with_a_fault else vm.monitor("nmi")
                        gdb.ask(f"z1,{late:x},1")
                        late = None
                if not has_given_up:
                    gdb.look_at(cpu)
                    if not gdb.registers()[CS] & 3:
                        gdb.set_register(RIP, 0)
                gdb.go_on()
                if has_given_up and not late:
                    break
                time.sleep(0.005)
        except OSError:
            # The machine starts again as a whole: the emulator stops there.
            pass
        return not late and vm.wait(end.encode(), 10, start)

    def give_up(self, vm: Machine, gdb: Gdb, cpu: int, rng: random.Random) -> str | None:
        """This processor finds that the code of the kernel cannot be repaired, wherever it is in the kernel. Returns where. Not at a
        door: a program that is entering has not said yet where it was, and the emulator likes to stop there."""
        table = sorted((at, name) for name, at in symbols(self.args.kernel).items())
        doors = range(self.address("__entry_text_start"), self.address("__entry_text_end"))
        wanted = self.address("vote::give_this_kernel_up")
        gdb.stop()
        slide = slide_of(vm.monitor("info registers"), self.args.kernel)
        gdb.go_on()
        for _ in range(400):
            gdb.stop()
            gdb.look_at(cpu)
            registers = gdb.registers()
            at = registers[RIP] - slide
            name = "" if registers[CS] & 3 else table[bisect.bisect(table, (at, "~")) - 1][1]
            is_there = name and at not in doors and not name.startswith("work_of_")
            if is_there:
                gdb.set_register(RIP, slide + wanted)
            gdb.go_on()
            if is_there:
                return name
            time.sleep(0.003 + rng.random() / 200)
        return None

    def programs(self) -> None:
        """A program and its child, through two kernels."""
        if not self.args.runner:
            print("SKIP  programs go on: no --runner", flush=True)
            return
        # The system that is delivered, with one more program.
        root, disk = self.work / "root", self.work / "programs.img"
        shutil.copytree(self.args.rootfs, root, symlinks=True)
        shutil.copy2(self.args.runner, root / "bin")
        make_disk(root, disk, {}, 128 << 20)
        for smp in (2, 4):
            rng = random.Random(smp)
            vm, path = self.machine(f"programs{smp}", smp, disk)
            with vm:
                vm.boot()
                begin = len(vm.log())
                vm.run(f"/bin/exo-compliance-runner --sec-helper survivor {HOME}/survivor.txt 1000 &")
                self.check(f"{smp} processors: a program and its child work", vm.wait(b"survivor: ready", 60, begin), vm.log()[-600:])
                gdb = Gdb(path)
                gdb.ask("?")
                gdb.go_on()
                for turn in (1, 2):
                    time.sleep(1 + rng.random())
                    is_early = b"survivor: all" not in vm.log()[begin:]
                    start = len(vm.log())
                    place = self.give_up(vm, gdb, rng.randrange(smp), rng)
                    is_back = vm.wait(b"service graph booted", 180, start)
                    said = vm.log()[start:].decode("utf-8", "replace")
                    is_kept = "2 programmes repris" in said
                    self.check(f"{smp} processors: kernel {turn + 1} has both, the former one has stopped in {place}", is_early and is_back and is_kept, said[-900:])
                ends = (b"survivor: all is right", b"survivor: WRONG")
                until = time.time() + 180
                while time.time() < until and not any(end in vm.log()[begin:] for end in ends):
                    time.sleep(1)
                verdict = re.findall(r"survivor: ([^\r\n]*)", vm.log()[begin:].decode("utf-8", "replace"))
                self.check(f"{smp} processors: they find all that they had", any(said.startswith("all is right") for said in verdict), verdict)

    def replaced(self) -> None:
        vm, path = self.machine("replaced", 2)
        with vm:
            vm.boot()
            vm.run(f"echo written before > {HOME}/kept; sync")
            gdb = Gdb(path)
            gdb.ask("?")
            gdb.go_on()
            places = []
            for turn, (cpu, place) in enumerate(((0, None), (1, "ipi::stop_the_others"), (1, None), (0, "heritage::files::write")), 1):
                cut = place == "heritage::files::write"
                gdb.stop()
                places.append(slide_of(vm.monitor("info registers"), self.args.kernel))
                gdb.go_on()
                late = places[-1] + self.address(place) if place else None
                # Nothing of this is on the disk when the kernel stops: it saves every few seconds.
                vm.run(f"sync; cp /bin/wc {HOME}/large{turn}; echo not saved > {HOME}/new{turn}; mv {HOME}/new{turn} {HOME}/named{turn}; rm {HOME}/turn")
                start = len(vm.log())
                what = f"from the processor {cpu}{', with a fault while it writes' if cut else ', with an NMI to come' if late else ''}"
                self.check(f"turn {turn}: the kernel gives its place, {what}", self.break_down(vm, gdb, cpu, REPLACED, late, cut), vm.log()[-900:])
                is_back = vm.wait(b"service graph booted", 180, start)
                after = vm.log()[start:].decode("utf-8", "replace")
                self.check(f"turn {turn}: the servers are back", is_back, after)
                if not is_back:
                    return
                time.sleep(1)
                names = vm.run(f"ls {HOME}").split()
                kept = vm.run(f"cat {HOME}/kept; echo {turn} > {HOME}/turn; cat {HOME}/turn")
                self.check(f"turn {turn}: the files are there, and can be written", "written before" in kept and f"\n{turn}" in kept, kept)
                if not cut:
                    unsaved = vm.run(f"cat {HOME}/named{turn}") + vm.run(f"wc {HOME}/large{turn}") + vm.run("wc /bin/wc")
                    # Lines, words and bytes of the copy, then those of what was copied.
                    counts = re.findall(r"(\d+) (\d+) (\d+)", unsaved)
                    is_the_same = len(counts) == 2 and counts[0] == counts[1]
                    is_there = "not saved" in unsaved and is_the_same and not {f"new{turn}", "turn"} & set(names)
                    self.check(f"turn {turn}: so is what the disk did not have yet", is_there and "repris du noyau" in after, f"{unsaved} {names} {after[-600:]}")
                # One that waits for its start has no interrupt table.
                tables = re.findall(r"IDT= *([0-9a-f]+)", vm.monitor("info registers -a"))
                self.check(f"turn {turn}: both processors work for it", len(tables) == 2 and len(set(tables)) == 1 and int(tables[0], 16) >> 47 != 0, tables)
                if took := re.search(r"en marche (\d+) ms", after):
                    print(f"      the new kernel runs {took[1]} ms after the fault, in this emulator")
            self.check("each kernel is somewhere else", len(set(places)) == len(places), places)
            gdb.stop()
            image = self.address("spare::SPARE")
            tables = vm.monitor("info tlb")
            start = image + self.offset_of_the_image()
            bad = rewritable(tables, start, start + 4 * 1024 * 1024)
            self.check("nobody can write in the copy", not bad and "ffff" in tables, bad)
            gdb.go_on()

    def offset_of_the_image(self) -> int:
        """In `Spare`: the tables, the last steps and their stack, what the loader has told twice, and the note."""
        return 6 * 4096 + 2 * 4096 + 2 * (16 << 10) + 4096

    def damaged(self) -> None:
        vm, path = self.machine("damaged", 2)
        with vm:
            vm.boot()
            gdb = Gdb(path)
            gdb.ask("?")
            slide = slide_of(vm.monitor("info registers"), self.args.kernel)
            image = self.address("spare::SPARE")
            self.check("one bit changes in the copy", gdb.flip(slide + image + self.offset_of_the_image() + 123_456, 3))
            gdb.go_on()
            self.check("a damaged copy is not used: the machine starts again as a whole", self.break_down(vm, gdb, 0, AGAIN), vm.log()[-900:])


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, required=True)
    ap.add_argument("--disk", type=Path, required=True)
    ap.add_argument("--kernel", type=Path, required=True)
    ap.add_argument("--rootfs", type=Path, help="staged root directory of the same system")
    ap.add_argument("--runner", type=Path, help="exo-compliance-runner, that this system does not have")
    ap.add_argument("--only", default="", help="run the cases whose name contains this")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="exo-replace-") as work:
        bench = Bench(args, Path(work))
        for case in (case for case in (bench.replaced, bench.programs, bench.damaged) if args.only in case.__name__):
            try:
                case()
            except (GuestError, OSError) as error:
                bench.check(f"{case.__name__}: the machine works", False, repr(error))
    return bench.failed != 0


if __name__ == "__main__":
    sys.exit(main())
