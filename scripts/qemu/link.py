"""A slow and lossy link between a guest and the TCP/IP stack of Linux.

The user network of QEMU answers in place of the other side: it has no delay, no loss, and never
sends fragments. Here every frame crosses this program, which delays or loses it. Needs root and
`/dev/net/tun`.
"""
from __future__ import annotations

import fcntl
import heapq
import os
import random
import select
import socket
import struct
import threading
import time
from pathlib import Path

HOST = "10.0.2.2"
TUNSETIFF, IFF_TAP, IFF_NO_PI = 0x400454CA, 0x2, 0x1000
SIOCSIFADDR, SIOCSIFNETMASK, SIOCSIFFLAGS, IFF_UP_RUNNING = 0x8916, 0x891C, 0x8914, 0x41


def available() -> bool:
    return os.geteuid() == 0 and Path("/dev/net/tun").exists()


class Link:
    """`qemu` is the option of QEMU. Delay in seconds one way, loss as a share of the frames."""

    def __init__(self, name: str = "exolink0", *, delay: float = 0, loss: float = 0, seed: int = 1) -> None:
        self.delay, self.loss, self.frames, self.lost = delay, loss, 0, 0
        self.seen: list[bytes] = []  # first bytes of what the guest sends
        self.random = random.Random(seed)
        self.tap = os.open("/dev/net/tun", os.O_RDWR | os.O_NONBLOCK)
        fcntl.ioctl(self.tap, TUNSETIFF, struct.pack("16sH22x", name.encode(), IFF_TAP | IFF_NO_PI))
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control:
            for request, address in ((SIOCSIFADDR, HOST), (SIOCSIFNETMASK, "255.255.255.0")):
                fcntl.ioctl(control, request, struct.pack("16sH2x4s16x", name.encode(), socket.AF_INET, socket.inet_aton(address)))
            fcntl.ioctl(control, SIOCSIFFLAGS, struct.pack("16sH22x", name.encode(), IFF_UP_RUNNING))
        self.guest = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.guest.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1 << 22)
        self.guest.bind(("127.0.0.1", 0))
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            probe.bind(("127.0.0.1", 0))
            self.peer = probe.getsockname()
        self.guest.setblocking(False)
        self.qemu = (f"dgram,id=net0,local.type=inet,local.host=127.0.0.1,local.port={self.peer[1]},"
                     f"remote.type=inet,remote.host=127.0.0.1,remote.port={self.guest.getsockname()[1]}")
        # Gets each frame of the guest first: see `hostile_peer.py`.
        self.intercept = None
        self.stopped = False
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self) -> None:
        waiting: list[tuple[float, int, bool, bytes]] = []
        while not self.stopped:
            pause = max(0, waiting[0][0] - time.monotonic()) if waiting else 0.05
            select.select([self.tap, self.guest], [], [], pause)
            for to_guest in (True, False):
                for _ in range(64):
                    try:
                        frame = os.read(self.tap, 65536) if to_guest else self.guest.recv(65536)
                    except OSError:
                        break
                    self.frames += 1
                    if not to_guest and len(self.seen) < 100_000:
                        self.seen.append(frame[:64])
                    answers = None if to_guest or not self.intercept else self.intercept(frame)
                    if answers is not None:
                        waiting += [(time.monotonic(), self.frames, True, answer) for answer in answers]
                        heapq.heapify(waiting)
                        continue
                    if self.random.random() < self.loss:
                        self.lost += 1
                    else:
                        heapq.heappush(waiting, (time.monotonic() + self.delay, self.frames, to_guest, frame))
            if self.intercept:
                for frame in self.intercept.tick():
                    self.frames += 1
                    heapq.heappush(waiting, (time.monotonic(), self.frames, True, frame))
            while waiting and waiting[0][0] <= time.monotonic():
                _, _, to_guest, frame = heapq.heappop(waiting)
                try:
                    self.guest.sendto(frame, self.peer) if to_guest else os.write(self.tap, frame)
                except OSError:
                    self.lost += 1

    def first_numbers(self) -> list[tuple[int, int]]:
        """Source port and first sequence number of every TCP connection that the guest opened."""
        found = {}
        for frame in self.seen:
            if frame[12:14] == b"\x08\x00" and frame[23] == 6 and frame[14] == 0x45 and frame[47] & 0x12 == 0x02:
                port, number = struct.unpack("!H2xI", frame[34:42])
                found.setdefault((port, number), None)
        return list(found)

    def close(self) -> None:
        self.stopped = True
        self.thread.join()
        os.close(self.tap)
        self.guest.close()

    def __enter__(self) -> "Link":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()
