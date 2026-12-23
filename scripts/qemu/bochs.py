"""One Exo-OS machine in Bochs, driven like `guest.Machine`: same `boot`, `run`, `log`.

Bochs interprets every instruction and models an older PC (i440fx, IDE, PS/2, e1000). It is
slow, and stricter than QEMU in other places: a second opinion. Needs Bochs 3 with the `rfb`
display, named by `$BOCHS`: the BIOS of the 2.7 package of Ubuntu 24.04 crashes at start.
"""
from __future__ import annotations

import os
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from guest import GuestError, Machine

KEYSYMS = {"\n": 0xFF0D}
BIOS = ("/usr/share/bochs/BIOS-bochs-latest", "/usr/share/vgabios/vgabios.bin")


class Bochs(Machine):
    def __init__(self, iso: Path, disk: Path | None = None, *, cpu: str = "corei7_icelake_u", smp: int = 1,
                 megs: int = 1024, config: str = "") -> None:
        self.work = Path(tempfile.mkdtemp(prefix="exo-bochs-"))
        self.e9 = self.work / "e9.log"
        self.disk = disk
        binary = os.environ.get("BOCHS") or shutil.which("bochs")
        if not binary:
            raise GuestError("bochs is not installed")
        share = Path(binary).resolve().parents[1] / "share"
        bios = next(p for p in (share / "bochs/BIOS-bochs-latest", Path(BIOS[0])) if p.exists())
        vga = next(p for p in (share / "bochs/VGABIOS-lgpl-latest.bin", Path("/usr/share/bochs/VGABIOS-lgpl-latest"),
                               Path(BIOS[1])) if p.exists())
        root = f"ata0-master: type=disk, path={disk}, mode=flat, cylinders=0\n" if disk else ""
        (self.work / "bochsrc").write_text(f"""config_interface: textconfig
display_library: rfb, options="timeout=30"
romimage: file={bios}
vgaromimage: file={vga}
vga: extension=vbe, update_freq=1
cpu: model={cpu}, count={smp}, ips=100000000, reset_on_triple_fault=0, ignore_bad_msrs=1
megs: {megs}
clock: sync=none, time0=utc
ata0: enabled=1, ioaddr1=0x1f0, ioaddr2=0x3f0, irq=14
ata1: enabled=1, ioaddr1=0x170, ioaddr2=0x370, irq=15
{root}ata1-master: type=cdrom, path={iso}, status=inserted
boot: cdrom
port_e9_hack: enabled=1
log: bochs.log
panic: action=fatal
error: action=report
info: action=report
debug: action=ignore
{config}
""")
        with self.e9.open("wb") as out:
            self.proc = subprocess.Popen([binary, "-q", "-f", "bochsrc"], cwd=self.work, stdin=subprocess.PIPE,
                                         stdout=out, stderr=subprocess.STDOUT)
        try:
            self.screen = self._connect()
        except GuestError:
            self.close()
            raise
        threading.Thread(target=self._drain, daemon=True).start()
        self.proc.stdin.write(b"c\n")  # a build with the debugger waits for this
        self.proc.stdin.flush()

    def _connect(self) -> socket.socket:
        """The display says in its log on which port it listens."""
        log = self.work / "bochs.log"
        for _ in range(200):
            text = log.read_text(errors="replace") if log.exists() else ""
            if port := re.search(r"listening on port (\d+)|port (59\d\d)", text):
                try:
                    screen = socket.create_connection(("127.0.0.1", int(port[1] or port[2])), 2)
                    screen.settimeout(10)
                    screen.recv(12)
                    screen.sendall(b"RFB 003.003\n")
                    screen.recv(4)
                    screen.sendall(b"\x01")
                    screen.recv(4096)
                    return screen
                except OSError:
                    pass
            time.sleep(0.1)
        raise GuestError("no Bochs display: " + (log.read_text(errors="replace")[-600:] if log.exists() else "no log"))

    def _drain(self) -> None:
        self.screen.settimeout(None)
        try:
            while self.screen.recv(65536):
                pass
        except OSError:
            pass

    def boot(self, timeout: float = 900) -> "Bochs":
        super().boot(timeout)
        return self

    def type(self, text: str) -> None:
        for ch in text:
            for down in (1, 0):
                self.screen.sendall(struct.pack(">BBHI", 4, down, 0, KEYSYMS.get(ch, ord(ch))))
                time.sleep(0.12)

    def run(self, text: str, timeout: float = 240) -> str:
        return super().run(text, timeout)

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait()
        if self.disk:
            Path(f"{self.disk}.lock").unlink(missing_ok=True)  # left behind by `kill`
        shutil.rmtree(self.work, ignore_errors=True)
