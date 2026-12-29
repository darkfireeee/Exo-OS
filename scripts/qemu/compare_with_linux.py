#!/usr/bin/env python3
"""The same program on Exo-OS and on Linux, in the same emulated machine: who is faster, and by how much.

`tests/compare/compare.c` only makes system calls, that have the same numbers on both. The emulator counts one nanosecond for
each instruction (`-icount shift=0`), so that the figures are the same at each run and do not depend on this computer. They
say how much work the kernel does, not what a real processor would take: neither its caches nor a real disk are there. With
`--real`, instructions take what they take here, to see how several processors work together.

  apt-get download linux-image-generic && dpkg -x linux-image-*.deb linux      # any kernel with ext4 and virtio built in
  make iso-release rootfs-image EXO_PROFILE=compat
  python3 scripts/qemu/compare_with_linux.py --linux linux/boot/vmlinuz-* --goals

`--goals`: an error if something is slower than what Exo-OS has promised itself (`GOALS`).
"""
from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from guest import REPO, GuestError, Machine

SOURCES = REPO / "tests/compare"
LINE = re.compile(r"cmp: (.+): (\d+) (ns|MiB/s)$")
# `rep movs` is one instruction for a real processor, and one for each byte here.
PROCESSOR = "max,-erms,-fsrm"

# How many times slower than Linux Exo-OS may be, at most. What is not here has no goal yet.
GOALS = {
    "stat": 2.0, "open and close": 2.0, "new file of 4 KiB, then removed": 2.0, "read of 4 KiB already in memory": 2.0,
    "stat in this folder": 2.5, "open and close in this folder": 2.5, "new file in this folder, then removed": 1.0, "list of this folder": 1.0,
    "getpid": 1.0, "sched_yield, nobody else": 1.0, "signal to itself, with its handler": 1.0, "pipe, there and back": 1.0,
    "local socket, there and back": 1.0, "futex, there and back": 1.0, "fork, end and wait": 1.5, "fork, execve, end and wait": 1.5,
}


def build(folder: Path, source: str = "compare") -> Path:
    program = folder / source
    flags = "-O2 -static -nostdlib -nostartfiles -ffreestanding -fno-stack-protector -fno-pic -no-pie -fno-builtin"
    subprocess.run(["gcc", *flags.split(), "-o", program, SOURCES / f"{source}.c"], check=True)
    return program


def initrd(program: Path) -> bytes:
    """A Linux system with one program, that starts first."""
    out = b""
    for number, (name, mode, data, device) in enumerate([("dev", 0o40755, b"", (0, 0)), ("dev/console", 0o20600, b"", (5, 1)),
                                                         ("init", 0o100755, program.read_bytes(), (0, 0)), ("TRAILER!!!", 0, b"", (0, 0))], 1):
        name = name.encode() + b"\0"
        fields = (number, mode, 0, 0, 1, 0, len(data), 0, 0, *device, len(name), 0)
        for part in (b"070701" + b"".join(b"%08x" % field for field in fields) + name, data):
            out += part + b"\0" * (-len(part) % 4)
    return out


def on_linux(args, program: Path, folder: Path, what: str) -> str:
    log, disk, ram = folder / f"linux-{what}.log", folder / f"linux-{what}.img", folder / f"initrd-{what}"
    ram.write_bytes(initrd(program))
    subprocess.run(["mkfs.ext4", "-q", "-F", disk, "512M"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    command = ["qemu-system-x86_64", "-machine", "q35", "-device", "intel-iommu,intremap=off,caching-mode=on", "-smp", str(args.smp), "-m", "2G",
               "-cpu", PROCESSOR, "-display", "none", "-no-reboot", "-serial", f"file:{log}", "-monitor", "none",
               "-drive", f"if=none,file={disk},format=raw,id=d0,cache=writeback", "-device", "virtio-blk-pci,drive=d0", "-kernel", str(args.linux),
               "-initrd", str(ram), "-append", f"console=ttyS0 quiet loglevel=3 panic=-1 {args.append} -- {what}", *clock(args)]
    try:
        subprocess.run(command, timeout=args.limit)
    except subprocess.TimeoutExpired:
        pass
    return log.read_text(errors="replace")


def on_exo(args, program: Path, folder: Path, what: str) -> str:
    disk = folder / f"exo-{what}.img"
    shutil.copyfile(folder / "exo.img", disk)
    with Machine(args.iso, disk, smp=args.smp, extra=("-cpu", PROCESSOR, *clock(args))) as vm:
        vm.boot(300)
        try:
            return vm.run(f"/bin/cmp {what} /root", args.limit)
        except GuestError:
            return vm.log().decode(errors="replace")


def clock(args) -> list[str]:
    return [] if args.real else ["-icount", "shift=0,sleep=off"]


def measures(text: str) -> dict[str, tuple[int, str]]:
    for line in text.splitlines():
        if "FAILED" in line:
            print(line.strip())
    return {found[1]: (int(found[2]), found[3]) for line in text.splitlines() if (found := LINE.search(line.strip()))}


def shown(value: int, unit: str) -> str:
    if unit != "ns":
        return f"{value} {unit}"
    return f"{value / 1e6:.2f} ms" if value >= 1e6 else f"{value / 1e3:.2f} us"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--linux", type=Path, help="vmlinuz; without it, only Exo-OS is measured")
    ap.add_argument("--iso", type=Path, default=REPO / "target/iso/exo-os.iso")
    ap.add_argument("--root", type=Path, default=REPO / "target/exofs-rootfs", help="folder that `make rootfs-image` has filled")
    ap.add_argument("--what", default="single,crowd", help="single, crowd (a folder with many files), several (processors), held (long calls)")
    ap.add_argument("--append", default="", help="for Linux; `pti=on` gives it the same protection as Exo-OS")
    ap.add_argument("--smp", type=int, default=1)
    ap.add_argument("--real", action="store_true", help="do not count instructions")
    ap.add_argument("--limit", type=float, default=300)
    ap.add_argument("--goals", action="store_true")
    args = ap.parse_args()

    late = []
    with tempfile.TemporaryDirectory(prefix="exo-compare-") as temporary:
        folder = Path(temporary)
        program = build(folder)
        root = folder / "root"
        shutil.copytree(args.root, root, symlinks=True)
        shutil.copy(program, root / "bin/cmp")
        subprocess.run(["cargo", "run", "-q", "--locked", "-p", "exofs-mkroot", "--", "--image", folder / "exo.img", "--size", "512M", "--root", root],
                       cwd=REPO, check=True, stdout=subprocess.DEVNULL)
        shutil.rmtree(root)
        for what in args.what.split(","):
            # One after the other in real time: this computer may not have as many processors as both machines together.
            with ThreadPoolExecutor(1 if args.real else 2) as both:
                texts = [both.submit(run, args, program, folder, what) for run in (on_linux if args.linux else lambda *_: "", on_exo)]
                linux, exo = (text.result() for text in texts)
            if what in ("several", "held"):
                print("\n".join(f"{who:6} {line.strip()}" for who, text in (("Linux", linux), ("Exo-OS", exo)) for line in text.splitlines() if "cmp:" in line))
                continue
            linux, exo = measures(linux), measures(exo)
            print(f"\n{what:44}{'Linux':>12}{'Exo-OS':>12}")
            for name, (theirs, unit) in linux.items():
                if name not in exo:
                    print(f"{name:44}{shown(theirs, unit):>12}{'missing':>12}")
                    late.append(name)
                    continue
                ours = exo[name][0]
                ratio = ours / theirs if unit == "ns" else theirs / ours
                goal = GOALS.get(name)
                is_late = goal is not None and ratio > goal
                late += [name] if is_late else []
                verdict = f"{ratio:.1f} times slower" if ratio > 1 else f"{1 / ratio:.1f} times faster"
                print(f"{name:44}{shown(theirs, unit):>12}{shown(ours, unit):>12}  {verdict}{f'   GOAL {goal}' if is_late else ''}")
    if args.goals and late:
        print("\nnot there yet: " + ", ".join(late))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
