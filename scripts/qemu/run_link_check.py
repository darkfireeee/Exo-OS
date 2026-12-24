#!/usr/bin/env python3
"""Checks the network against the TCP/IP stack of Linux, over a slow link that loses frames.

The user network of QEMU (`run_network_check.py`) has neither delay nor loss. Here a round trip
takes 20 ms, and one frame out of a hundred may be lost. Also checked: large packets cut into
fragments, and that ports and sequence numbers cannot be guessed. Keys and policy are thrown
away, as in the other check. Needs root and `/dev/net/tun`: says so and stops otherwise.

Usage (after `make iso-release`):

    sudo python3 scripts/qemu/run_link_check.py [--iso exo-os.iso] [--work target/network-check]
"""
from __future__ import annotations

import argparse
import re
import shutil
import socket
import struct
import sys
import threading
import time
from pathlib import Path

import link
import run_network_check as network
from guest import REPO, GuestError, Machine

SOURCE, SINK = 15001, 15002
MIB = 1 << 20
SIZE = 8 * MIB
# Never the same block twice in a row: a block lost or repeated is seen.
DATA = b"".join(struct.pack("<Q", i * 0x9E3779B97F4A7C15 & (1 << 64) - 1) for i in range(SIZE // 8))


class Peer:
    """Sends or receives on the Linux side, and times it."""

    def __init__(self) -> None:
        self.received = b""
        self.seconds = 0.0
        self.listeners = [socket.create_server((link.HOST, port)) for port in (SOURCE, SINK)]
        for listener, work in zip(self.listeners, (self._send, self._receive)):
            threading.Thread(target=self._serve, args=(listener, work), daemon=True).start()

    def _serve(self, listener: socket.socket, work) -> None:
        while True:
            try:
                conn, _ = listener.accept()
            except OSError:
                return
            with conn:
                conn.settimeout(120)
                try:
                    work(conn)
                except OSError:
                    pass  # `tcping` hangs up at once; for the others, the size tells

    @staticmethod
    def _send(conn: socket.socket) -> None:
        conn.sendall(DATA)

    def _receive(self, conn: socket.socket) -> None:
        got, start = 0, time.monotonic()
        while block := conn.recv(1 << 16):
            got += len(block)
        self.received, self.seconds = got, time.monotonic() - start

    def close(self) -> None:
        for listener in self.listeners:
            listener.shutdown(socket.SHUT_RDWR)
            listener.close()


def large_ping(address: str, size: int, tries: int = 5) -> str | None:
    """Linux cuts the question into fragments, and the guest its answer. None if it is right."""
    payload = bytes(i * 7 & 0xFF for i in range(size))
    body = struct.pack("!BBHHH", 8, 0, 0, 0x4558, size & 0xFFFF) + payload
    words = sum(struct.unpack(f"!{len(body) // 2}H", body))
    words = (words & 0xFFFF) + (words >> 16)
    checksum = ~((words & 0xFFFF) + (words >> 16)) & 0xFFFF
    with socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP) as raw:
        raw.settimeout(1)
        for _ in range(tries):
            raw.sendto(body[:2] + struct.pack("!H", checksum) + body[4:], (address, 0))
            try:
                while True:
                    answer, _ = raw.recvfrom(65536)
                    answer = answer[(answer[0] & 0xF) * 4:]
                    if answer[0] == 0 and answer[4:8] == body[4:8]:
                        return None if answer[8:] == payload else "the content changed on the way"
            except TimeoutError:
                continue
    return f"no answer after {tries} tries"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--work", type=Path, default=REPO / "target/network-check")
    args = ap.parse_args()
    if not link.available():
        print("link: SKIPPED, it needs root and /dev/net/tun")
        return 0
    network.POLICY += f"pact 5 class:exosh pinned {link.HOST} ports={SOURCE},{SINK}\n"
    work = args.work.resolve()
    work.mkdir(parents=True, exist_ok=True)
    root = network.build(work, work / "link")
    disk = root.with_name("disk.img")
    failed = 0

    def check(name: str, ok: bool, detail: str) -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}: {detail.strip()[-300:]}", flush=True)

    def rate(text: str) -> tuple[int, int]:
        found = re.search(r"(\d+) bytes in \d+ ms: (\d+) KiB/s", text)
        return (int(found[1]), int(found[2])) if found else (0, 0)

    opened = []
    # Name, loss, and the least that is acceptable in KiB/s, both ways. Buffers of 16 KiB gave 700.
    for name, loss, down, up in (("20 ms", 0.0, 3000, 1500), ("20 ms, 1 % lost", 0.01, 1000, 100)):
        shutil.copyfile(root, disk)
        try:
            with link.Link(delay=0.010, loss=loss) as wire:
                peer = Peer()
                card = ("-netdev", wire.qemu, "-device", f"virtio-net-pci-non-transitional,iommu_platform=on,{network.CARD}")
                with Machine(args.iso, disk, extra=(*network.CPU, *card)) as vm:
                    vm.boot()
                    deadline = time.time() + 60
                    while "connected" not in (out := vm.run(f"tcping {link.HOST} {SOURCE}")) and time.time() < deadline:
                        time.sleep(2)
                    out = vm.run(f"netrate {link.HOST} {SOURCE}", 180)
                    got, speed = rate(out)
                    check(f"{name}: receives {SIZE // MIB} MiB", got == SIZE and speed >= down, out)
                    out = vm.run(f"netrate {link.HOST} {SINK} {SIZE // MIB}", 180)
                    time.sleep(1)
                    speed = int(SIZE / max(peer.seconds, 0.001) / 1024)
                    check(f"{name}: sends {SIZE // MIB} MiB", peer.received == SIZE and speed >= up,
                          f"Linux got {peer.received} bytes, {speed} KiB/s")
                    if not loss:
                        for size in (1400, 4000, 8000):
                            wrong = large_ping("10.0.2.15", size)
                            check(f"{name}: a ping of {size} bytes", not wrong, wrong or "answered")
                    check(f"{name}: the machine still answers", "up " in (out := vm.run("uptime")), out)
                peer.close()
                opened.append(wire.first_numbers())
        except (GuestError, OSError) as err:
            check(name, False, str(err))
            opened.append([])
    first, second = opened
    check("ports and sequence numbers change at every start", bool(first and second) and not
          {port for port, _ in first} & {port for port, _ in second} | {n for _, n in first} & {n for _, n in second},
          f"{first[:3]} then {second[:3]}")
    disk.unlink(missing_ok=True)
    print(f"link: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
