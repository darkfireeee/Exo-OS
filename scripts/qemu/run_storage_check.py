#!/usr/bin/env python3
"""Checks ExoFS from the outside, in QEMU: large files, names after a reboot, and power cuts.

The contents are random or real programs, never zeros: ExoFS does not store empty pages, so a
file of zeros proves nothing. Copies are compared on the disk image, byte by byte.

Power cuts: every write and flush of a session is recorded (QEMU `blklogwrites`). For each cut,
the disk is rebuilt with everything written before the last flush and a random part of what
came after, then the system starts on it. The tree must be exactly the one after some step
between the last `sync` that answered and the moment of the cut. A copy in progress may be saved
on its own by the write-back thread: then the file must be the beginning of the right one.

Usage (after `make iso-release`; needs qemu-system-x86):

    python3 scripts/qemu/run_storage_check.py [--iso exo-os.iso] [--bus nvme] [--cuts 12] [--seed 1]
"""
from __future__ import annotations

import argparse
import collections
import os
import random
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from guest import BUSES, REPO, GuestError, Machine, host_tool

ENOTDIR = "errno -20"
LARGE = 45 * 1024 * 1024 + 777  # beyond one kernel allocation (16 MiB)
TIMES = 7  # beyond what the kernel keeps in memory, and beyond half of the memory of the machine
BLOCK = 4096
# (command, tree under /home/user once it is done). `sync` answers when the tree is on the disk.
STEPS = [
    ("mkdir a", {}), ("mkdir b", {}), ("cp /bin/ls f", {"f": "ls"}), ("sync", None),
    ("cp /bin/wc a/x", {"f": "ls", "a/x": "wc"}), ("sync", None),
    ("mv a/x b/x", {"f": "ls", "b/x": "wc"}), ("sync", None),
    ("cp /bin/exosh f", {"f": "exosh", "b/x": "wc"}), ("sync", None),
    ("mv b/x a/x", {"f": "exosh", "a/x": "wc"}), ("sync", None),
    ("cp /bin/ls t", {"f": "exosh", "a/x": "wc", "t": "ls"}),
    ("mv t f", {"f": "ls", "a/x": "wc"}), ("sync", None),
    ("mkdir a/d", {"f": "ls", "a/x": "wc"}),
    ("cp /bin/cat a/d/y", {"f": "ls", "a/x": "wc", "a/d/y": "cat"}), ("sync", None),
    ("mv a/d b/e", {"f": "ls", "a/x": "wc", "b/e/y": "cat"}), ("sync", None),
    ("rm f", {"a/x": "wc", "b/e/y": "cat"}), ("sync", None),
]
# The beginning of any program: nothing says of which one.
EMPTY = "empty"
NAMES = ("f", "t", "a/x", "b/x", "a/d/y", "b/e/y")


def counts(data: bytes) -> tuple[int, int, int]:
    """Same numbers as the `wc` of the guest."""
    return data.count(b"\n"), len(re.findall(rb"[^ \n\r\t]+", data)), len(data)


def wc(vm: Machine, name: str) -> tuple[int, int, int] | str:
    out = vm.run(f"wc {name}")
    found = re.search(r"(\d+) (\d+) (\d+)", out)
    return tuple(map(int, found.groups())) if found else out  # type: ignore[return-value]


def make_disk(rootfs: Path, image: Path, files: dict[str, bytes], size: int) -> None:
    with tempfile.TemporaryDirectory(prefix="exo-root-") as tmp:
        root = Path(tmp) / "root"
        shutil.copytree(rootfs, root, symlinks=True)
        for name, data in files.items():
            (root / "home/user" / name).write_bytes(data)
        subprocess.run([host_tool("exofs-mkroot"), "--image", image, "--size", str(size), "--root", root],
                       check=True, stdout=subprocess.DEVNULL)


# ── Large files ──────────────────────────────────────────────────────────────


def large_files(iso: Path, rootfs: Path, work: Path, bus: str) -> list[str]:
    big = os.urandom(LARGE)
    disk = work / "large.img"
    make_disk(rootfs, disk, {"big": big, "small": os.urandom(5000)}, 512 << 20)
    bad = []

    def expect(vm: Machine, command: str, wanted: str) -> None:
        out = vm.run(command, 90)
        if wanted not in out:
            bad.append(f"{command}: expected {wanted!r}, got {out[-200:]!r}")

    with Machine(iso, disk, bus=bus) as vm:
        vm.boot().run("cd /home/user")
        expect(vm, "dd if=big of=copy bs=1048576 count=100", f"{LARGE} bytes copied")
        # A path through a large file, or `rmdir` on it, only needs to know it is not a directory.
        for command in ("rmdir big", "cat big/x", "mkdir big/x"):
            expect(vm, command, ENOTDIR)
        vm.run("mv copy moved")
        vm.run("sync", 90)
    with Machine(iso, disk, bus=bus) as vm:
        vm.boot().run("cd /home/user")
        if (seen := wc(vm, "moved")) != counts(big):
            bad.append(f"after a reboot: {seen} instead of {counts(big)}")
    # The blocks of a file do not have to follow each other.
    image = disk.read_bytes()
    wanted = collections.Counter(big[at:at + BLOCK].ljust(BLOCK, b"\0") for at in range(0, LARGE, BLOCK))
    seen = collections.Counter(block for at in range(0, len(image), BLOCK) if (block := image[at:at + BLOCK]) in wanted)
    if (missing := sum(seen[block] < 2 * count for block, count in wanted.items())) != 0:
        bad.append(f"{missing} of the {len(wanted)} blocks of a large file are not on the disk twice")
    disk.unlink()
    return bad


def larger_than_the_memory(iso: Path, rootfs: Path, work: Path, bus: str) -> list[str]:
    """A file that the memory cannot hold is written, saved and read again, and the machine goes on meanwhile."""
    big, disk, bad = os.urandom(LARGE), work / "huge.img", []
    make_disk(rootfs, disk, {"big": big}, 1 << 30)
    wanted = (TIMES * big.count(b"\n"), TIMES * LARGE)
    with Machine(iso, disk, bus=bus, mem="1G") as vm:
        vm.boot().run("cd /home/user")
        for command in (f"cat {'big ' * TIMES}> huge", "echo and more > small", "sync"):
            if "errno" in (out := vm.run(command, 400)):
                bad.append(f"{command}: {out[-300:]!r}")
    with Machine(iso, disk, bus=bus, mem="1G") as vm:
        vm.boot().run("cd /home/user")
        seen = re.search(r"(\d+) \d+ (\d+)", out := vm.run("wc huge", 400))
        if seen is None or tuple(map(int, seen.groups())) != wanted:
            bad.append(f"after a reboot: {out[-300:]!r} instead of {wanted}")
        if "and more" not in (out := vm.run("cat small")):
            bad.append(f"a small file: {out[-300:]!r}")
    disk.unlink()
    return bad


def in_its_cage(iso: Path, rootfs: Path, work: Path, bus: str) -> list[str]:
    """The controller only reaches the buffers of the kernel, also when the IOMMU has no simple way to let
    everything through: some processors do not, and their devices were all free."""
    disk, data, bad = work / "cage.img", os.urandom(3 << 20), []
    for iommu in ("", "pt=off"):
        make_disk(rootfs, disk, {"data": data}, 64 << 20)
        with Machine(iso, disk, bus=bus, iommu=iommu) as vm:
            vm.boot().run("cd /home/user")
            if (seen := wc(vm, "data")) != counts(data):
                bad.append(f"{iommu}: {seen}")
            # The controller of SATA is part of the machine, and that of NVMe was put at 0x10.
            where = {"nvme": b"00:10.0", "sata": b"00:1f.2"}[bus]
            log = vm.log()
            if b"tes=1" not in log or b"IOMMU: " + where + b" only reaches the memory of its driver" not in log:
                bad.append(f"{iommu}: the controller is free")
    return bad


# ── Disks of someone else, and disks that break ──────────────────────────────


def other_disks(iso: Path, rootfs: Path, work: Path, bus: str) -> list[str]:
    """ExoFS finds its own disk behind others, and does not change one byte of them."""
    root, bad, others = work / "root.img", [], []
    make_disk(rootfs, root, {}, 64 << 20)
    partitioned = bytearray(os.urandom(8 << 20))  # an MBR, then the data of another system
    partitioned[:512] = bytes(446) + bytes.fromhex("80202100 07 fef8ff 00080000 00380000") + bytes(48) + b"\x55\xaa"
    late = bytes(1000 << 10) + os.urandom(7 << 20)  # nothing in the first sectors
    extra: list[str] = []
    for i, (data, device) in enumerate([(bytes(partitioned), "nvme,serial=a,addr=3"), (late, "nvme,serial=b,addr=4"),
                                        (bytes(partitioned), "ide-hd,bus=ide.1"), (late, "ide-hd,bus=ide.3")]):
        path = work / f"other{i}.img"
        path.write_bytes(data)
        others.append((path, data))
        extra += ["-drive", f"if=none,id=other{i},format=raw,file={path}", "-device", f"{device},drive=other{i}"]
    for turn in ("first boot", "after a reboot"):
        with Machine(iso, root, bus=bus, extra=tuple(extra)) as vm:
            vm.boot().run("cd /home/user")
            if turn == "first boot":
                vm.run("cp /bin/ls kept")
                vm.run("sync")
            elif (seen := wc(vm, "kept")) != counts((rootfs / "bin/ls").read_bytes()):
                bad.append(f"{turn}: {seen}")
    return bad + [f"{path.name} was changed" for path, data in others if path.read_bytes() != data]


def broken_disk(iso: Path, rootfs: Path, work: Path, bus: str) -> list[str]:
    """Every write, then every flush, fails: the user is told, and the machine goes on."""
    bad = []
    for fault in ("write", "flush"):
        root = work / f"{fault}.img"
        make_disk(rootfs, root, {}, 64 << 20)
        with Machine(iso, root, bus=bus, fault=fault) as vm:
            vm.boot().run("cd /home/user")
            vm.run("cp /bin/ls lost", 120)
            if "errno" not in (out := vm.run("sync", 120)):
                bad.append(f"{fault}: `sync` says nothing: {out!r}")
            if "up" not in (out := vm.run("uptime", 60)):
                bad.append(f"{fault}: the machine does not answer any more: {out!r}")
    return bad


# ── Bytes that change on the disk ────────────────────────────────────────────

ROOTS = range(8, 24)  # blocks that say where the lists of the disk are, in turn


def newest_root(image: bytes) -> tuple[list[int], list[int]] | None:
    """The blocks of the lists that the last root leads to: those of the first copy, and those of the second one."""
    best = (0, None)
    for block in ROOTS:
        at = block * BLOCK
        if image[at:at + 8] == b"EXOFS3RT":
            number = struct.unpack_from("<120Q", image, at + 16)
            copies, i = [], 11
            for _ in range(2):
                runs = [number[i + 1 + 2 * k:i + 3 + 2 * k] for k in range(number[i])]
                copies.append([start + k for start, count in runs for k in range(count)])
                i += 1 + 2 * len(runs)
            best = max(best, (number[0], copies), key=lambda one: one[0])
    return best[1]


def damaged_disk(iso: Path, rootfs: Path, work: Path, bus: str) -> list[str]:
    """The start of the disk and one copy of its lists are damaged, then a directory and a file. Everything else comes back,
    and the file is named."""
    disk, bad = work / "damaged.img", []
    files = {f"file{i}": os.urandom(9000 + i) for i in range(12)}
    make_disk(rootfs, disk, files, 64 << 20)

    def look(vm: Machine, turn: str, lost: tuple[str, ...] = ()) -> None:
        for name, data in files.items():
            seen = wc(vm, f"/home/user/{name}")
            if (seen == counts(data)) == (name in lost):
                bad.append(f"{turn}: {name}: {seen}")
        for name in ("ls", "cat", "wc"):
            if (seen := wc(vm, f"/home/user/box/{name}")) != counts((rootfs / "bin" / name).read_bytes()):
                bad.append(f"{turn}: box/{name}: {seen}")

    with Machine(iso, disk, bus=bus) as vm:
        vm.boot().run("cd /home/user")
        vm.run("mkdir box")
        for name in ("ls", "cat", "wc"):
            vm.run(f"cp /bin/{name} box/{name}")
        vm.run("sync")
    # Nothing says where the lists are any more, and each block of the first copy has one wrong byte.
    image = bytearray(disk.read_bytes())
    if (copies := newest_root(image)) is None or not all(copies):
        return ["the root of the disk is not where this check looks for it"]
    image[ROOTS.start * BLOCK:ROOTS.stop * BLOCK] = bytes(len(ROOTS) * BLOCK)
    for block in copies[0]:
        image[block * BLOCK + 41] ^= 1
    disk.write_bytes(image)
    with Machine(iso, disk, bus=bus) as vm:
        if b"the root of the disk is damaged" not in vm.boot().log():
            bad.append("nothing was said about the root of the disk")
        look(vm, "damaged lists")
        if "the disk is good" not in (out := vm.admin("disk check", 120)):
            bad.append(f"damaged lists, then: {out[-600:]!r}")
        vm.run("sync")
    # The name of a file in the list of its directory, or in what is left of the former ones, and one byte in the middle of
    # another file.
    image = bytearray(disk.read_bytes())
    content = image.find(files["file4"][:64])
    if b"file7" not in image or content < 0:
        return ["the names or the contents are not where this check looks for them"]
    image = image.replace(b"file7", b"filew")
    image[content + 5000] ^= 1
    disk.write_bytes(image)
    for turn in ("damaged directory and file", "the same, after a reboot"):
        with Machine(iso, disk, bus=bus) as vm:
            vm.boot()
            if turn == "damaged directory and file":
                out = vm.admin("disk check", 120)
                for wanted in ("damaged directory: /home/user\n", "damaged file: /home/user/file4\n"):
                    if wanted not in out:
                        bad.append(f"check: {wanted!r} is not in {out[-600:]!r}")
                if "repaired, except 1 damaged files" not in (out := vm.admin("disk repair", 120)):
                    bad.append(f"repair: {out[-600:]!r}")
                vm.run("sync")
            out = vm.admin("disk check", 120)
            if "damaged file: /home/user/file4" not in out or "damaged directory" in out:
                bad.append(f"{turn}, once repaired: {out[-600:]!r}")
            look(vm, turn, ("file4", "file7"))
            # Nothing says which letter has changed: the file keeps the name that was read.
            if (seen := wc(vm, "/home/user/filew")) != counts(files["file7"]):
                bad.append(f"{turn}: file7 is lost: {seen}")
    disk.unlink()
    return bad


def full_disk(iso: Path, rootfs: Path, work: Path, bus: str) -> list[str]:
    """Programs are told that the disk is full while they write, and whatever they were not told about is kept."""
    disk, bad = work / "full.img", []
    # Room for the system and for two copies of its programs, never for three.
    system, copies = (sum(path.stat().st_size for path in folder.rglob("*") if path.is_file()) for folder in (rootfs, rootfs / "bin"))
    make_disk(rootfs, disk, {}, (system * 11 // 10 + copies * 5 // 2 >> 20) + 1 << 20)
    programs = {path.name: "{} {} {}".format(*counts(path.read_bytes())) for path in (rootfs / "bin").iterdir()}
    refused: dict[int, set[str]] = {}
    with Machine(iso, disk, bus=bus) as vm:
        vm.boot()
        for turn in range(3):
            out = vm.run(f"cp -r /bin /home/user/copy{turn}", 300)
            refused[turn] = set(re.findall(r"cp: /bin/(\S+): errno -28", out))
            if out.count("errno") != len(refused[turn]):
                bad.append(f"copy {turn}: {out[-400:]!r}")
        kept = sorted(set(programs) - refused[0])
        if len(kept) < 5 or not refused[2]:
            return [f"files refused in each copy: {[len(names) for names in refused.values()]}"]
        for command in (f"rm /home/user/copy0/{kept[0]}", "echo small > /home/user/small", "sync"):
            if "errno" in (out := vm.run(command, 120)):
                bad.append(f"{command}: {out[-300:]!r}")
    with Machine(iso, disk, bus=bus) as vm:
        vm.boot()
        if "small" not in (out := vm.run("cat /home/user/small")):
            bad.append(f"a small file: {out[-300:]!r}")
        for turn, names in refused.items():
            wanted = {name: count for name, count in programs.items() if name not in names and (turn, name) != (0, kept[0])}
            out = vm.run(f"cd /home/user/copy{turn}; wc *", 300) if wanted else ""
            seen = dict(line.rsplit(" ", 1)[::-1] for line in out.splitlines() if line.count(" ") == 3)
            if seen != wanted:
                bad.append(f"copy {turn}: {[(name, seen.get(name)) for name in wanted if seen.get(name) != wanted[name]][:5]}, "
                           f"and {sorted(set(seen) - set(wanted))[:5]}")
    disk.unlink()
    return bad


# ── Power cuts ───────────────────────────────────────────────────────────────


def log_entries(log: Path) -> list[tuple[int, int, int, int]]:
    """(flags, disk offset, offset in the log, length) of every recorded request."""
    out, at, size = [], 512, log.stat().st_size
    with log.open("rb") as f:
        while at + 32 <= size:
            f.seek(at)
            sector, sectors, flags, _ = struct.unpack("<QQQQ", f.read(32))
            if not (sectors or flags):
                break
            at += 512
            length = 0 if flags & 4 else sectors * 512  # 4: discard, without data
            out.append((flags, sector * 512, at, length))
            at += length
    return out


def record(iso: Path, base: Path, log: Path, bus: str) -> list[int]:
    """Runs STEPS while recording. Returns the length of the log after each step."""
    disk = log.with_suffix(".img")
    shutil.copyfile(base, disk)
    log.touch()
    with Machine(iso, disk, write_log=log, bus=bus) as vm:
        vm.boot().run("cd /home/user")
        marks = []
        for command, _ in STEPS:
            out = vm.run(command)
            if "errno" in out:
                raise GuestError(f"{command}: {out}")
            marks.append(len(log_entries(log)))
    disk.unlink()
    return marks


def rebuild(base: Path, log: Path, entries: list, cut: int, rng: random.Random, image: Path) -> None:
    flushed = max((i + 1 for i in range(cut) if entries[i][0] & 1), default=0)  # 1: flush
    shutil.copyfile(base, image)
    with log.open("rb") as src, image.open("r+b") as dst:
        for i, (_, at, data_at, length) in enumerate(entries[:cut]):
            for part in range(0, length, 512):
                # Not flushed yet: each sector may or may not have reached the disk.
                if i >= flushed and rng.random() < 0.5:
                    continue
                src.seek(data_at + part)
                dst.seek(at + part)
                dst.write(src.read(512))


def is_allowed(tree: dict[str, str], marks: list[int], cut: int) -> bool:
    """True if a cut after `cut` requests may leave this tree."""
    allowed, current = [{}], {}
    for (command, after), end in zip(STEPS, marks):
        if after is not None:
            if command.startswith("cp "):
                target = command.split()[-1]
                begun = tree.get(target, "")
                if begun == EMPTY or begun.startswith(after[target] + "[:"):
                    allowed.append(after | {target: begun})
            current = after
            allowed.append(current)
        elif end <= cut:
            allowed = [current]  # this `sync` had answered
        else:
            break
    return tree in allowed


def power_cuts(iso: Path, rootfs: Path, work: Path, cuts: int, seed: int, jobs: int,
               bus: str) -> list[str]:
    base, log = work / "base.img", work / "writes.log"
    make_disk(rootfs, base, {}, 64 << 20)
    marks = record(iso, base, log, bus)
    entries = log_entries(log)
    programs = {name: (rootfs / "bin" / name).read_bytes() for name in ("ls", "wc", "exosh", "cat")}

    def identify(seen: tuple[int, int, int] | str) -> str:
        if isinstance(seen, str):
            return seen
        if seen[2] == 0:
            return EMPTY
        for name, data in programs.items():
            if counts(data[:seen[2]]) == seen:
                return name if seen[2] == len(data) else f"{name}[:{seen[2]}]"
        return f"mixed {seen}"

    rng = random.Random(seed)
    # As many cuts in each interval between two answers of `sync`.
    edges = [0] + [end for (command, _), end in zip(STEPS, marks) if command == "sync"]
    points = [rng.randrange(edges[i % (len(edges) - 1)], edges[i % (len(edges) - 1) + 1]) for i in range(cuts)]

    def one(job: tuple[int, int]) -> str | None:
        number, cut = job
        image = work / f"cut{number}.img"
        rebuild(base, log, entries, cut, random.Random(seed * 1000 + number), image)
        try:
            with Machine(iso, image, bus=bus) as vm:
                vm.boot().run("cd /home/user")
                tree = {name: identify(seen) for name in NAMES if "errno -2" not in str(seen := wc(vm, name))}
        except GuestError as err:
            return f"cut {cut}: {err}"
        finally:
            image.unlink()
        return None if is_allowed(tree, marks, cut) else f"cut {cut}: {tree}"

    with ThreadPoolExecutor(jobs) as pool:
        return [bad for bad in pool.map(one, enumerate(points)) if bad]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--rootfs", type=Path, default=REPO / "target/exofs-rootfs", help="staged root directory")
    ap.add_argument("--bus", choices=BUSES, default="virtio", help="how the disk is plugged in")
    ap.add_argument("--only", default="", help="run the checks whose name contains this")
    ap.add_argument("--cuts", type=int, default=12, help="0: skip the power cuts")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--jobs", type=int, default=3, help="virtual machines at the same time")
    args = ap.parse_args()
    failed = 0
    with tempfile.TemporaryDirectory(prefix="exo-storage-") as tmp:
        checks = [("large files, names after a reboot", lambda: large_files(args.iso, args.rootfs, Path(tmp), args.bus)),
                  ("a file larger than the memory", lambda: larger_than_the_memory(args.iso, args.rootfs, Path(tmp), args.bus))]
        if args.bus in ("nvme", "sata"):
            checks += [(name, lambda check=check: check(args.iso, args.rootfs, Path(tmp), args.bus))
                       for name, check in (("the controller only reaches its own memory", in_its_cage),
                                           ("other disks are found and left as they are", other_disks),
                                           ("a broken disk is reported", broken_disk))]
        checks.append(("a full disk is reported at once, and loses nothing",
                       lambda: full_disk(args.iso, args.rootfs, Path(tmp), args.bus)))
        checks.append(("damaged lists, directory and file are found and repaired",
                       lambda: damaged_disk(args.iso, args.rootfs, Path(tmp), args.bus)))
        if args.cuts:
            checks.append((f"{args.cuts} power cuts (seed {args.seed})", lambda: power_cuts(
                args.iso, args.rootfs, Path(tmp), args.cuts, args.seed, args.jobs, args.bus)))
        for name, check in (c for c in checks if args.only in c[0]):
            try:
                bad = check()
            except GuestError as err:
                bad = [str(err)]
            failed += bool(bad)
            print(f"{'FAIL' if bad else 'PASS'}  {name}" + "".join(f"\n      {line}" for line in bad), flush=True)
    print(f"storage: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
