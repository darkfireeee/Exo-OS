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
import zlib
from pathlib import Path

import hostile_peer
import link
import run_network_check as network
from guest import REPO, GuestError, Machine

SOURCE, SINK, CUTTER = 15001, 15002, 15003
GUEST = "10.0.2.15"
MIB = 1 << 20
SIZE = 8 * MIB
# Never the same block twice in a row: a block lost or repeated is seen.
DATA = b"".join(struct.pack("<Q", i * 0x9E3779B97F4A7C15 & (1 << 64) - 1) for i in range(SIZE // 8))


class Peer:
    """Sends or receives on the Linux side, and times it."""

    def __init__(self, address: str = link.HOST) -> None:
        self.received = 0
        self.largest = 0  # piece of TCP, as both sides have agreed
        self.seconds = 0.0
        self.cut = 0
        family = socket.AF_INET6 if ":" in address else socket.AF_INET
        self.listeners = [socket.create_server((address, port), family=family) for port in (SOURCE, SINK, CUTTER)]
        for listener, work in zip(self.listeners, (self._send, self._receive, self._cut)):
            threading.Thread(target=self._serve, args=(listener, work), daemon=True).start()

    def _serve(self, listener: socket.socket, work) -> None:
        while True:
            try:
                conn, _ = listener.accept()
            except OSError:
                return
            threading.Thread(target=self._talk, args=(conn, work), daemon=True).start()

    def _talk(self, conn: socket.socket, work) -> None:
        with conn:
            self.largest = conn.getsockopt(socket.IPPROTO_TCP, socket.TCP_MAXSEG)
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

    def _cut(self, conn: socket.socket) -> None:
        self.cut += 1
        got = 0
        while got < MIB and (block := conn.recv(1 << 16)):
            got += len(block)
        hang_up(conn)

    def close(self) -> None:
        for listener in self.listeners:
            listener.shutdown(socket.SHUT_RDWR)
            listener.close()


def crowd(vm: Machine, count: int) -> str | None:
    """`count` connections at once, read in turn, so that their buffers are full. None if each one gives its bytes, all
    of them, in order."""
    out = vm.run(f"netrate {link.HOST} {SOURCE} check {count}", 180)
    right = out.count(f"checked {SIZE} bytes, sum {zlib.adler32(DATA):08x}")
    return None if right == count else f"{right} of {count} are right: {out}"


def used_mib(vm: Machine) -> int:
    found = re.search(r"MemUsed: +(\d+)M", out := vm.run("meminfo"))
    if not found:
        raise GuestError(f"no size of the memory: {out}")
    return int(found[1])


def hang_up(conn: socket.socket) -> None:
    """Closes with a reset."""
    conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    conn.close()


def checksum(data: bytes) -> int:
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return ~total & 0xFFFF


def half_open(port: int, count: int) -> None:
    """Asks for connections from an address where nobody is."""
    source, target = socket.inet_aton("10.0.2.77"), socket.inet_aton(GUEST)
    with socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_RAW) as raw:
        for i in range(count):
            tcp = struct.pack("!HHIIBBHHH", 40000 + i, port, i * 1000, 0, 5 << 4, 2, 65535, 0, 0)
            total = checksum(source + target + struct.pack("!BBH", 0, 6, len(tcp)) + tcp)
            tcp = tcp[:16] + struct.pack("!H", total) + tcp[18:]
            raw.sendto(struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(tcp), i, 0, 64, 6, 0, source, target) + tcp, (GUEST, 0))


def bad_visitors(own: Path, vm: Machine) -> str | None:
    """The server of the guest still answers after visitors that leave at once, and others that never come.
    None if it does."""
    start = vm.start(f"tlsserve 8443 {link.HOST} {network.CA_PORT} 1000")
    if not vm.wait(b"listening on port", 40, start):
        return "it does not start"
    for _ in range(30):
        try:
            hang_up(socket.create_connection((GUEST, 8443), timeout=5))
        except OSError:
            pass  # its places are taken: that is what we want to see
    half_open(8443, 10)
    page, deadline = "", time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            page = network.ask_guest(own, 8443, GUEST)
            if "hello from Exo-OS" in page:
                return None
        except OSError as err:
            page = str(err)
        time.sleep(1)
    return page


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
    ap.add_argument("--seed", type=int, default=1, help="of the hostile peer")
    ap.add_argument("--hostile", type=float, default=60, help="seconds in front of the hostile peer")
    args = ap.parse_args()
    if not link.available():
        print("link: SKIPPED, it needs root and /dev/net/tun")
        return 0
    network.POLICY += f"pact 5 class:exosh pinned {link.HOST} ports={SOURCE},{SINK},{CUTTER},{network.CA_PORT}\n"
    network.POLICY += f"pact 6 class:exosh pinned {hostile_peer.ADDRESS} ports={SOURCE}\n"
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
    # Name, loss, and the least that is acceptable in KiB/s, both ways. Buffers of 16 KiB gave 700. With one
    # frame lost in a hundred, the usual formula (segment / round trip x 1.22 / square root of the loss) gives
    # 870 for a sender that follows the rules.
    # Buffers of 256 and 128 KiB could not give more than 3100 and 1550 at 80 ms.
    cases = (("20 ms", 0.010, 0.0, 3000, 1500), ("20 ms, 1 % lost", 0.010, 0.01, 400, 100), ("80 ms", 0.040, 0.0, 4500, 3000))
    for name, delay, loss, down, up in cases:
        shutil.copyfile(root, disk)
        try:
            with link.Link(delay=delay, loss=loss) as wire:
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
                    # The end can be lost as well, and sent again.
                    deadline = time.monotonic() + 30
                    while not peer.received and time.monotonic() < deadline:
                        time.sleep(0.1)
                    speed = int(SIZE / max(peer.seconds, 0.001) / 1024)
                    check(f"{name}: sends {SIZE // MIB} MiB", peer.received == SIZE and speed >= up,
                          f"Linux got {peer.received} bytes, {speed} KiB/s")
                    used = used_mib(vm)
                    wrong = crowd(vm, 3 if loss else 12)
                    check(f"{name}: many connections at once, byte for byte", not wrong, wrong or "all the bytes, in order")
                    if not loss:
                        # The connections wait 10 s for packets that are late. Eight of them had 4 MiB.
                        time.sleep(12)
                        grown = used_mib(vm) - used
                        check(f"{name}: their memory comes back", grown < 12, f"{grown} MiB more than before")
                        for size in (1400, 4000, 8000):
                            wrong = large_ping(GUEST, size)
                            check(f"{name}: a ping of {size} bytes", not wrong, wrong or "answered")
                    check(f"{name}: the machine still answers", "up " in (out := vm.run("uptime")), out)
                peer.close()
                opened.append(wire.first_numbers())
        except (GuestError, OSError) as err:
            check(name, False, str(err))
            opened.append([])
    # The same with a card of Realtek, whose driver has its own rings: a real one, not a paravirtual one.
    shutil.copyfile(root, disk)
    try:
        with link.Link(delay=0.002) as wire:
            peer = Peer()
            card = ("-netdev", wire.qemu, "-device", f"rtl8139,{network.CARD}")
            with Machine(args.iso, disk, extra=(*network.CPU, *card)) as vm:
                vm.boot()
                deadline = time.time() + 60
                while "connected" not in vm.run(f"tcping {link.HOST} {SOURCE}") and time.time() < deadline:
                    time.sleep(2)
                out = vm.run(f"netrate {link.HOST} {SOURCE}", 180)
                check(f"Realtek: receives {SIZE // MIB} MiB", rate(out)[0] == SIZE and rate(out)[1] >= 1000, out)
                vm.run(f"netrate {link.HOST} {SINK} {SIZE // MIB}", 180)
                deadline = time.monotonic() + 30
                while not peer.received and time.monotonic() < deadline:
                    time.sleep(0.1)
                speed = int(SIZE / max(peer.seconds, 0.001) / 1024)
                check(f"Realtek: sends {SIZE // MIB} MiB", peer.received == SIZE and speed >= 1000, f"Linux got {peer.received} bytes, {speed} KiB/s")
                wrong = large_ping(GUEST, 8000)
                check("Realtek: a ping of 8000 bytes", not wrong, wrong or "answered")
            peer.close()
    except (GuestError, OSError) as err:
        check("Realtek", False, str(err))
    # The other side follows no rule: the network must survive, and still work with the others.
    shutil.copyfile(root, disk)
    try:
        with link.Link() as wire:
            peer = Peer()
            wire.intercept = hostile_peer.HostilePeer(args.seed)
            card = ("-netdev", wire.qemu, "-device", f"virtio-net-pci-non-transitional,iommu_platform=on,{network.CARD}")
            with Machine(args.iso, disk, extra=(*network.CPU, *card)) as vm:
                vm.boot()
                deadline = time.time() + args.hostile
                while time.time() < deadline and b"network_server: panic" not in vm.log():
                    # In turn, the guest receives and sends.
                    way = " 1" if wire.intercept.connections // 2 % 2 else ""
                    vm.run(f"netrate {hostile_peer.ADDRESS} {SOURCE}{way}")
                evil = wire.intercept
                log = vm.log().decode("utf-8", "replace")
                where = log[log.find("network_server: panic"):][:300] if "network_server: panic" in log else ""
                check(f"{evil.connections} connections to a hostile peer, {evil.sent} segments", evil.connections > 5 and evil.sent > 1000 and not where, where or "nothing broke")
                out = vm.run(f"netrate {link.HOST} {SOURCE}", 60)
                check("after a hostile peer, the network works", rate(out)[0] == SIZE, out)
                out = vm.run(f"netrate {link.HOST} {CUTTER} 8", 60)
                check("the other side cuts: an error, and no other connection behind our back",
                      "errno" in out and peer.cut == 1, f"{peer.cut} connections: {out}")
                network.Host(work / "link", link.HOST)
                wrong = bad_visitors(work / "link", vm)
                check("a server of the guest survives visitors that leave at once or never come", not wrong, str(wrong))
            peer.close()
    except (GuestError, OSError) as err:
        check("a hostile peer", False, str(err))
    first, second, *_ = opened
    check("ports and sequence numbers change at every start", bool(first and second) and not
          {port for port, _ in first} & {port for port, _ in second} | {n for _, n in first} & {n for _, n in second},
          f"{first[:3]} then {second[:3]}")
    disk.unlink(missing_ok=True)
    print(f"link: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
