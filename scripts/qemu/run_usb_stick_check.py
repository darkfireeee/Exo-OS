#!/usr/bin/env python3
"""USB sticks: files that Linux writes, files that it reads, and sticks pulled out at the wrong time.

The keyboard of the bench has no accents: names that have some are reached with `*`.

The sticks are made by the tools of Linux (`mkfs.fat`, `mkfs.exfat`, `mtools`), and `fsck` judges them
once the guest has used them.

Usage (needs qemu-system-x86, dosfstools, exfatprogs, mtools):

    python3 scripts/qemu/run_usb_stick_check.py [--iso exo-os.iso] [--root target/iso/exofs-root.img]
"""
from __future__ import annotations

import argparse
import os
import random
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from guest import REPO, GuestError, Machine

MIB = 1 << 20
START = MIB  # of the partition, as on the sticks that are sold
ENV = os.environ | {"PATH": os.environ["PATH"] + ":/usr/sbin:/sbin", "LC_ALL": "C.UTF-8"}


def tool(*command: object) -> subprocess.CompletedProcess:
    return subprocess.run([str(part) for part in command], env=ENV, capture_output=True, text=True, errors="replace")


def run(*command: object) -> str:
    done = tool(*command)
    if done.returncode:
        raise GuestError(f"{command[0]}: {done.stdout}{done.stderr}")
    return done.stdout


class Stick:
    """An image with one partition."""

    def __init__(self, path: Path, size: int, kind: str) -> None:
        self.path, self.kind, self.size = path, kind, size
        volume = path.with_suffix(".volume")
        with volume.open("wb") as file:
            file.truncate(size - START)
        run(*({"fat32": ("mkfs.fat", "-F", "32"), "fat16": ("mkfs.fat", "-F", "16"), "exfat": ("mkfs.exfat",)}[kind]), volume)
        table = bytearray(512)
        table[446:462] = struct.pack("<B3sB3sII", 0, b"\0\2\0", 7 if kind == "exfat" else 0x0C, b"\xfe\xff\xff", START // 512, (size - START) // 512)
        table[510:] = b"\x55\xaa"
        with path.open("wb") as file:
            file.write(table)
            file.truncate(size)
        subprocess.run(["dd", f"if={volume}", f"of={path}", "bs=1M", f"seek={START // MIB}", "conv=notrunc,sparse"], check=True, capture_output=True)
        volume.unlink()

    @property
    def mtools(self) -> str:
        return f"{self.path}@@{START}"

    def put(self, name: str, content: bytes) -> None:
        source = self.path.with_suffix(".put")
        source.write_bytes(content)
        run("mcopy", "-i", self.mtools, source, f"::{name}")

    def get(self, name: str) -> bytes | str:
        target = self.path.with_suffix(".get")
        done = tool("mcopy", "-n", "-o", "-i", self.mtools, f"::{name}", target)
        return target.read_bytes() if done.returncode == 0 else done.stderr

    def judge(self) -> str | None:
        """What `fsck` does not like. None if it is good."""
        volume = self.path.with_suffix(".volume")
        subprocess.run(["dd", f"if={self.path}", f"of={volume}", "bs=1M", f"skip={START // MIB}", "conv=sparse"], check=True, capture_output=True)
        done = tool("fsck.exfat" if self.kind == "exfat" else "fsck.fat", "-n", volume)
        volume.unlink()
        return None if done.returncode == 0 else done.stdout + done.stderr


def can_make_sticks() -> bool:
    return all(shutil.which(name, path=ENV["PATH"]) for name in ("mkfs.fat", "mkfs.exfat", "mcopy"))


def plug(vm: Machine, stick: Path, name: str = "stick", port: int = 3, read_only: bool = False) -> int:
    start = len(vm.log())
    vm._qmp("blockdev-add", {"driver": "raw", "node-name": f"{name}-disk", "read-only": read_only, "file": {"driver": "file", "filename": str(stick)}})
    vm._qmp("device_add", {"driver": "usb-storage", "id": name, "bus": "usb.0", "port": str(port), "drive": f"{name}-disk", "removable": True})
    return start


def pull_out(vm: Machine, name: str = "stick") -> None:
    start = len(vm.log())
    vm._qmp("device_del", {"id": name})
    vm.wait(b"usb_server: device unplugged", 30, start)
    vm._qmp("blockdev-del", {"node-name": f"{name}-disk"})


def counts(data: bytes) -> str:
    """As the `wc` of the guest."""
    return f"{data.count(b'\n')} {len(re.findall(rb'[^ \n\r\t]+', data))} {len(data)}"


class Bench:
    def __init__(self, iso: Path, root: Path, staged: Path, work: Path) -> None:
        self.iso, self.root, self.staged, self.work, self.failed = iso, root, staged, work, 0
        self.random = random.Random(1)

    def check(self, name: str, ok: bool, detail: object = "") -> None:
        self.failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {str(detail)[-500:]}'}", flush=True)

    def machine(self) -> Machine:
        disk = self.work / "root.img"
        shutil.copyfile(self.root, disk)
        return Machine(self.iso, disk, ps2=False, extra=("-device", "qemu-xhci,id=usb", "-device", "usb-kbd,id=kbd,bus=usb.0,port=1"))

    def rootfs(self, name: str) -> bytes:
        return (self.staged / "bin" / name).read_bytes()

    # ── Daily use ────────────────────────────────────────────────────────────

    def fat32(self) -> None:
        stick, large = Stick(self.work / "a.img", 200 * MIB, "fat32"), self.random.randbytes(4 * MIB + 77)
        run("mmd", "-i", stick.mtools, "::Photos été")
        stick.put("Photos été/A long name.jpg", large)
        stick.put("README.TXT", b"from Linux\n")
        with self.machine() as vm:
            vm.boot()
            self.check("without a stick, nothing is there", "errno -2" in (out := vm.run("ls /mnt/usb")), out)
            start = plug(vm, stick.path)
            self.check("FAT32: seen when plugged in", vm.wait(b"FAT32 in /mnt/usb\n", 20, start), vm.log()[start:])
            self.check("shown in /mnt", "usb/" in (out := vm.run("ls /mnt")), out)
            self.check("text written by Linux", "from Linux" in (out := vm.run("cat /mnt/usb/README.TXT")), out)
            self.check("without capitals", "from Linux" in (out := vm.run("cat /mnt/usb/readme.txt")), out)
            vm.run("echo 'cat /mnt/usb/README.TXT; echo over' > /home/user/look.sh")
            start = vm.start("exosh /home/user/look.sh")
            asks = vm.wait(b"look.sh wants to read /mnt/usb/README.TXT", 30, start)
            time.sleep(1.5)  # an answer that comes too early is none
            vm.type("n")
            ends = vm.wait(b"\nover", 30, start)
            self.check("a script asks for what was not named", asks and ends and b"from Linux" not in vm.log()[start:], vm.log()[start:])
            begin = time.time()
            out = vm.run("cp /mnt/usb/Photos*/A*.jpg /home/user/photo", 120)
            seconds = time.time() - begin
            self.check(f"4 MiB copied from the stick ({4 / seconds:.1f} MiB/s)", counts(large) in (out := out + vm.run("wc /home/user/photo")), out)
            vm.run("cd /mnt/usb")
            self.check("a relative path, from the stick", "/mnt/usb" in (out := vm.run("pwd")) and "A long name.jpg" in (out := out + vm.run("ls Photos*")), out)
            for command in ("mkdir -p Work/deep", "cp /bin/exosh Work/deep/program", "cp /home/user/photo 'Work/copied photo.jpg'", "echo first > Work/note.txt",
                            "echo second >> Work/note.txt", "mv Work/note.txt 'Work/deep/renamed note.txt'", "mkdir gone", "touch gone/file", "rm gone/file", "rmdir gone",
                            "cp README.TXT copy.txt", "mv copy.txt README.TXT", "mv Work/deep/program /home/user/program", "cp /home/user/program Work/deep/program",
                            "cp -r Work /home/user", "mv /home/user/Work Moved", "mv 'Moved/copied photo.jpg' Moved/deep"):
                out = vm.run(command, 120)
                self.check(f"{command}", "errno" not in out and ": " not in out.split("$")[0], out)
            self.check("a file is not copied over itself", "are the same file" in (out := vm.run("cp README.TXT readme.txt")), out)
            self.check("a directory that is not empty stays", "errno -39" in (out := vm.run("rmdir Work")), out)
            self.check("programs of a stick are never run", "up " not in (out := vm.run("/mnt/usb/Work/deep/program -c uptime")), out)
            vm.run("cd /")
            vm.run("sync", 60)
            pull_out(vm)
            self.check("pulled out, it is not there any more", "errno" in (out := vm.run("ls /mnt/usb")), out)
            self.check("the machine goes on", "up " in (out := vm.run("uptime")), out)
        self.check("FAT32: fsck finds nothing", not (wrong := stick.judge()), wrong)
        for name, wanted in {"Work/deep/program": self.rootfs("exosh"), "Work/copied photo.jpg": large, "Work/deep/renamed note.txt": b"first\nsecond\n",
                             "README.TXT": b"from Linux\n", "Moved/deep/copied photo.jpg": large, "Moved/deep/renamed note.txt": b"first\nsecond\n",
                              "Photos été/A long name.jpg": large}.items():
            got = stick.get(name)
            self.check(f"Linux reads {name}", got == wanted, got if isinstance(got, str) else f"{len(got)} bytes")

    def exfat(self) -> None:
        # Not written, the file of the host takes no room.
        stick = Stick(self.work / "b.img", 64 << 30, "exfat")
        program = self.rootfs("exosh")
        with self.machine() as vm:
            vm.boot()
            start = plug(vm, stick.path)
            self.check("exFAT, 64 GB: seen when plugged in", vm.wait(b"exFAT in /mnt/usb\n", 20, start), vm.log()[start:])
            for command in ("mkdir '/mnt/usb/A folder of mine'", "cp /bin/exosh '/mnt/usb/A folder of mine/a program 1'", "cp /bin/ls /mnt/usb/x",
                            "mv /mnt/usb/x '/mnt/usb/A folder of mine/ls'", "sync"):
                out = vm.run(command, 120)
                self.check(command, "errno" not in out, out)
            pull_out(vm)
            wrong = stick.judge()
            self.check("exFAT: fsck finds nothing", not wrong, wrong)
            start = plug(vm, stick.path)
            vm.wait(b"exFAT in /mnt/usb\n", 20, start)
            out = vm.run("wc '/mnt/usb/A folder of mine/a program 1' '/mnt/usb/A folder of mine/ls'", 60)
            self.check("the same files once plugged in again", counts(program) in out and counts(self.rootfs("ls")) in out, out)

    # ── Bad times ────────────────────────────────────────────────────────────

    def pulled_out(self) -> None:
        stick = Stick(self.work / "c.img", 200 * MIB, "fat32")
        kept = self.random.randbytes(3 * MIB)
        for i in range(6):
            stick.put(f"kept {i}.bin", kept[i * 100_000:])
        with self.machine() as vm:
            vm.boot()
            for turn, delay in enumerate((0.2, 0.7, 1.3, 2.0)):
                start = plug(vm, stick.path)
                vm.wait(b"in /mnt/usb\n", 20, start)
                vm.start(f"cp /bin/exosh /mnt/usb/new{turn}; cp /mnt/usb/new{turn} /mnt/usb/again{turn}; cp /bin/exosh /mnt/usb/last{turn}")
                time.sleep(delay)
                pull_out(vm)
                self.check(f"pulled out {delay} s after the start of a copy: the machine goes on", "up " in (out := vm.run("uptime", 60)), out)
                wrong = [i for i in range(6) if stick.get(f"kept {i}.bin") != kept[i * 100_000:]]
                self.check("the files that were there are the same", not wrong, wrong)
            start = plug(vm, stick.path)
            self.check("it is used again", vm.wait(b"in /mnt/usb\n", 20, start), vm.log()[start:])
            out = vm.run("cp /bin/ls /mnt/usb/after; sync; wc /mnt/usb/after", 60)
            self.check("and written", counts(self.rootfs("ls")) in out, out)

    def two_and_a_dead_server(self) -> None:
        one, two = Stick(self.work / "d.img", 64 * MIB, "fat16"), Stick(self.work / "e.img", 200 * MIB, "fat32")
        one.put("one.txt", b"first stick\n")
        two.put("two.txt", b"second stick\n")
        with self.machine() as vm:
            vm.boot()
            start = plug(vm, one.path, "one", 3)
            vm.wait(b"FAT16 in /mnt/usb\n", 20, start)
            start = plug(vm, two.path, "two", 4)
            self.check("two sticks", vm.wait(b"FAT32 in /mnt/usb2\n", 20, start), vm.log()[start:])
            out = vm.run("cat /mnt/usb/one.txt /mnt/usb2/two.txt")
            self.check("each has its files", "first stick" in out and "second stick" in out, out)
            out = vm.run("mv /mnt/usb/one.txt /mnt/usb2/moved.txt; cat /mnt/usb2/moved.txt; ls /mnt/usb")
            self.check("a file moved from one to the other", "first stick" in out and "one.txt" not in out.split("first stick")[1], out)
            start = len(vm.log())
            wrong = vm.restart("usb_server")
            back = vm.wait(b"in /mnt/usb2\n", 40, start)
            self.check("the server dies: keyboard and sticks are back", not wrong and back and "up " in vm.run("uptime"), wrong or vm.log()[start:])
            out = vm.run("cat /mnt/usb/moved.txt /mnt/usb2/moved.txt /mnt/usb/two.txt /mnt/usb2/two.txt")
            self.check("and their files", "first stick" in out and "second stick" in out, out)
            out = vm.admin("switch")
            self.check("ExoPhoenix switch", "switch completed" in out, out)
            out = vm.run("cat /mnt/usb/two.txt /mnt/usb2/two.txt", 60)
            self.check("the files after the switch", "second stick" in out, out)

    def not_to_be_written(self) -> None:
        stick, garbage = Stick(self.work / "f.img", 64 * MIB, "fat16"), self.work / "g.img"
        stick.put("file.txt", b"to be read only\n")
        before = stick.path.read_bytes()
        garbage.write_bytes(self.random.randbytes(8 * MIB))
        half = Stick(self.work / "h.img", 200 * MIB, "fat32")
        with half.path.open("r+b") as file:
            file.seek(START + 512 * 36)
            file.write(self.random.randbytes(60_000))
        with self.machine() as vm:
            vm.boot()
            start = plug(vm, stick.path, read_only=True)
            self.check("a stick with its switch closed", vm.wait(b"(read only) in /mnt/usb\n", 20, start), vm.log()[start:])
            out = vm.run("cat /mnt/usb/file.txt; cp /bin/ls /mnt/usb/x; rm /mnt/usb/file.txt")
            self.check("it is read, and refuses the rest", "to be read only" in out and out.count("errno -30") == 2, out)
            pull_out(vm)
            for name, path, said in (("noise", garbage, b"no FAT nor exFAT volume"), ("a table of clusters full of noise", half.path, b"usb_server: ")):
                start = plug(vm, path)
                self.check(f"a stick with {name}", vm.wait(said, 20, start), vm.log()[start:])
                time.sleep(2)
                vm.run("ls /mnt/usb; cp /bin/ls /mnt/usb/x; rm /mnt/usb/x", 60)
                self.check("the machine goes on", "up " in (out := vm.run("uptime")), out)
                pull_out(vm)
        self.check("the closed stick was not written to", stick.path.read_bytes() == before)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--root", type=Path, default=REPO / "target/iso/exofs-root.img", help="root image")
    ap.add_argument("--rootfs", type=Path, default=REPO / "target/exofs-rootfs", help="the files of that image")
    ap.add_argument("--only", default="", help="run the parts whose name contains this")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="exo-stick-") as tmp:
        bench = Bench(args.iso, args.root, args.rootfs, Path(tmp))
        for body in (bench.fat32, bench.exfat, bench.pulled_out, bench.two_and_a_dead_server, bench.not_to_be_written):
            if args.only in body.__name__:
                try:
                    body()
                except GuestError as err:
                    bench.check(body.__name__, False, err)
    print(f"usb-sticks: {'PASS' if not bench.failed else f'{bench.failed} FAILED'}")
    return 1 if bench.failed else 0


if __name__ == "__main__":
    sys.exit(main())
