"""The other side of an IPv6 network, inside the Linux of `linux_peer.py`: the router of the link, its name
server, a few services, and somebody who follows no rule.
"""
from __future__ import annotations

import random
import socket
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

import linux_peer
import run_link_check as link_check
import run_network_check as network

CARD = "eth0"
LINK_LOCAL = "fe80::1"
PREFIX, OTHER_PREFIX = "2001:db8:1::", "2001:db8:2::"
ME, ME_LATER = f"{PREFIX}1", f"{OTHER_PREFIX}1"
SETUP = f"""
echo 0 > /proc/sys/net/ipv6/conf/all/accept_dad; echo 0 > /proc/sys/net/ipv6/conf/{CARD}/accept_dad
echo 1 > /proc/sys/net/ipv6/conf/all/forwarding
ip link set lo up; ip link set {CARD} up
for address in {LINK_LOCAL} {ME} {ME_LATER}; do ip -6 addr add $address/64 dev {CARD}; done
"""
ALL_NODES, ANYBODY, HERE = "ff02::1", "::", "::1"
FOREVER = 0xFFFFFFFF
TCP, UDP, ICMP, NOTHING = 6, 17, 58, 59
SOLICIT_ROUTER, ANNOUNCE_ROUTER, SOLICIT, ANNOUNCE, REDIRECT = 133, 134, 135, 136, 137


def raw_address(address: str) -> bytes:
    return socket.inet_pton(socket.AF_INET6, address)


def group_mac(address: str) -> bytes:
    return b"\x33\x33" + raw_address(address)[12:]


def packet(source: str, target: str, kind: int, body: bytes, *, hops: int = 255, sum_at: int | None = None) -> bytes:
    """IPv6 header and `body`, whose checksum is written at `sum_at`."""
    source_, target_ = raw_address(source), raw_address(target)
    if sum_at is not None:
        body = body[:sum_at] + b"\0\0" + body[sum_at + 2:]
        data = source_ + target_ + struct.pack("!II", len(body), kind) + body
        data += b"\0" * (len(data) % 2)
        total = sum(struct.unpack(f"!{len(data) // 2}H", data))
        while total >> 16:
            total = (total & 0xFFFF) + (total >> 16)
        body = body[:sum_at] + struct.pack("!H", ~total & 0xFFFF) + body[sum_at + 2:]
    return struct.pack("!IHBB", 6 << 28, len(body), kind, hops) + source_ + target_ + body


def icmp(source: str, target: str, kind: int, body: bytes, **more: int) -> bytes:
    return packet(source, target, ICMP, bytes([kind, 0, 0, 0]) + body, sum_at=2, **more)


def prefix_option(prefix: str, valid: int, preferred: int, size: int = 64, flags: int = 0xC0) -> bytes:
    return struct.pack("!BBBBIII", 3, 4, size, flags, valid, preferred, 0) + raw_address(prefix)


def announcement(prefixes: list, *, lifetime: int = 1800, name_servers: tuple = (ME,), options: bytes = b"") -> bytes:
    """What a router says of its link, after the first four bytes. A prefix goes with its two lifetimes."""
    body = struct.pack("!BBHII", 64, 0, lifetime, 0, 0)
    body += b"".join(prefix_option(*prefix) for prefix in prefixes)
    if name_servers:
        body += struct.pack("!BBHI", 25, 1 + 2 * len(name_servers), 0, 1800) + b"".join(map(raw_address, name_servers))
    return body + options


class Peer:
    def __init__(self, work: Path) -> None:
        self.wire = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(0x86DD))
        self.wire.bind((CARD, 0))
        # Also what is said to the groups of others: `PACKET_ADD_MEMBERSHIP`, `PACKET_MR_PROMISC`.
        everything = struct.pack("iHH8s", socket.if_nametoindex(CARD), 1, 0, b"")
        self.wire.setsockopt(263, 1, everything)
        self.mac = self.wire.getsockname()[4]
        self.announced = announcement([[PREFIX, 7200, 3600]])
        self.seen: dict[str, str] = {}  # address of the guest: its card
        self.to_claim = 0
        self.claimed: list[str] = []
        self.host = network.Host(work, ANYBODY, ME)
        self.rates = link_check.Peer(ANYBODY)
        for thread in (self._watch, self._announce):
            threading.Thread(target=thread, daemon=True).start()

    # ── The router ──

    def send(self, data: bytes, target_mac: bytes) -> None:
        self.wire.send(target_mac + self.mac + b"\x86\xdd" + data)

    def _send_announcement(self) -> None:
        self.send(icmp(LINK_LOCAL, ALL_NODES, ANNOUNCE_ROUTER, self.announced), group_mac(ALL_NODES))

    def _announce(self) -> None:
        while True:
            self._send_announcement()
            time.sleep(5)

    def _watch(self) -> None:
        while True:
            frame, (_, _, direction, *_) = self.wire.recvfrom(65536)
            if direction == socket.PACKET_OUTGOING or len(frame) < 62:
                continue
            source, kind = socket.inet_ntop(socket.AF_INET6, frame[22:38]), frame[54]
            if source != ANYBODY:
                self.seen[source] = frame[6:12].hex(":")
            if frame[20] == ICMP and kind == SOLICIT_ROUTER:
                self._send_announcement()
            if frame[20] == ICMP and kind == SOLICIT and source == ANYBODY and self.to_claim:
                # The guest asks whether somebody has this address already.
                target = socket.inet_ntop(socket.AF_INET6, frame[62:78])
                self.to_claim -= 1
                self.claimed.append(target)
                body = struct.pack("!I", 0x20000000) + raw_address(target) + b"\2\1" + self.mac
                self.send(icmp(target, ALL_NODES, ANNOUNCE, body), group_mac(ALL_NODES))

    # ── What the check asks ──

    def announce(self, prefixes: list, lifetime: int) -> None:
        self.announced = announcement(prefixes, lifetime=lifetime)
        self._send_announcement()

    def claim(self, count: int) -> None:
        """The next `count` addresses that the guest tries are taken already."""
        self.to_claim, self.claimed = count, []

    def state(self) -> dict:
        return {"seen": self.seen, "claimed": self.claimed, "asked": self.host.asked, "reached": self.host.reached,
                "received": self.rates.received, "seconds": self.rates.seconds, "largest": self.rates.largest}

    def page(self, address: str) -> str:
        return network.ask_guest(self.host.work, 8443, address)

    def ping(self, address: str, size: int) -> str:
        done = subprocess.run(["ping", "-6", "-c", "3", "-W", "5", "-s", str(size), address], capture_output=True, text=True)
        return done.stdout + done.stderr

    def echo(self, address: str, size: int, tries: int = 5) -> str:
        """Asks for an echo of `size` bytes. Empty if the answer is right."""
        payload = bytes(i * 7 & 0xFF for i in range(size))
        with socket.socket(socket.AF_INET6, socket.SOCK_RAW, socket.IPPROTO_ICMPV6) as raw:
            raw.settimeout(1)
            for number in range(tries):
                raw.sendto(struct.pack("!BBHHH", 128, 0, 0, 0x4C58, number) + payload, (address, 0))
                try:
                    while True:
                        answer, (sender, *_) = raw.recvfrom(65536)
                        if answer[0] == 129 and sender == address and answer[4:6] == b"\x4c\x58":
                            return "" if answer[8:] == payload else "the content changed on the way"
                except TimeoutError:
                    continue
        return f"no answer after {tries} tries"

    def hostile(self, address: str, mac: str, seed: int, seconds: float) -> int:
        """Sends everything that is wrong for some time. How many packets."""
        packets, sent = HostilePackets(random.Random(seed), address), 0
        end, target = time.monotonic() + seconds, bytes.fromhex(mac.replace(":", ""))
        while time.monotonic() < end:
            for data in packets.some():
                self.send(data[:1500], target if packets.random.random() < 0.8 else group_mac(ALL_NODES))
                sent += 1
            # The queues of a card are short: what is lost on the way checks nothing.
            time.sleep(0.004)
        return sent


class HostilePackets:
    """Neighbours, routers and strangers that lie. `guest` is the address of the machine under check."""

    def __init__(self, random_: random.Random, guest: str) -> None:
        self.random, self.guest = random_, guest
        self.kinds = (self.noise, self.router, self.neighbour, self.redirect, self.headers, self.pieces, self.tcp, self.udp, self.cut)

    def some(self) -> list[bytes]:
        return self.random.choice(self.kinds)()

    def number(self, bits: int) -> int:
        """Often close to a limit."""
        limit = 1 << bits
        return self.random.choice([0, 1, limit - 1, limit // 2, self.random.randrange(limit)])

    def bytes(self, most: int) -> bytes:
        return self.random.randbytes(self.random.randrange(most + 1))

    def stranger(self) -> str:
        return self.random.choice([f"{PREFIX}{self.random.randrange(1 << 16):x}:{self.random.randrange(1 << 16):x}",
                                   f"fe80::{self.random.randrange(1 << 16):x}", ANYBODY, HERE, self.guest, ALL_NODES,
                                   "::ffff:127.0.0.1", socket.inet_ntop(socket.AF_INET6, self.random.randbytes(16))])

    def noise(self) -> list[bytes]:
        return [b"\x60" + self.bytes(200), packet(self.stranger(), self.guest, self.random.randrange(256), self.bytes(1400))]

    def options(self) -> bytes:
        """Each option may have no length, or more than there is."""
        out = b""
        for _ in range(self.random.randrange(6)):
            kind, size = self.random.choice([1, 2, 3, 5, 14, 24, 25, 31, 200]), self.random.choice([0, 1, 2, 3, 4, 5, 32, 255])
            out += bytes([kind, size]) + self.random.randbytes(max(0, self.random.choice([size * 8 - 2, 6, 14, 30])))
        return out[:1300]

    def router(self) -> list[bytes]:
        # The good router is `LINK_LOCAL`: these lie about others, or break a rule that makes them void.
        prefixes = [(self.random.choice([f"2001:db8:{self.random.randrange(1 << 16):x}::", "fe80::", "ff02::", ANYBODY, "::ffff:0:0"]),
                     self.random.choice([0, 1, 2, FOREVER]), self.number(32), self.random.choice([0, 1, 63, 64, 65, 128, 255]),
                     self.random.randrange(256)) for _ in range(self.random.randrange(40))]
        body = announcement(prefixes, lifetime=0, name_servers=())
        far = icmp(self.random.choice([ME, ANYBODY, self.guest]), ALL_NODES, ANNOUNCE_ROUTER, announcement([[OTHER_PREFIX, 0, 0]], lifetime=9000))
        return [icmp("fe80::bad", ALL_NODES, ANNOUNCE_ROUTER, body + self.options()), far,
                icmp(LINK_LOCAL, ALL_NODES, ANNOUNCE_ROUTER, announcement([[PREFIX, 0, 0]], lifetime=0), hops=254),
                icmp("fe80::bad", self.guest, ANNOUNCE_ROUTER, self.bytes(30))]

    def neighbour(self) -> list[bytes]:
        kind = self.random.choice([SOLICIT, ANNOUNCE])
        body = struct.pack("!I", self.number(32)) + raw_address(self.random.choice([self.guest, self.stranger()]))
        # Not the address of the router: on such a link nothing protects it, and Linux would believe it too.
        source = self.random.choice([self.stranger(), "fe80::bad"])
        return [icmp(source, self.random.choice([self.guest, ALL_NODES]), kind, body + self.options(), hops=self.random.choice([255, 255, 64]))]

    def redirect(self) -> list[bytes]:
        body = bytes(4) + raw_address("fe80::bad") + raw_address(ME) + self.options()
        return [icmp(self.random.choice([LINK_LOCAL, "fe80::bad"]), self.guest, REDIRECT, body)]

    def headers(self) -> list[bytes]:
        """Extension headers, one behind the other: by hop, routing, for the destination, none, unknown."""
        body, following = self.bytes(40), self.random.choice([TCP, UDP, ICMP, NOTHING, 200])
        for _ in range(self.random.randrange(1, 60)):
            size = self.random.choice([0, 0, 0, 1, 255])
            body = bytes([following, size]) + self.random.randbytes(6 + (size * 8 if self.random.random() < 0.5 else 0)) + body
            following = self.random.choice([0, 43, 60, 51, 135, 139])
        return [packet(ME, self.guest, following, body)]

    def pieces(self) -> list[bytes]:
        """Fragments that overlap, end twice, never end, or are empty."""
        number = self.random.randrange(4)
        return [packet(ME, self.guest, 44, struct.pack("!BBHI", ICMP, 0, self.number(13) << 3 | self.random.randrange(2), number)
                       + self.bytes(300)) for _ in range(self.random.randrange(1, 8))]

    def tcp(self) -> list[bytes]:
        body = struct.pack("!HHIIBBHHH", self.random.randrange(1 << 16), self.random.choice([8443, 0, self.random.randrange(1 << 16)]),
                           self.number(32), self.number(32), self.random.randrange(256), self.random.randrange(256), self.number(16), 0, self.number(16))
        return [packet(self.stranger(), self.guest, TCP, body + self.bytes(60), sum_at=16)]

    def udp(self) -> list[bytes]:
        body = struct.pack("!HHHH", self.random.choice([network.DNS, 53, 547]), self.random.randrange(1 << 16),
                           self.random.choice([0, 7, 8, 40, 65535]), 0) + self.bytes(100)
        return [packet(self.random.choice([ME, self.stranger()]), self.guest, UDP, body, sum_at=6)]

    def cut(self) -> list[bytes]:
        """Good packets that stop too early, or say another length."""
        good = self.random.choice([
            icmp(LINK_LOCAL, self.guest, SOLICIT, bytes(4) + raw_address(self.guest) + b"\1\1" + bytes(6)),
            icmp(ME, self.guest, 128, bytes(4) + self.bytes(100)),
            icmp(LINK_LOCAL, ALL_NODES, ANNOUNCE_ROUTER, announcement([[PREFIX, 7200, 3600]])),
        ])
        size = self.random.randrange(len(good))
        lying = good[:4] + struct.pack("!H", self.number(16)) + good[6:]
        return [good[:size], good[:4] + struct.pack("!H", max(0, size - 40)) + good[6:size], lying]


if __name__ == "__main__":
    linux_peer.serve(Peer(Path(sys.argv[1])))
