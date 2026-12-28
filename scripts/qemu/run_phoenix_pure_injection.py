#!/usr/bin/env python3
"""External Ring 0 fault injection against an UNMODIFIED `EXO_PROFILE=pure` release image.

The guest image contains no injection hook (`phoenix-fault-injection` is off). Every fault is
injected from the host through QEMU's GDB stub, then the guest is observed from the outside:
port 0xE9 log, shell round-trips typed through QMP, and vCPU registers read over GDB.

Cases:
  control   no fault: proves the harness and the shell round-trip work
  switch    voluntary `admin switch` (SYS_PHOENIX_FORCE): positive control of the cycle
  switch-cut  a fault in the middle of a switch, while the other processors are stopped: they go on, and the next
            switch works
  switch-deaf  a processor loops with its interrupts off when a switch asks everybody to stop: the switch is made, and
            no processor is lost
  ud2       one vCPU is diverted, inside a system call, to an existing `ud2` of the kernel .text
  pf        one vCPU is diverted, inside a system call, to an unmapped kernel address (#PF)
  deadlock  one vCPU is parked in Ring 0 on a `jmp $` with IF=0; needs --smp 2 or more, and
            --observe longer than the 10 s detection threshold
  deadlock-lock  same, while a kernel lock is held: the others must get it
  loop      same as `deadlock` with interrupts on: the timer still runs, but nothing else does
  loop-lock same, while a kernel lock is held
  uptr      a program asks ExoFS to write its answer into kernel memory, then into a page it can
            only read: the kernel must refuse both and leave the program alive
  text      a kernel function is overwritten, then executed twice: the first fault must repair it
  mirror    same, but the reference copy is corrupted too: the kernel must say so, and give its place to its spare one
  panic     one vCPU is diverted, inside a system call, to an existing `Option::unwrap()` panic
  server    `ud2` inside a system call of a system server (--server)
  lock      `ud2` while a kernel lock is held: the others must get it
  irq       `ud2` inside the timer interrupt: the clock must go on
  counters  no fault: at many system call entries, no task may still be charged with a lock
  heal      voluntary switch, then .text corruption (not executed), then a second switch
  heal-cold .text corruption (not executed) before the very first switch, then one switch

Exit code: 0 when the guest behaves as expected (shell alive, .text clean, and no program ended; for
`mirror`, an explicit reason, then a new shell), 1 otherwise, 2 on a harness error.

Usage (after `make iso-release`, default profile `pure`; needs qemu-system-x86, binutils):
  python3 scripts/qemu/run_phoenix_pure_injection.py --case ud2 --out target/qemu/injection
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

from guest import answer, ask, monitor, slide_of

KEYS = {
    "\n": ["ret"], " ": ["spc"], "/": ["slash"], ".": ["dot"], "-": ["minus"],
    "_": ["shift", "minus"],
}
ANSI = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")
CASES = ("control", "switch", "switch-cut", "switch-deaf", "ud2", "pf", "deadlock", "deadlock-lock", "loop", "loop-lock", "text", "mirror", "panic", "server", "lock", "irq", "counters", "heal", "heal-cold", "uptr")


class HarnessError(RuntimeError):
    pass


class Gdb:
    """Minimal GDB remote-serial client (all-stop, thread id == vCPU index + 1)."""

    def __init__(self, port: int) -> None:
        for _ in range(100):
            try:
                self.sock = socket.create_connection(("127.0.0.1", port), timeout=20)
                break
            except OSError:
                time.sleep(0.1)
        else:
            raise HarnessError("GDB stub unreachable")
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = b""
        self.slide = 0
        # Ask for the target description so QEMU exposes the full x86-64 register file.
        self.cmd("qSupported:multiprocess-;vContSupported+;xmlRegisters=i386")
        self.cmd("qXfer:features:read:target.xml:0,ffb")

    def _send(self, payload: str) -> None:
        raw = payload.encode()
        self.sock.sendall(b"$" + raw + b"#" + f"{sum(raw) & 0xFF:02x}".encode())

    def _recv(self, timeout: float) -> str:
        deadline = time.time() + timeout
        while True:
            start = self.buf.find(b"$")
            end = self.buf.find(b"#", start + 1) if start >= 0 else -1
            if end >= 0 and len(self.buf) >= end + 3:
                packet = self.buf[start + 1 : end]
                self.buf = self.buf[end + 3 :]
                self.sock.sendall(b"+")
                return packet.decode("latin1")
            left = deadline - time.time()
            if left <= 0:
                raise TimeoutError("GDB stub timeout")
            self.sock.settimeout(left)
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout as exc:
                raise TimeoutError("GDB stub timeout") from exc
            if not chunk:
                raise HarnessError("GDB stub closed")
            self.buf += chunk

    def cmd(self, payload: str, timeout: float = 20) -> str:
        self._send(payload)
        return self._recv(timeout)

    def stop(self) -> str:
        self.sock.sendall(b"\x03")
        return self._recv(20)

    def cont(self) -> None:
        self._send("vCont;c")

    def wait_stop(self, timeout: float) -> str:
        return self._recv(timeout)

    def threads(self) -> list[str]:
        out, reply = [], self.cmd("qfThreadInfo")
        while reply.startswith("m"):
            out += reply[1:].split(",")
            reply = self.cmd("qsThreadInfo")
        return out

    def regs(self, tid: str) -> dict[str, int]:
        self.cmd(f"Hg{tid}")
        raw = bytes.fromhex(self.cmd("g")[: (17 * 8 + 7 * 4) * 2].replace("x", "0"))
        names = ("rax rbx rcx rdx rsi rdi rbp rsp r8 r9 r10 r11 r12 r13 r14 r15 rip").split()
        regs = {n: int.from_bytes(raw[i * 8 : i * 8 + 8], "little") for i, n in enumerate(names)}
        regs["eflags"] = int.from_bytes(raw[136:140], "little")
        regs["cs"] = int.from_bytes(raw[140:144], "little")
        return regs

    def set_reg(self, tid: str, number: int, value: int, size: int = 8) -> None:
        self.cmd(f"Hg{tid}")
        if self.cmd(f"P{number:x}={value.to_bytes(size, 'little').hex()}") != "OK":
            raise HarnessError(f"cannot write register {number}")

    def _memory(self, addr: int, request: str) -> str:
        """A processor that runs a program does not see the kernel: its image and the physmap are read as
        physical memory."""
        for start, size in ((self.slide, 128 << 20), (0xFFFF_8000_0000_0000, 64 << 40)):
            if self.slide and start <= addr < start + size:
                self.cmd("Qqemu.PhyMemMode:1")
                reply = self.cmd(request.format(addr - start))
                self.cmd("Qqemu.PhyMemMode:0")
                return reply
        return self.cmd(request.format(addr))

    def read(self, addr: int, size: int) -> bytes:
        reply = self._memory(addr, f"m{{:x}},{size:x}")
        if reply.startswith("E"):
            raise HarnessError(f"cannot read {addr:#x}: {reply}")
        return bytes.fromhex(reply)

    def write(self, addr: int, data: bytes) -> None:
        if self._memory(addr, f"M{{:x}},{len(data):x}:{data.hex()}") != "OK":
            raise HarnessError(f"cannot write {addr:#x}")

    def hbreak(self, addr: int, on: bool) -> None:
        if self.cmd(f"{'Z' if on else 'z'}1,{addr:x},1") != "OK":
            raise HarnessError(f"hardware breakpoint refused at {addr:#x}")


class Symbols:
    def __init__(self, elf: Path) -> None:
        self.elf = elf
        self.slide = 0
        self.table: list[tuple[int, int, str]] = []
        out = subprocess.run(
            ["nm", "-S", "-C", "--defined-only", str(elf)], capture_output=True, text=True, check=True
        ).stdout
        for line in out.splitlines():
            parts = line.split(None, 3)
            if len(parts) == 4 and parts[2].lower() in "tdbr":
                self.table.append((int(parts[0], 16), int(parts[1], 16), parts[3]))
            elif len(parts) >= 3 and len(parts[1]) == 1 and parts[1].lower() in "tdbr":
                self.table.append((int(parts[0], 16), 0, " ".join(parts[2:])))
        self.table.sort()

    def move(self, slide: int) -> None:
        """The kernel draws its place at each start."""
        self.slide = slide
        self.table = [(start + slide, size, name) for start, size, name in self.table]

    def find(self, suffix: str) -> int:
        hits = [a for a, _, n in self.table if n == suffix or n.endswith("::" + suffix) or (">::" in suffix and n.endswith(suffix))]
        if not hits:
            raise HarnessError(f"symbol not found: {suffix}")
        return hits[0]

    def at(self, addr: int) -> str:
        for start, size, name in self.table:
            if start <= addr < start + max(size, 1):
                return f"{name}+{addr - start:#x}"
        before = [row for row in self.table if row[0] <= addr]
        return f"after {before[-1][2]}+{addr - before[-1][0]:#x}" if before else "?"

    def existing_code(self, pattern: str) -> int:
        """Address of the first kernel instruction matching `pattern` in the disassembly."""
        dis = subprocess.run(
            ["objdump", "-d", "--no-show-raw-insn", "-j", ".text", str(self.elf)],
            capture_output=True, text=True,
        ).stdout
        match = re.search(r"^\s*([0-9a-f]+):\s+" + pattern, dis, re.M)
        if not match:
            raise HarnessError(f"no kernel instruction matches {pattern!r}")
        return int(match.group(1), 16) + self.slide


class Guest:
    def __init__(self, args: argparse.Namespace, case: str, work: Path) -> None:
        self.e9 = work / "e9.log"
        self.qemu_log = work / "qemu.log"
        disk = work / "disk.img"
        shutil.copyfile(args.disk, disk)
        qmp = work / "qmp.sock"
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.cmdline = [
            "qemu-system-x86_64", "-machine", "q35",
            "-device", "intel-iommu,intremap=off,caching-mode=on",
            "-smp", str(args.smp), "-m", "2G", "-boot", "d", "-vga", "std",
            "-serial", "null", "-monitor", "none", "-display", "none",
            "-no-reboot", "-no-shutdown", "-debugcon", f"file:{self.e9}",
            "-qmp", f"unix:{qmp},server=on,wait=off", "-gdb", f"tcp:127.0.0.1:{self.port}",
            "-drive", f"if=none,file={disk},format=raw,id=exofs0,cache=writeback",
            "-device", "virtio-blk-pci,drive=exofs0,disable-modern=on,disable-legacy=off,"
            "indirect_desc=off,event_idx=off,queue-size=16",
            "-netdev", "user,id=exovirtio",
            "-device", "virtio-net-pci-non-transitional,netdev=exovirtio,mac=02:45:58:4f:00:01",
            "-cdrom", str(args.iso),
        ]
        self.proc = subprocess.Popen(
            self.cmdline, stdout=self.qemu_log.open("wb"), stderr=subprocess.STDOUT
        )
        for _ in range(100):
            if qmp.exists():
                break
            time.sleep(0.1)
        self.qmp = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.qmp.connect(str(qmp))
        self.qmp.settimeout(10)
        self.qmp.recv(65536)
        self._qmp("qmp_capabilities")

    def _qmp(self, command: str, arguments: dict | None = None) -> None:
        ask(self.qmp, command, arguments)

    def log(self) -> bytes:
        return ANSI.sub(b"", self.e9.read_bytes()) if self.e9.exists() else b""

    def wait(self, needle: bytes, timeout: float, start: int = 0) -> bool:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if needle in self.log()[start:]:
                return True
            if self.proc.poll() is not None:
                return False
            time.sleep(0.25)
        return False

    def wait_count(self, needle: bytes, count: int, timeout: float, start: int) -> bool:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.log()[start:].count(needle) >= count:
                return True
            time.sleep(0.25)
        return False

    def type(self, text: str) -> None:
        for ch in text:
            self._qmp("send-key", {
                "keys": [{"type": "qcode", "data": k} for k in KEYS.get(ch, [ch])], "hold-time": 40,
            })
            time.sleep(0.22)

    def command(self, text: str, before_enter=lambda: None) -> None:
        """Types a command on a fresh prompt and checks the echo before pressing Enter.

        The first key after a GDB resume may be lost, so a mangled line is erased and retyped.
        """
        for _ in range(4):
            time.sleep(1)
            self.type("\n")
            time.sleep(1)
            start = len(self.log())
            self.type(text)
            time.sleep(1)
            echoed = re.sub(rb"[^\x21-\x7e]", b"", self.log()[start:])
            if text.replace(" ", "").encode() in echoed:
                before_enter()
                self.type("\n")
                return
        raise HarnessError(f"guest never echoed {text!r} intact")

    def alive(self, token: str, timeout: float) -> bool:
        """Shell round-trip. The token must come back on its own output line, not only as echo."""
        start = len(self.log())
        self.type(f"echo {token}\n")
        deadline = time.time() + timeout
        pattern = re.compile(rb"[\r\n]" + token.encode() + rb"[\r\n]")
        while time.time() < deadline:
            if pattern.search(self.log()[start:]):
                return True
            time.sleep(0.25)
        return False

    def server_pid(self, name: str) -> int:
        """Latest PID announced by init for `name`."""
        found = re.findall(rb"init: (?:ready|spawned) " + name.encode() + rb" pid=(\d+)", self.log())
        if not found:
            raise HarnessError(f"init never announced {name}")
        return int(found[-1])

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait()


def cpu_report(gdb: Gdb, sym: Symbols, samples: int = 4) -> list[str]:
    """Samples every vCPU a few times, one second apart, to tell a halted CPU from an idle one."""
    seen: dict[str, list[str]] = {}
    for _ in range(samples):
        gdb.stop()
        for tid in gdb.threads():
            r = gdb.regs(tid)
            seen.setdefault(tid, []).append(
                f"CPL{r['cs'] & 3} IF={r['eflags'] >> 9 & 1} rip={r['rip']:#x} {sym.at(r['rip'])}"
            )
        gdb.cont()
        time.sleep(1)
    out = []
    for tid, rows in seen.items():
        uniq = list(dict.fromkeys(rows))
        out.append(f"vCPU{int(tid, 16) - 1}: {len(uniq)} distinct state(s) in {samples} samples")
        out += [f"    {row}" for row in uniq[:3]]
    return out


def voluntary_switch(guest: Guest) -> None:
    for _ in range(3):
        typed: list[int] = []
        # The prompts before the command are not the answer to it.
        guest.command("admin switch", lambda: typed.append(len(guest.log())))
        said = answer(guest, typed[0], 60)
        # The letters are not shown: one can be lost on a busy host.
        if b"they are not the same" not in said and b"wrong password" not in said:
            break
    if b"switch completed" not in said:
        raise HarnessError("voluntary switch did not complete")


def disturb_a_switch(case: str, guest: Guest, gdb: Gdb, sym: Symbols, entry: int, say) -> None:
    """`switch-cut`: sends the processor that makes a switch to an unmapped address, once the others are stopped. `switch-deaf`:
    another one, that had nothing to do, loops with its interrupts off when the switch begins."""
    said: list[str] = []

    def switch() -> None:
        try:
            voluntary_switch(guest)
        except HarnessError as error:
            said.append(str(error))

    gdb.stop()
    gdb.hbreak(entry, True)
    gdb.cont()
    typing = threading.Thread(target=switch)
    typing.start()
    tid = re.search(r"thread:([0-9a-f]+)", gdb.wait_stop(60)).group(1)
    gdb.hbreak(entry, False)
    say(f"vCPU{int(tid, 16) - 1} stopped in a switch, at {sym.at(gdb.regs(tid)['rip'])}")
    if case == "switch-cut":
        say("rip -> 0xffffdead00000000")
        gdb.set_reg(tid, 16, 0xFFFF_DEAD_0000_0000)
    else:
        # The first processor if it can be: the machine depends on it more than on the others.
        others = {other: gdb.regs(other) for other in gdb.threads() if other != tid}
        deaf = min((other for other, regs in others.items() if not regs["cs"] & 3), key=lambda other: int(other, 16), default=None)
        if deaf is None:
            raise HarnessError("all processors run programs")
        loop = find_self_jump(gdb, sym)
        say(f"vCPU{int(deaf, 16) - 1}, at {sym.at(others[deaf]['rip'])}: IF=0, rip -> {loop:#x} (`jmp $`)")
        gdb.set_reg(deaf, 17, others[deaf]["eflags"] & ~0x200, 4)
        gdb.set_reg(deaf, 16, loop)
    gdb.cont()
    typing.join()
    say(f"this switch: {said[0] if said else 'completed'}")
    if (case == "switch-cut") != bool(said):
        raise HarnessError("not what was expected of this switch")
    time.sleep(2)
    # One that was started again and that nobody has told what to do has no interrupt table of the kernel.
    tables = re.findall(r"IDT= *([0-9a-f]+)", monitor(guest.qmp, "info registers -a"))
    say(f"interrupt tables: {', '.join(tables)}")
    if len(set(tables)) != 1:
        raise HarnessError("a processor is lost")


def current_task(gdb: Gdb, sym: Symbols, cpu: int) -> tuple[int, int]:
    """(pid, kernel locks that it has) of the task running on `cpu`."""
    number = lambda at, size=8: int.from_bytes(gdb.read(at, size), "little")
    tcb = number(sym.find("CURRENT_THREAD_PER_CPU") + cpu * 8)
    if not tcb:
        return 0, 0
    # Its list (`scheduler/sync/held.rs`): from `gs:[0x58]` back to the entry that has nothing to call.
    areas = sym.find("percpu::PER_CPU_TABLE")
    end = number(areas + cpu * next(size for at, size, _ in sym.table if at == areas and size) // 256 + 0x58)
    held = 0
    while end and held < 64 and number(end - 16 * (held + 1) + 8):
        held += 1
    return number(tcb + 92, 4), held


def step_over(gdb: Gdb, tid: str, entry: int) -> None:
    gdb.hbreak(entry, False)
    gdb.cmd(f"vCont;s:{tid}")
    gdb.hbreak(entry, True)
    gdb.cont()


def check_counters(guest: Guest, gdb: Gdb, sym: Symbols, target: str, say) -> bool:
    """Samples system call entries under load: a task entering the kernel holds no lock."""
    entry = sym.find(target)
    gdb.stop()
    gdb.hbreak(entry, True)
    gdb.cont()
    seen: dict[int, int] = {}
    leaked: dict[int, int] = {}
    deadline = time.time() + 30
    while time.time() < deadline:
        tid = re.search(r"thread:([0-9a-f]+)", gdb.wait_stop(30)).group(1)
        pid, held = current_task(gdb, sym, int(tid, 16) - 1)
        seen[pid] = seen.get(pid, 0) + 1
        if held:
            leaked[pid] = held
        step_over(gdb, tid, entry)
    gdb.stop()
    gdb.hbreak(entry, False)
    gdb.cont()
    say(f"{sum(seen.values())} system call entries sampled over {len(seen)} processes")
    say(f"tasks charged with a lock at entry: {leaked or 'none'}")
    return not leaked


def check_user_pointers(guest: Guest, gdb: Gdb, sym: Symbols, target: str, say) -> bool:
    """Turns a system call of the shell into `exofs_path_resolve` with chosen output buffers."""
    entry = sym.find(target)
    size = 104  # PathResolveResult
    ok = True
    for name in ("own buffer", "kernel memory", "read-only page"):
        # Stopping at every system call would lose keys: start once the command is typed.
        guest.command("uname", lambda: (gdb.stop(), gdb.hbreak(entry, True), gdb.cont()))
        # The machine stops at each system call of everybody: on a slow computer, the shell needs its time.
        again = [time.time() + 50 * i for i in (1, 2, 3)]
        while True:
            if time.time() > again[0]:
                # A key can be lost while GDB stops the machine.
                if len(again) == 1:
                    raise HarnessError("the shell never ran `uname`")
                again.pop(0)
                guest.type("\n")
            tid = re.search(r"thread:([0-9a-f]+)", gdb.wait_stop(30)).group(1)
            regs = gdb.regs(tid)
            saved = gdb.read(regs["rdi"], 128)
            number, rsp, rip = (int.from_bytes(saved[o : o + 8], "little") for o in (0, 56, 120))
            if number == 63:  # uname: only the shell calls it
                break
            step_over(gdb, tid, entry)
        gdb.hbreak(entry, False)
        path = (rsp - 0x1400) & ~7  # ExoFS always reads 4096 bytes from here
        out = {"own buffer": path - 0x100, "kernel memory": sym.find("_exo_boot_stack_bottom"),
               "read-only page": rip & ~0xFFF}[name]
        kept = gdb.read(path, 16)
        # One that is there: otherwise the kernel says so, and never looks at the buffer.
        gdb.write(path, b"/bin/ls".ljust(16, b"\0"))
        before = gdb.read(out, size)
        frame = bytearray(saved)
        # rax = system call number, then rdi, rsi, rdx, r10.
        for off, value in ((0, 500), (40, path), (48, 0), (32, 0), (24, out)):
            frame[off : off + 8] = value.to_bytes(8, "little")
        gdb.write(regs["rdi"], bytes(frame))
        back = int.from_bytes(gdb.read(regs["rsp"], 8), "little")
        gdb.hbreak(back, True)
        gdb.cont()
        try:
            # Every system call returns there, on any processor: wait for this one.
            while True:
                stopped = re.search(r"thread:([0-9a-f]+)", gdb.wait_stop(15)).group(1)
                if stopped == tid and gdb.regs(stopped)["rsp"] == regs["rsp"] + 8:
                    break
                step_over(gdb, stopped, back)
        except TimeoutError:
            say(f"{name} at {out:#x}: the call never returned")
            gdb.stop()
            gdb.hbreak(back, False)
            gdb.cont()
            return False
        result = int.from_bytes(gdb.read(regs["rdi"], 8), "little", signed=True)
        changed = gdb.read(out, size) != before
        gdb.write(out, before)
        gdb.write(path, kept)
        gdb.write(regs["rdi"], bytes(8) + saved[8:])
        gdb.hbreak(back, False)
        gdb.cont()
        good = (result, changed) == ((0, True) if name == "own buffer" else (-14, False))
        ok &= good
        say(f"{name} at {out:#x}: returned {result}, memory {'WRITTEN' if changed else 'untouched'}"
            f" -> {'ok' if good else 'WRONG'}")
        time.sleep(1)
    return ok


def inject(case: str, guest: Guest, gdb: Gdb, sym: Symbols, target: str, server: str, say) -> bool:
    """Injects the fault. Returns False when corrupted .text was left unrepaired."""
    entry = sym.find(target)
    say(f"injection point: {target} = {entry:#x}")
    if case in ("switch-cut", "switch-deaf"):
        disturb_a_switch(case, guest, gdb, sym, entry, say)
        voluntary_switch(guest)
        return True
    if case == "heal":
        voluntary_switch(guest)
    gdb.stop()
    if case in ("text", "mirror", "heal", "heal-cold"):
        original = gdb.read(entry, 8)
        gdb.write(entry, b"\x0f\x0b" * 4)
        say(f".text corrupted at {entry:#x}: {original.hex()} -> {gdb.read(entry, 8).hex()}")
        if case == "mirror":
            copy = find_mirror(gdb, sym) + entry - sym.find("__text_start")
            if gdb.read(copy, 8) != original:
                raise HarnessError("reference copy not where expected")
            gdb.write(copy, b"\x90" * 8)
            say(f"reference copy corrupted at {copy:#x}")
        gdb.cont()
        if case == "mirror":
            try:
                guest.command("uname")
            except HarnessError:
                # The kernel looks at its own code: it may give its place before anybody runs what is damaged, or during the typing.
                if "code noyau irréparable".encode() not in guest.log():
                    raise
            return True
        if case == "text":
            for _ in range(2):
                guest.command("uname")
                time.sleep(3)
        else:
            voluntary_switch(guest)
        gdb.stop()
        now = gdb.read(entry, 8)
        gdb.cont()
        say(f".text at {entry:#x} afterwards: {now.hex()} -> {'RESTORED' if now == original else 'STILL CORRUPTED'}")
        return now == original
    wanted = guest.server_pid(server) if case == "server" else None
    gdb.hbreak(entry, True)
    gdb.cont()
    if wanted is None and case != "irq":
        guest.command("uname")
    deadline = time.time() + 60
    while True:
        tid = re.search(r"thread:([0-9a-f]+)", gdb.wait_stop(30)).group(1)
        regs = gdb.regs(tid)
        if regs["rip"] != entry or regs["cs"] & 3:
            raise HarnessError(f"unexpected stop: {regs}")
        pid, _ = current_task(gdb, sym, int(tid, 16) - 1)
        if wanted in (None, pid):
            break
        if time.time() > deadline:
            raise HarnessError(f"pid {wanted} never reached {target}")
        step_over(gdb, tid, entry)
    gdb.hbreak(entry, False)
    say(f"vCPU{int(tid, 16) - 1} stopped in Ring 0, pid {pid}, at {sym.at(regs['rip'])}")
    if case in ("ud2", "server", "lock", "irq"):
        dest = sym.existing_code("ud2")
        say(f"rip -> {dest:#x}, existing `ud2` bytes {gdb.read(dest, 2).hex()} ({sym.at(dest)}); .text untouched")
        gdb.set_reg(tid, 16, dest)
    elif case == "pf":
        say("rip -> 0xffffdead00000000 (unmapped)")
        gdb.set_reg(tid, 16, 0xFFFF_DEAD_0000_0000)
    elif case == "panic":
        callee = f"{sym.find('option::unwrap_failed') - sym.slide:x}"
        dest = sym.existing_code(rf"(?:lea|mov) .*%[re]di.*\n\s*[0-9a-f]+:\s+call\s+{callee}\b")
        say(f"rip -> {dest:#x}, existing `unwrap()` on None ({sym.at(dest)})")
        gdb.set_reg(tid, 16, dest)
    elif case.startswith(("deadlock", "loop")):
        loop = find_self_jump(gdb, sym)
        irqs = 0x200 if case.startswith("loop") else 0
        say(f"IF={irqs >> 9}, rip -> {loop:#x} (`jmp $`, {sym.at(loop)})")
        gdb.set_reg(tid, 17, regs["eflags"] & ~0x200 | irqs, 4)
        gdb.set_reg(tid, 16, loop)
    gdb.cont()
    return True


def find_mirror(gdb: Gdb, sym: Symbols) -> int:
    """Address of the sealed copy of .text: the pointer in GOLDEN_MIRROR leading to those bytes."""
    base = sym.find("golden_mirror::GOLDEN_MIRROR")
    size = next(s for a, s, _ in sym.table if a == base and s)
    head = gdb.read(sym.find("__text_start"), 64)
    state = gdb.read(base, size)
    for off in range(0, size - 7, 8):
        ptr = int.from_bytes(state[off : off + 8], "little")
        try:
            if ptr > 0x1000 and gdb.read(ptr, 64) == head:
                return ptr
        except HarnessError:
            continue
    raise HarnessError("sealed copy of .text not found")


def find_self_jump(gdb: Gdb, sym: Symbols) -> int:
    text = next(((a, s) for a, s, n in sym.table if n == "__text_start"), None)
    start = text[0] if text else sym.table[0][0]
    end = sym.find("__text_end")
    addr = start
    while addr < end:
        chunk = gdb.read(addr, min(1024, end - addr))
        pos = chunk.find(b"\xeb\xfe")
        if pos >= 0:
            return addr + pos
        addr += len(chunk) - 1 if len(chunk) > 1 else 1
    raise HarnessError("no `jmp $` byte pair in kernel .text")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--case", choices=CASES, required=True)
    ap.add_argument("--iso", type=Path, default=Path("exo-os.iso"))
    ap.add_argument("--disk", type=Path, default=Path("target/qemu/exofs-root.img"))
    ap.add_argument("--kernel", type=Path, default=Path("target/x86_64-unknown-none/release/exo-os-kernel"))
    ap.add_argument("--smp", type=int, default=4)
    ap.add_argument("--target", help="kernel function to stop at (default depends on the case)")
    ap.add_argument("--server", default="crypto_server", help="victim of the `server` case")
    ap.add_argument("--repeat", type=int, default=1, help="inject the same fault several times")
    ap.add_argument("--observe", type=float, default=30, help="seconds left to the guest to recover")
    ap.add_argument("--boot-timeout", type=float, default=600)
    ap.add_argument("--out", type=Path, help="directory receiving report and raw 0xE9 log")
    args = ap.parse_args()
    target = args.target or {
        "server": "syscall_rust_handler", "lock": "OpenFileTable>::take_one_for_exec",
        "deadlock-lock": "OpenFileTable>::take_one_for_exec",
        "loop-lock": "OpenFileTable>::take_one_for_exec",
        "switch-cut": "switch::give_back_the_machine",
        "switch-deaf": "exoledger::exo_ledger_append_p0", "irq": "rest_of_tick", "counters": "syscall_rust_handler", "uptr": "syscall_rust_handler",
    }.get(args.case, "sys_uname")

    lines: list[str] = []

    def say(msg: str) -> None:
        lines.append(msg)
        print(f"[{args.case}/smp{args.smp}] {msg}", flush=True)

    rc = 2
    work = Path(tempfile.mkdtemp(prefix="exo-inject-"))
    sym = Symbols(args.kernel)
    guest = Guest(args, args.case, work)
    try:
        t0 = time.time()
        if not guest.wait(b"Exo-OS userspace console ready", args.boot_timeout):
            raise HarnessError("guest never reached the shell")
        if not guest.wait(b"exosh:", 120):
            raise HarnessError("no shell prompt")
        # The last thing that anybody says at the start: later, it would be in the middle of what is typed.
        guest.wait(b"Desktop initial frame presented", 30)
        say(f"shell reached after {time.time() - t0:.0f} s")
        time.sleep(5)
        if not any(guest.alive(f"before{i}", 20) for i in range(3)):
            raise HarnessError("shell round-trip does not work before injection")
        say("shell round-trip OK before injection")

        gdb = Gdb(guest.port)
        gdb.slide = slide_of(monitor(guest.qmp, "info registers"), args.kernel)
        sym.move(gdb.slide)
        gdb.cont()
        mark = len(guest.log())
        text_clean = True
        if args.case == "switch":
            voluntary_switch(guest)
        elif args.case == "counters":
            for _ in range(5):
                guest.command("ls /bin")
            text_clean = check_counters(guest, gdb, sym, target, say)
        elif args.case == "uptr":
            text_clean = check_user_pointers(guest, gdb, sym, target, say)
        elif args.case != "control":
            for done in range(args.repeat):
                text_clean = inject(args.case, guest, gdb, sym, target, args.server, say)
                if args.repeat > 1:
                    # A deadlock is only broken after 10 s, and keys typed meanwhile are lost.
                    guest.wait_count("noyau maintenu".encode(), done + 1, 20, mark)
                    time.sleep(1)
            if args.repeat > 1:
                voluntary_switch(guest)
        time.sleep(args.observe)
        if args.case == "mirror":
            # The servers and the shell start again.
            guest.wait_count(b"service graph booted", guest.log()[:mark].count(b"service graph booted") + 1, 120, 0)

        survived = any(guest.alive(f"after{i}", 15) for i in range(3))
        after = guest.log()[mark:].decode("utf-8", "replace")
        say("guest 0xE9 output after injection:")
        for row in [r.rstrip() for r in after.replace("\r", "\n").splitlines() if r.strip()][:60]:
            say(f"    | {row[:400]}")
        for row in cpu_report(gdb, sym):
            say(row)
        say(f"RESURRECTION_OK printed: {'RESURRECTION_OK' in after}")
        say(f"tasks killed by ExoPhoenix: {after.count('tâche tuée')}")
        if args.case == "server":
            say(f"{args.server} is now pid {guest.server_pid(args.server)}")
        say(f"shell answers after injection: {survived}")
        verdict = "SURVIVED"
        if not survived:
            verdict = "DID NOT SURVIVE"
        elif not text_clean:
            verdict = {"counters": "LOCK COUNT LEAKED", "uptr": "USER POINTER NOT CHECKED"}.get(
                args.case, "ALIVE BUT .text LEFT CORRUPTED")
        say(f"VERDICT: {verdict}")
        rc = 0 if survived and text_clean else 1
        # The kernel may find the damage by itself, before anything has run it: then there is no fault at all.
        faults, is_found = after.count("Faute Ring 0"), "réparé avant toute faute" in after
        if args.case == "text" and faults != 1 and not (faults == 0 and is_found):
            say(f"the damaged function has failed {faults} times")
            rc = 1
        if "tâche tuée" in after:
            say("a program was ended, that had done nothing wrong")
            rc = 1
        if args.case == "mirror":
            why, how = after.find("code noyau irréparable"), after.find("noyau remplacé par sa copie intacte")
            is_replaced = survived and 0 <= why < how
            say(f"EXPECTED REPLACEMENT: {'explicit reason given, and a new kernel' if is_replaced else 'NOT DONE'}")
            rc = 0 if is_replaced else 1
    except (HarnessError, TimeoutError) as exc:
        say(f"HARNESS ERROR: {exc}")
        say("0xE9 tail: " + guest.log()[-1500:].decode("utf-8", "replace"))
    finally:
        guest.close()
        if args.out:
            args.out.mkdir(parents=True, exist_ok=True)
            stem = f"{args.case}{f'-x{args.repeat}' if args.repeat > 1 else ''}-smp{args.smp}"
            (args.out / f"{stem}.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
            (args.out / f"{stem}-e9.txt").write_bytes(guest.log())
        shutil.rmtree(work, ignore_errors=True)
    return rc


if __name__ == "__main__":
    sys.exit(main())
