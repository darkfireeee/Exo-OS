"""A QEMU machine driven through its console, shared by the bench scripts.

The guest console is the 0xE9 debug port; commands are typed on the virtual keyboard, and
their echo is checked before Enter, because a key can be lost while the machine is busy.
"""
from __future__ import annotations

import functools
import json
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
ANSI = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")
KEYS = {
    "\n": ["ret"], " ": ["spc"], "/": ["slash"], ".": ["dot"], "-": ["minus"], "=": ["equal"],
    "_": ["shift", "minus"], ">": ["shift", "dot"], "<": ["shift", "comma"], ";": ["semicolon"], "'": ["apostrophe"], '"': ["shift", "apostrophe"],
    "&": ["shift", "7"], "|": ["shift", "backslash"], "$": ["shift", "4"], "?": ["shift", "slash"], "*": ["shift", "8"],
    "(": ["shift", "9"], ")": ["shift", "0"], "{": ["shift", "bracket_left"], "}": ["shift", "bracket_right"],
    "+": ["shift", "equal"], ":": ["shift", "semicolon"], "[": ["bracket_left"], "]": ["bracket_right"], "%": ["shift", "5"],
    **{c.upper(): ["shift", c] for c in "abcdefghijklmnopqrstuvwxyz"},
}
BLOCK = "disable-modern=on,disable-legacy=off,indirect_desc=off,event_idx=off,queue-size=16"
PROMPT = re.compile(rb"exosh:[^\r\n]*\$")
# The administrator of the machines of the benches, chosen at the first command that needs one.
PASSWORD = "only for the benches"
QUESTION = re.compile(rb"New password of the administrator[^:]*: |Again: |Password of the administrator: ")


# `verify_base.py` looks for these words.
QEMU_CRASHED = "QEMU itself crashed"


class GuestError(RuntimeError):
    pass


def answer(vm: "Machine", start: int, timeout: float) -> bytes:
    """Types the password each time that `admin` asks for it, until the prompt is back. Returns what came after the last
    answer. `vm`: anything with `log` and `type`."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        seen = vm.log()[start:]
        if question := QUESTION.search(seen):
            start += question.end()
            time.sleep(0.3)
            vm.type(PASSWORD + "\n")
        elif PROMPT.search(seen):
            return seen
        else:
            time.sleep(0.05)
    raise GuestError(f"`admin` does not end: {vm.log()[-300:].decode('utf-8', 'replace')}")


def ask(qmp: socket.socket, command: str, arguments: dict | None = None) -> object:
    """The answer of QEMU to a command. What it tells by itself may come before."""
    request = {"execute": command} | ({"arguments": arguments} if arguments else {})
    qmp.sendall((json.dumps(request) + "\r\n").encode())
    received = b""
    while True:
        received += qmp.recv(1 << 20)
        for line in received.split(b"\r\n")[:-1]:
            answer = json.loads(line)
            if "return" in answer or "error" in answer:
                return answer.get("return")


def monitor(qmp: socket.socket, line: str) -> str:
    """The answer of QEMU to a line of its monitor."""
    return str(ask(qmp, "human-monitor-command", {"command-line": line}) or "")


@functools.cache
def symbols(kernel: Path) -> dict[str, int]:
    """Where the linker has put each thing of the kernel."""
    names = subprocess.run(["nm", "-C", kernel], capture_output=True, text=True, check=True).stdout
    return {name: int(at, 16) for at, name in re.findall(r"^([0-9a-f]+) \w (.+)$", names, re.M)}


def slide_of(registers: str, kernel: Path) -> int:
    """How far the kernel is from where it was linked: its interrupt table is in its image."""
    linked = next(at for name, at in symbols(kernel).items() if re.fullmatch(r"\S+::idt::IDT", name))
    return int(re.search(r"IDT= *([0-9a-f]+)", registers).group(1), 16) - linked


@functools.lru_cache
def host_tool(package: str) -> Path:
    """A program of this repository for the host, as its sources are now: one of before makes disks that the kernel refuses."""
    subprocess.run(["cargo", "build", "--locked", "-p", package], cwd=REPO, check=True, capture_output=True)
    return REPO / "target/debug" / package


BUSES = {
    "virtio": f"virtio-blk-pci,drive=exofs0,{BLOCK}",
    "nvme": "nvme,drive=exofs0,serial=exo,addr=0x10",
    "sata": "ide-hd,drive=exofs0,bus=ide.0",
    "ide": "ide-hd,drive=exofs0,bus=ide.0,unit=0",
    # A stick: the kernel has no driver for it. The controller is `qemu-xhci,id=usb`.
    "usb": "usb-storage,drive=exofs0,bus=usb.0,removable=on",
}


class Machine:
    """Boots `iso` with `disk` as root. `disk` is written to: give a copy.

    `write_log`: records every write and flush of the disk (QEMU `blklogwrites`).
    `bus`: how the disk is plugged in (see `BUSES`).
    `ps2`: False for a recent PC, without the old keyboard controller: plug a USB one with `extra`.
    `fault`: every request of this kind fails, `write`, `read` or `flush`.
    `iommu`: more options of the IOMMU. `pt=off`: it has no way to let a device through.
    """

    def __init__(self, iso: Path, disk: Path, *, smp: int = 2, mem: str = "2G",
                 extra: tuple[str, ...] = (), write_log: Path | None = None, bus: str = "virtio",
                 fault: str | None = None, ps2: bool = True, iommu: str = "") -> None:
        self.work = Path(tempfile.mkdtemp(prefix="exo-guest-"))
        self.e9, qmp = self.work / "e9.log", self.work / "qmp.sock"
        if write_log:
            drive = [
                "-blockdev", f"driver=file,node-name=f0,filename={disk}",
                "-blockdev", f"driver=file,node-name=l0,filename={write_log}",
                "-blockdev", "driver=blklogwrites,node-name=exofs0,file=f0,log=l0,"
                "log-sector-size=512,log-super-update-interval=1",
            ]
        elif fault:
            drive = ["-blockdev", f"driver=blkdebug,node-name=exofs0,image.driver=file,image.filename={disk},"
                     f"inject-error.0.event=none,inject-error.0.iotype={fault},inject-error.0.errno=5"]
        else:
            drive = ["-drive", f"if=none,file={disk},format=raw,id=exofs0,cache=writeback"]
        # An IDE disk belongs to an older machine, without IOMMU.
        machine = ["pc"] if bus == "ide" else ["q35" if ps2 else "q35,i8042=off", "-device", f"intel-iommu,intremap=off,caching-mode=on{iommu and ',' + iommu}"]
        cmd = [
            "qemu-system-x86_64", "-machine", *machine,
            "-smp", str(smp), "-m", mem, "-boot", "d", "-vga", "std", "-serial", "null",
            "-monitor", "none", "-display", "none", "-no-reboot", "-debugcon", f"file:{self.e9}",
            "-qmp", f"unix:{qmp},server=on,wait=off", *drive,
            "-device", BUSES[bus], "-cdrom", str(iso), *extra,
        ]
        with (self.work / "qemu.log").open("wb") as out:
            self.proc = subprocess.Popen(cmd, stdout=out, stderr=subprocess.STDOUT)
        for _ in range(100):
            if qmp.exists() or self.proc.poll() is not None:
                break
            time.sleep(0.1)
        if not qmp.exists():
            raise GuestError((self.work / "qemu.log").read_text(errors="replace")[-500:])
        self.qmp = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.qmp.connect(str(qmp))
        self.qmp.settimeout(10)
        self.qmp.recv(65536)
        self._qmp("qmp_capabilities")

    def __enter__(self) -> "Machine":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def _qmp(self, command: str, arguments: dict | None = None) -> None:
        try:
            ask(self.qmp, command, arguments)
        except OSError as err:
            time.sleep(0.5)
            raise GuestError("the machine stopped" if self.is_off() else f"QEMU does not answer: {err}") from err

    def monitor(self, line: str) -> str:
        return monitor(self.qmp, line)

    def log(self) -> bytes:
        return ANSI.sub(b"", self.e9.read_bytes()) if self.e9.exists() else b""

    def is_off(self) -> bool:
        """The machine has stopped. A crash of QEMU is not a machine that stops: whatever a guest does, QEMU must
        not follow a wrong pointer."""
        code = self.proc.poll()
        if code in (-signal.SIGSEGV, -signal.SIGABRT):
            raise GuestError(f"{QEMU_CRASHED} ({signal.Signals(-code).name}): "
                             + (self.work / "qemu.log").read_text(errors="replace")[-300:])
        return code is not None

    def wait(self, needle: bytes, timeout: float, start: int = 0) -> bool:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if needle in self.log()[start:]:
                return True
            if self.is_off():
                return False
            time.sleep(0.2)
        return False

    def boot(self, timeout: float = 180) -> "Machine":
        if not (self.wait(b"Exo-OS userspace console ready", timeout) and self.wait(b"exosh:", 60)):
            raise GuestError("no shell: " + self.log()[-400:].decode("utf-8", "replace"))
        time.sleep(2)
        return self

    def type(self, text: str) -> None:
        for ch in text:
            keys = [{"type": "qcode", "data": k} for k in KEYS.get(ch, [ch])]
            self._qmp("send-key", {"keys": keys, "hold-time": 30})
            time.sleep(0.09)

    def _type_and_see(self, letters: str) -> bool:
        with self.e9.open("rb") as console:
            # A place in the bytes: in the text, it moves when the end of a colour code arrives.
            console.seek(0, 2)
            seen, deadline = b"", time.time() + 25
            self.type(letters)
            while time.time() < deadline:
                seen += console.read()
                # A server may write something at the same moment.
                if letters.replace(" ", "").encode() in re.sub(rb"[^\x21-\x7e]", b"", ANSI.sub(b"", seen)):
                    return True
                time.sleep(0.02)
        return False

    def start(self, text: str) -> int:
        """Types a command and presses Enter. Returns where its output starts in the log."""
        for _ in range(5):
            # The keyboard of QEMU keeps 16 bytes and forgets the next ones, and a letter with its Shift is
            # six of them: no more than two letters before the machine has shown them.
            if all(self._type_and_see(text[at:at + 2]) for at in range(0, len(text), 2)):
                break
            # On a busy host, the guest may miss that a key went up. Half a command must not be run.
            for keys in (["shift"], ["ctrl", "c"]):
                self._qmp("send-key", {"keys": [{"type": "qcode", "data": key} for key in keys], "hold-time": 30})
                time.sleep(0.5)
        else:
            raise GuestError(f"console does not echo {text!r}: {self.log()[-400:].decode('utf-8', 'replace')}")
        start = len(self.log())
        self.type("\n")
        return start

    def run(self, text: str, timeout: float = 60) -> str:
        """Runs a command and returns what it printed, once the prompt is back."""
        start = self.start(text)
        deadline = time.time() + timeout
        while time.time() < deadline:
            out = self.log()[start:]
            if PROMPT.search(out):
                lines = out.decode("utf-8", "replace").replace("\r", "\n").split("\n")
                return "\n".join(line.strip() for line in lines[:-1] if line.strip())
            if self.is_off():
                raise GuestError(f"the machine stopped during {text!r}")
            time.sleep(0.05)
        raise GuestError(f"no answer to {text!r}: {self.log()[-300:].decode('utf-8', 'replace')}")

    def admin(self, command: str, timeout: float = 90) -> str:
        """Runs `admin command` and returns what it printed. The console alone cannot change anything of the system."""
        for _ in range(3):
            out = answer(self, self.start(f"admin {command}"), timeout)
            text = "\n".join(line.strip() for line in out.decode("utf-8", "replace").replace("\r", "\n").split("\n")[:-1] if line.strip())
            # The letters are not shown: one can be lost on a busy host.
            if "they are not the same" not in text and "wrong password" not in text:
                return text
        raise GuestError(f"the password is never right: {text}")

    def restart(self, server: str) -> str | None:
        """`init` ends a server and starts another one. None once it is done: the new one has another number."""
        def number() -> str | None:
            # `ps` cuts names after 16 characters.
            found = re.search(rf"^(\d+)\s+{server[:16]}", self.run("ps"), re.M)
            return found and found[1]

        before = number()
        out = self.admin(f"restart {server}")
        after = number()
        return None if before and after and before != after else f"{server} was {before}, and is {after}: {out}"

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait()
        shutil.rmtree(self.work, ignore_errors=True)
