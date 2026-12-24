"""A small machine with the kernel of Linux, on the same cable as a guest.

The user network of QEMU answers in place of the other side, and the kernel of the host may lack what is
to be checked (IPv6). This machine runs a Python program of this directory with the files of the host,
that it cannot change, and answers what it is asked.

`packages` holds a kernel and BusyBox, taken out of the packages of Ubuntu without installing them:

    apt-get download linux-image-VERSION-generic linux-modules-VERSION-generic busybox-static
    for deb in *.deb; do dpkg-deb -x "$deb" packages; done
"""
from __future__ import annotations

import ctypes
import json
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# In the order in which they need each other. What the kernel already has is not found, and not needed.
MODULES = ("netfs", "9pnet", "9pnet_virtio", "9p")
INIT = """#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev /host
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
for module in {modules}; do insmod /$module.ko; done
{setup}
mount -t 9p -o trans=virtio,version=9p2000.L,msize=262144,cache=loose,ro host /host
mount -t 9p -o trans=virtio,version=9p2000.L,msize=262144 work /host{work}
mount -t proc proc /host/proc; mount -t devtmpfs dev /host/dev
stty -F /dev/ttyS1 raw -echo
echo starting > /dev/ttyS1
PYTHONDONTWRITEBYTECODE=1 chroot /host {python} {program} {work} < /dev/ttyS1 > /dev/ttyS1
poweroff -f
"""


class PeerError(RuntimeError):
    pass


def decompressed(path: Path) -> bytes:
    data = path.read_bytes()
    if path.suffix != ".zst":
        return data
    zstd = ctypes.CDLL("libzstd.so.1")
    zstd.ZSTD_getFrameContentSize.restype = ctypes.c_ulonglong
    zstd.ZSTD_decompress.restype = ctypes.c_size_t
    zstd.ZSTD_decompress.argtypes = (ctypes.c_void_p, ctypes.c_size_t, ctypes.c_char_p, ctypes.c_size_t)
    out = ctypes.create_string_buffer(zstd.ZSTD_getFrameContentSize(data, ctypes.c_size_t(len(data))))
    size = zstd.ZSTD_decompress(out, len(out), data, len(data))
    if size != len(out):
        raise PeerError(f"cannot decompress {path}")
    return out.raw


def archive(files: dict[str, bytes]) -> bytes:
    """The first files of the kernel (`cpio`, `newc` format)."""
    out = b""
    for number, (name, data) in enumerate([*files.items(), ("TRAILER!!!", b"")], 1):
        mode = 0o040755 if name in ("bin", "dev") else 0o100755
        fields = (number, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name) + 1, 0)
        out += b"070701" + b"".join(b"%08X" % field for field in fields) + name.encode() + b"\0"
        out += b"\0" * (-len(out) % 4) + data
        out += b"\0" * (-len(out) % 4)
    return out


class LinuxPeer:
    """`setup`: commands of BusyBox that prepare the network. `netdev`: option of QEMU, with the name `net0`."""

    def __init__(self, packages: Path, program: Path, work: Path, netdev: str, setup: str) -> None:
        self.dir = Path(tempfile.mkdtemp(prefix="exo-linux-"))
        self.received = b""
        try:
            self._start(packages, program, work, netdev, setup)
        except BaseException:
            self.close()
            raise

    def _start(self, packages: Path, program: Path, work: Path, netdev: str, setup: str) -> None:
        kernel = max(packages.glob("boot/vmlinuz-*"), default=None)
        busybox = next(packages.glob("**/bin/busybox"), None)
        if not kernel or not busybox:
            raise PeerError(f"no kernel or no BusyBox in {packages}: see {__file__}")
        found = {name: next(packages.glob(f"**/{name}.ko*"), None) for name in MODULES}
        modules = {f"{name}.ko": decompressed(path) for name, path in found.items() if path}
        init = INIT.format(modules=" ".join(name.removesuffix(".ko") for name in modules), setup=setup, work=work,
                           python=sys.executable, program=program)
        files = {"bin": b"", "dev": b"", "bin/busybox": busybox.read_bytes(), "init": init.encode(), **modules}
        (self.dir / "initrd").write_bytes(archive(files))
        control = self.dir / "control.sock"
        with (self.dir / "qemu.log").open("wb") as out:
            self.proc = subprocess.Popen([
                "qemu-system-x86_64", "-cpu", "max", "-m", "512", "-display", "none", "-no-reboot", "-monitor", "none",
                "-kernel", str(kernel), "-initrd", str(self.dir / "initrd"), "-append", "console=ttyS0 panic=-1",
                "-serial", f"file:{self.dir / 'kernel.log'}", "-serial", f"unix:{control},server=on,wait=off",
                "-netdev", netdev, "-device", "virtio-net-pci,netdev=net0,mac=02:66:00:00:00:01",
                "-fsdev", "local,id=host,path=/,security_model=none,readonly=on,multidevs=remap",
                "-device", "virtio-9p-pci,fsdev=host,mount_tag=host",
                "-fsdev", f"local,id=work,path={work},security_model=none",
                "-device", "virtio-9p-pci,fsdev=work,mount_tag=work",
            ], stdout=out, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 20
        while not control.exists():
            if self.proc.poll() is not None or time.monotonic() > deadline:
                raise PeerError((self.dir / "qemu.log").read_text(errors="replace")[-500:])
            time.sleep(0.1)
        self.control = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.control.connect(str(control))
        self._answer(180)

    def _answer(self, timeout: float) -> object:
        deadline = time.monotonic() + timeout
        while True:
            line, end, rest = self.received.partition(b"\n")
            if end:
                self.received = rest
                if not line.startswith(b"{"):
                    continue
                answer = json.loads(line)
                if "error" in answer:
                    raise PeerError(answer["error"])
                return answer["done"]
            self.control.settimeout(max(0.01, deadline - time.monotonic()))
            try:
                got = self.control.recv(65536)
            except TimeoutError:
                got = b""
            if not got:
                raise PeerError("Linux does not answer: " + (self.received or self.kernel_log().encode())[-800:].decode("utf-8", "replace"))
            self.received += got

    def kernel_log(self) -> str:
        path = self.dir / "kernel.log"
        return path.read_text(errors="replace") if path.exists() else ""

    def ask(self, what: str, *args: object, timeout: float = 90) -> object:
        """Calls a method of the program."""
        self.control.sendall(json.dumps([what, *args]).encode() + b"\n")
        return self._answer(timeout)

    def close(self) -> None:
        if hasattr(self, "proc") and self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()
        shutil.rmtree(self.dir, ignore_errors=True)

    def __enter__(self) -> "LinuxPeer":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


def serve(program: object) -> None:
    """The other end of `ask`, inside Linux. The first answer says that everything is ready."""
    print(json.dumps({"done": "ready"}), flush=True)
    for line in sys.stdin:
        what, *args = json.loads(line)
        try:
            answer = {"done": getattr(program, what)(*args)}
        except Exception as err:  # said to the other side, where the check fails
            answer = {"error": f"{what}: {type(err).__name__}: {err}"}
        print(json.dumps(answer), flush=True)
