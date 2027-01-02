#!/usr/bin/env python3
"""Damages the kernel at random while programs work, hundreds of times, and says what was lost. The same for Exo-OS and Linux.

The machine is stopped at a random moment while its processor runs the kernel, one thing is changed from outside, and it goes on:

  stop       the processor goes on at the address 0
  register   one bit of one register
  code       one bit of the instruction that comes next
  data       one bit of the 64 bytes that a register points to, in the memory of the kernel

Then `tests/compare/witness.c` says who still works, whether anybody was given something wrong, and whether a new program and a
new file can be made. Each time starts from the same snapshot, at another moment. Nothing in the kernel helps: it is the one
that is delivered.

  python3 scripts/qemu/run_fault_campaign.py --count 200                              # Exo-OS
  python3 scripts/qemu/run_fault_campaign.py --count 200 --linux linux/boot/vmlinuz-*  # Linux
"""
from __future__ import annotations

import argparse
import json
import random
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from compare_with_linux import PROCESSOR, build, initrd
from guest import ANSI, KEYS, REPO, ask, host_tool, monitor

KINDS = ("stop", "register", "code", "data")
WITNESSES = ("clock", "memory", "files", "pipes", "programs", "sockets", "folders")
LINE = re.compile(r"witness: at (\d+) works ([01]+) refused ([\d,]+) wrong ([\d,]+) line ([\d,]+) gap (\d+) kept (-?\d+) new (-?\d+) start (-?\d+) end")
# Numbers of the registers for `gdb`.
RIP, FLAGS, CS = 16, 17, 18
KERNEL = 0xFFFF_8000_0000_0000
# What the kernel says when it has seen something: Exo-OS, then Linux.
SEEN = re.compile(r"Faute Ring 0|KERNEL PANIC|\[ExoPhoenix\]|triple|BUG:|Oops|general protection|Kernel panic|WARNING:|invalid opcode|soft lockup|rcu_|Bad page|"
                  r"unable to handle|double fault|scheduling while atomic|segfault at|EXT4-fs error")
DEAD = re.compile(r"Faute Ring 0[^\n]*arrêt|Kernel panic - not syncing|système arrêté|System halted")
# What `witness.c` says when it looks in the place of another one.
NOBODY = "witness: nobody looked"
# What Exo-OS says before its spare kernel starts.
REPLACED = "noyau remplacé par sa copie intacte"
RUNS = "noyau de rechange en marche"


class Gdb:
    """The part of the protocol of `gdb` that reads and changes a machine."""

    def __init__(self, path: Path) -> None:
        self.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.socket.connect(str(path))
        self.socket.settimeout(60)
        self.received = b""

    def _send(self, text: str) -> None:
        self.socket.sendall(f"${text}#{sum(text.encode()) % 256:02x}".encode())

    def _answer(self) -> str:
        while not (found := re.search(rb"\$([^#]*)#..", self.received)):
            part = self.socket.recv(1 << 16)
            if not part:
                raise OSError("QEMU has closed the line")
            self.received += part
        self.received = self.received[found.end():]
        self.socket.sendall(b"+")
        return found[1].decode()

    def ask(self, text: str) -> str:
        self._send(text)
        return self._answer()

    def go_on(self) -> None:
        self._send("vCont;c")

    def stop(self) -> None:
        self.socket.sendall(b"\x03")
        self._answer()

    def look_at(self, processor: int) -> None:
        """The registers are those of this processor from now on, and it makes the steps."""
        self._check(self.ask(f"Hg{processor + 1:x}"), "processor")
        self.processor = processor

    def step(self) -> None:
        self.ask(f"vCont;s:{self.processor + 1:x}")

    def registers(self) -> list[int]:
        """The sixteen general ones in the order of `gdb`, then RIP, the flags and CS."""
        raw = bytes.fromhex(self.ask("g"))
        return [int.from_bytes(raw[i * 8:i * 8 + 8], "little") for i in range(17)] + [int.from_bytes(raw[136 + i * 4:140 + i * 4], "little") for i in range(2)]

    def set_register(self, number: int, value: int) -> None:
        self._check(self.ask(f"P{number:x}={value.to_bytes(8 if number <= RIP else 4, 'little').hex()}"), "register")

    def flip(self, address: int, bit: int) -> bool:
        """False: there is no memory there."""
        byte = self.ask(f"m{address:x},1")
        if not re.fullmatch("[0-9a-f]{2}", byte):
            return False
        self._check(self.ask(f"M{address:x},1:{int(byte, 16) ^ 1 << bit:02x}"), "memory")
        return True

    @staticmethod
    def _check(answer: str, what: str) -> None:
        if answer != "OK":
            raise OSError(f"{what}: {answer}")


class System:
    """A machine whose programs are at work, that comes back to the same moment as often as needed."""

    def __init__(self, args, folder: Path, program: Path, disk: Path) -> None:
        self.args, self.console, qmp, gdb = args, folder / "console.log", folder / "qmp", folder / "gdb"
        own = folder / "disk.qcow2"
        subprocess.run(["qemu-img", "convert", "-O", "qcow2", disk, own], check=True)
        # Without the SATA controller of the board: QEMU cannot bring it back when the IOMMU refuses what the BIOS had asked of it.
        command = ["qemu-system-x86_64", "-machine", "q35,sata=off", "-device", "intel-iommu,intremap=off,caching-mode=on", "-smp", str(args.smp), "-m", args.memory,
                   "-cpu", PROCESSOR, "-display", "none", "-monitor", "none", "-qmp", f"unix:{qmp},server=on,wait=off", "-gdb", f"unix:{gdb},server=on,wait=off",
                   "-icount", f"shift={args.shift},sleep=off", "-action", "reboot=shutdown,shutdown=pause,watchdog=none"]
        if args.linux:
            (folder / "initrd").write_bytes(initrd(program))
            command += ["-serial", f"file:{self.console}", "-kernel", str(args.linux), "-initrd", str(folder / "initrd"), "-append", f"console=ttyS0 quiet loglevel=7 {args.append}",
                        "-drive", f"if=none,file={own},format=qcow2,id=d0,cache=unsafe", "-device", "virtio-blk-pci,drive=d0"]
        else:
            command += ["-serial", "null", "-debugcon", f"file:{self.console}", "-vga", "std", "-device", "virtio-scsi-pci,id=scsi",
                        "-drive", f"if=none,file={args.iso},format=raw,readonly=on,media=cdrom,id=cd", "-device", "scsi-cd,drive=cd,bootindex=0",
                        "-drive", f"if=none,file={own},format=qcow2,id=d0,cache=unsafe",
                        "-device", "virtio-blk-pci,drive=d0,bootindex=1,disable-modern=on,disable-legacy=off,indirect_desc=off,event_idx=off,queue-size=16"]
        self.log = (folder / "qemu.log").open("wb")
        self.process = subprocess.Popen(command, stdout=self.log, stderr=subprocess.STDOUT)
        self._until(lambda: qmp.exists() and gdb.exists(), 20, "QEMU does not start")
        self.qmp = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.qmp.connect(str(qmp))
        self.qmp.settimeout(120)
        self.qmp.recv(65536)
        ask(self.qmp, "qmp_capabilities")
        self.gdb_path = gdb
        self.start = 0

    def _until(self, is_there, limit: float, what: str) -> None:
        end = time.time() + limit
        while not is_there():
            if time.time() > end or self.process.poll() is not None:
                raise OSError(f"{what}: {self.text()[-600:]}")
            time.sleep(0.02)

    def text(self, start: int | None = None) -> str:
        if not self.console.exists():
            return ""
        with self.console.open("rb") as console:
            console.seek(self.start if start is None else start)
            return ANSI.sub(b"", console.read()).decode("utf-8", "replace").replace("\r", "")

    def wait_for(self, words: str, limit: float) -> None:
        """Until the machine has said this, has stopped, or the time is over."""
        end = time.time() + limit
        while words not in self.text() and time.time() < end and "running" in self.monitor("info status"):
            time.sleep(0.1)

    def looks(self, start: int | None = None) -> list[re.Match]:
        return list(LINE.finditer(self.text(start)))

    def type(self, text: str) -> None:
        for letter in text:
            keys = [{"type": "qcode", "data": key} for key in KEYS.get(letter, [letter])]
            ask(self.qmp, "send-key", {"keys": keys, "hold-time": 30})
            time.sleep(0.15)

    def begin(self) -> None:
        """Starts the programs, and keeps this moment."""
        if not self.args.linux:
            self._until(lambda: "exosh:" in self.text(0), 400, "no shell")
            time.sleep(3)
            self.type("/bin/witness run /root\n")
        self._until(lambda: len(self.looks(0)) >= 3, 400, "the programs do not work")
        last = self.looks(0)[-1]
        if not is_well(last):
            raise OSError(f"before any fault: {last[0]}")
        self.monitor("stop")
        self.monitor("savevm base")
        self.gdb = Gdb(self.gdb_path)
        self.gdb.ask("?")

    def monitor(self, line: str) -> str:
        return monitor(self.qmp, line)

    def again(self) -> None:
        """Back to the moment that was kept. The processor is stopped."""
        self.start = self.console.stat().st_size
        if error := self.monitor("loadvm base").strip():
            raise OSError(error)

    def close(self) -> None:
        self.process.kill()
        self.process.wait()
        self.log.close()


def is_well(look: re.Match) -> bool:
    return look[2] == "1" * len(WITNESSES) and look[7] == look[8] == look[9] == "0" and not any(numbers(look[3]) + numbers(look[4]))


def in_the_kernel(gdb: Gdb, rng: random.Random, processors: int) -> list[int]:
    """Goes on for a random time, and until one of the processors, chosen at random, runs the kernel."""
    gdb.look_at(rng.randrange(processors))
    gdb.go_on()
    time.sleep(rng.uniform(0.01, 0.25))
    gdb.stop()
    while True:
        # The machine only stops between two groups of instructions.
        for _ in range(rng.randrange(1, 12)):
            gdb.step()
        registers = gdb.registers()
        # One that has nothing to do is in the kernel as well: `hlt`, and what comes after it, are not worth a fault.
        if registers[CS] & 3 == 0 and gdb.ask(f"m{registers[RIP] - 1:x},1") != "f4":
            return registers
        gdb.go_on()
        time.sleep(rng.uniform(0.0005, 0.004))
        gdb.stop()


def damage(gdb: Gdb, kind: str, registers: list[int], rng: random.Random) -> str:
    """Changes one thing, and says which one."""
    if kind == "stop":
        gdb.set_register(RIP, 0)
        return "RIP = 0"
    if kind == "register":
        number, bit = rng.randrange(18), rng.randrange(64)
        # The upper half of the flags does not exist, nor do some of the others.
        bit = rng.choice([0, 2, 4, 6, 7, 8, 9, 10, 11, 14, 16, 18, 21]) if number == FLAGS else bit
        gdb.set_register(number, registers[number] ^ 1 << bit)
        return f"register {number} bit {bit}"
    if kind == "code":
        at, bit = registers[RIP] + rng.randrange(3), rng.randrange(8)
        return f"code {at:#x} bit {bit}" if gdb.flip(at, bit) else ""
    places = [value for value in registers[:16] if value >= KERNEL]
    rng.shuffle(places)
    for place in places:
        at, bit = place + rng.randrange(64), rng.randrange(8)
        if at < 1 << 64 and gdb.flip(at, bit):
            return f"data {at:#x} bit {bit}"
    return ""


def numbers(text: str) -> list[int]:
    return [int(number) for number in text.split(",")]


def is_dead(text: str, is_replaced: bool) -> bool:
    """Whether the kernel has said that it stops. While its spare kernel takes its place, the other processors of the former one may
    still say so: it only counts from what the new one says when it runs."""
    return bool(DEAD.search(text[text.find(RUNS):] if is_replaced and RUNS in text else "" if is_replaced else text))


def judge(system: System) -> dict:
    """Waits for what the programs say, and sums it up."""
    args = system.args
    last, end, asked, is_replaced, said = time.time() + 6 * args.wait, time.time() + args.wait, False, False, 0
    while time.time() < min(end, last):
        text = system.text()
        # As long as the kernel says that it does something about it, it is not lost.
        if (now := len(SEEN.findall(text))) > said:
            said, end = now, time.time() + args.wait
        # Another kernel has taken the place of this one: what counts is what comes after it.
        if not is_replaced and (after := text.rfind(REPLACED)) >= 0:
            is_replaced, asked, end = True, False, time.time() + args.wait
        text = text[after:] if is_replaced else text
        looks = list(LINE.finditer(text))
        if len(looks) >= 3:
            break
        if is_dead(text, is_replaced):
            # What comes next may take a while: the first processor has to be asked, and the copy checked.
            system.wait_for(REPLACED, 15)
            if is_replaced or REPLACED not in system.text():
                break
        status = system.monitor("info status")
        if "running" not in status:
            break
        # The one that looks may be the one that the fault has taken: the shell starts another one.
        if not args.linux and not asked and re.search(r"exosh:[^\n]*\$", text):
            asked = True
            for _ in range(2):
                system.type("/bin/witness look /root\n")
                time.sleep(1)
        time.sleep(0.05)
    text = system.text()
    result = {"seen": bool(SEEN.search(text)), "log": text if len(text) < 4000 else text[:2000] + "\n[...]\n" + text[-2000:]}
    if is_replaced:
        text = text[text.rfind(REPLACED):]
        back = re.search(r"en marche (\d+) ms", text)
        result |= {"replaced": True, "back": int(back[1]) if back else None}
    looks = list(LINE.finditer(text))
    # The first one may have been in the middle of its work.
    if len(looks) < (1 if is_replaced else 2) or is_dead(text, is_replaced):
        return result | {"end": "machine lost"}
    last = looks[-1]
    # Both were zero before the fault (`is_well`).
    refused, wrong = numbers(last[3]), numbers(last[4])
    result |= {"gap": max(int(look[6]) for look in looks) / 1000, "line": last[0], "works": last[2]}
    if any(wrong) or any(int(look[i]) == -1000 for look in looks for i in (7, 8)):
        return result | {"end": "something wrong"}
    lost = [name for name, works, count in zip(WITNESSES, last[2], refused) if works == "0" or count]
    if is_replaced and len(lost) > 1 and last[7] == last[8] == last[9] == "0":
        # The programs are gone. The files are there, and new programs run.
        return result | {"end": "kernel replaced", "lost": lost}
    if any(int(last[i]) for i in (7, 8, 9)) or len(lost) > 1:
        return result | {"end": "machine damaged", "lost": lost}
    # The one that looks was lost: the shell had to start another one, or the one that waits for that has taken its place.
    if lost or not is_replaced and (NOBODY in text or not args.linux and asked):
        return result | {"end": "one program lost", "lost": lost}
    return result | {"end": "nobody lost" if result["seen"] else "no effect"}


def where(system: System) -> list[dict]:
    """What each processor of a stopped machine is doing, and the addresses of the kernel on its stack."""
    processors = []
    for rip, rsp in zip(*(re.findall(name + r"=([0-9a-f]{16})", system.monitor("info registers -a")) for name in ("RIP", "RSP"))):
        words = re.findall(r"0x([0-9a-f]{16})", system.monitor(f"x /200gx 0x{rsp}")) if int(rsp, 16) >= KERNEL else []
        processors.append({"rip": rip, "rsp": rsp, "stack": [word for word in words if word.startswith("ffffff")][:24]})
    return processors


def campaign(args, number: int, count: int, work: Path, program: Path, disk: Path, out) -> None:
    folder = work / f"machine{number}"
    folder.mkdir()
    system, done = None, 0
    while done < count:
        rng = random.Random(f"{args.seed}/{number}/{done}")
        try:
            if system is None:
                system = System(args, folder, program, disk)
                system.begin()
            kind = args.kinds[(done + number) % len(args.kinds)]
            system.again()
            registers = in_the_kernel(system.gdb, rng, args.smp)
            what = damage(system.gdb, kind, registers, rng)
            if not what:
                continue
            system.start = system.console.stat().st_size
            system.gdb.go_on()
            result = judge(system)
            system.gdb.stop()
            if result["end"] == "machine lost":
                result["where"] = where(system)
        except OSError as error:
            print(f"machine {number}: {error}", file=sys.stderr, flush=True)
            if system:
                system.close()
            shutil.rmtree(folder)
            folder.mkdir()
            system = None
            continue
        done += 1
        out({"kind": kind, "what": what, "rip": f"{registers[RIP]:#x}", "machine": number, "round": done} | result)
    if system:
        system.close()


ENDS = ("no effect", "nobody lost", "one program lost", "kernel replaced", "machine damaged", "something wrong", "machine lost")


def report(results: list[dict]) -> str:
    lines = [f"{'':10}" + "".join(f"{end:>18}" for end in ENDS) + f"{'goes on':>10}"]
    for kind in [*KINDS, "all"]:
        ends = Counter(result["end"] for result in results if kind in (result["kind"], "all"))
        counted = sum(ends.values()) - ends["no effect"]
        if ends:
            good = ends["nobody lost"] + ends["one program lost"]
            lines.append(f"{kind:10}" + "".join(f"{ends[end]:>18}" for end in ENDS) + (f"{100 * good / counted:>9.1f}%" if counted else ""))
    replaced = Counter(result["end"] for result in results if result.get("replaced"))
    if replaced:
        times = sorted(result["back"] for result in results if result.get("replaced") and result["back"])
        lines.append(f"replaced its kernel {sum(replaced.values())} times ({', '.join(f'{end}: {count}' for end, count in replaced.most_common())})"
                     + (f", in {statistics.median(times)} ms (median), {times[-1]} (worst)" if times else ""))
    gaps = sorted(result["gap"] for result in results if result["end"] in ("nobody lost", "one program lost") and not result.get("replaced"))
    if gaps:
        lines.append(f"longest time without an answer, when it goes on: {statistics.median(gaps):.1f} ms (median), {gaps[int(len(gaps) * .95)]:.1f} (95 %), {gaps[-1]:.1f} (worst)")
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "target/iso/exo-os.iso")
    ap.add_argument("--root", type=Path, default=REPO / "target/exofs-rootfs", help="folder that `make rootfs-image` has filled")
    ap.add_argument("--linux", type=Path, help="vmlinuz: damages Linux instead")
    ap.add_argument("--append", default="pti=on", help="for Linux: the same protection as Exo-OS")
    ap.add_argument("--count", type=int, default=100)
    ap.add_argument("--jobs", type=int, default=2, help="machines at the same time")
    ap.add_argument("--kinds", type=lambda text: text.split(","), default=list(KINDS))
    ap.add_argument("--smp", type=int, default=2, help="processors: with a single one, nobody sees that it is stuck")
    ap.add_argument("--memory", default="1G")
    ap.add_argument("--shift", type=int, default=2, help="one instruction takes 2^shift ns")
    ap.add_argument("--wait", type=float, default=40, help="seconds of this computer before a machine is lost")
    ap.add_argument("--seed", default="1")
    ap.add_argument("--out", type=Path, help="one line of JSON for each fault")
    ap.add_argument("--least", type=float, help="an error if the machine goes on less often than this, in percent")
    args = ap.parse_args()

    results: list[dict] = []
    with tempfile.TemporaryDirectory(prefix="exo-faults-") as temporary:
        work = Path(temporary)
        program = build(work, "witness")
        disk = work / "disk.img"
        if args.linux:
            subprocess.run(["mkfs.ext4", "-q", "-F", disk, "256M"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        else:
            shutil.copytree(args.root, work / "root", symlinks=True)
            shutil.copy(program, work / "root/bin/witness")
            subprocess.run([host_tool("exofs-mkroot"), "--image", disk, "--size", "256M", "--root", work / "root"], check=True, stdout=subprocess.DEVNULL)
            shutil.rmtree(work / "root")

        def out(result: dict) -> None:
            results.append(result)
            if args.out:
                with args.out.open("a") as file:
                    file.write(json.dumps(result, ensure_ascii=False) + "\n")
            print(f"{len(results):5} {result['kind']:9} {result['end']:17} {result['what']} at {result['rip']} {result.get('lost', '')}", flush=True)

        share = [args.count // args.jobs + (i < args.count % args.jobs) for i in range(args.jobs)]
        with ThreadPoolExecutor(args.jobs) as pool:
            for future in [pool.submit(campaign, args, i, count, work, program, disk, out) for i, count in enumerate(share) if count]:
                future.result()
    print("\n" + report(results))
    if args.least is not None:
        counted = [result["end"] for result in results if result["end"] != "no effect"]
        return int(sum(end in ("nobody lost", "one program lost") for end in counted) < args.least / 100 * len(counted) or "something wrong" in counted)
    return 0


if __name__ == "__main__":
    sys.exit(main())
