"""A TCP peer that follows no rule, at the level of Ethernet frames.

It accepts a connection from the guest, then answers with segments that are right, repeated, out of
order, outside the window, cut anywhere, with impossible flags, windows, acknowledgements and options.
It also lies about what it has received (selective acknowledgements).
The random numbers come from a seed: what has failed can be played again.
"""
from __future__ import annotations

import math
import random
import socket
import struct
import time

ADDRESS = "10.0.2.66"
MAC = bytes.fromhex("026600000066")
FIN, SYN, RST, PSH, ACK, URG = 1, 2, 4, 8, 16, 32
WRAP = 1 << 32
# Frames of the guest before the connection is cut.
PATIENCE = 300
SECONDS = 4


def checksum(data: bytes) -> int:
    data += b"\0" * (len(data) % 2)
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return ~total & 0xFFFF


class HostilePeer:
    """To be given to `Link.intercept`."""

    def __init__(self, seed: int) -> None:
        self.random = random.Random(seed)
        self.me = socket.inet_aton(ADDRESS)
        self.connections = self.sent = self.resets = 0
        self.state: dict[int, dict] = {}
        self.last_words: list[tuple[float, bytes]] = []

    def __call__(self, frame: bytes) -> list[bytes] | None:
        """Frames to send to the guest, or `None` if this frame is for somebody else."""
        kind = frame[12:14]
        if kind == b"\x08\x06" and frame[20:22] == b"\0\1" and frame[38:42] == self.me:
            return [frame[6:12] + MAC + kind + frame[14:20] + b"\0\2" + MAC + self.me + frame[22:32]]
        if kind != b"\x08\x00" or frame[30:34] != self.me:
            return None
        if frame[23] != 6:
            return []
        guest_mac, guest, at = frame[6:12], frame[26:30], 14 + (frame[14] & 15) * 4
        source, port, seq, ack, offset, flags, window = struct.unpack("!HHIIBBH", frame[at:at + 16])
        size = int.from_bytes(frame[16:18], "big") - (at - 14) - (offset >> 4) * 4

        def segment(seq: int, ack: int, flags: int, window: int, data: bytes = b"", options: bytes = b"") -> bytes:
            options += b"\0" * (-len(options) % 4)
            tcp = struct.pack("!HHIIBBHHH", port, source, seq % WRAP, ack % WRAP, (5 + len(options) // 4) << 4, flags, window, 0, 0) + options + data
            total = checksum(self.me + guest + struct.pack("!BBH", 0, 6, len(tcp)) + tcp)
            tcp = tcp[:16] + struct.pack("!H", total) + tcp[18:]
            ip = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(tcp), self.random.randrange(65536), 0x4000, 64, 6, 0, self.me, guest)
            self.sent += 1
            return guest_mac + MAC + b"\x08\x00" + ip[:10] + struct.pack("!H", checksum(ip)) + ip[12:] + tcp

        if flags & SYN:
            shift = 0
            options = frame[at + 20:at + (offset >> 4) * 4]
            while options and options[0]:
                if options[0] == 1:
                    options = options[1:]
                    continue
                if options[0] == 3:
                    shift = options[2]
                options = options[max(options[1], 2):]
            start = self.random.choice([self.random.randrange(WRAP), WRAP - 5, (1 << 31) - 3])
            self.connections += 1
            self.state[source] = {"seq": start + 1, "shift": shift, "edge": start + 1, "acked": start + 1, "frames": 0,
                                  "end": time.monotonic() + SECONDS, "quiet": math.inf, "again": b"",
                                  "greedy": self.connections % 2}
            return [segment(start, seq + 1, SYN | ACK, 65535, options=b"\x02\x04\x05\xb4\x04\x02\x01\x01\x01\x03\x03" + bytes([self.random.randrange(16)]))]
        state = self.state.get(source)
        if state is None:  # cut before, and the guest has not heard it
            return [] if flags & RST else [segment(ack, seq + size, RST | ACK, 0)]
        if flags & RST:
            self.resets += 1
            del self.state[source]
            return []
        next_from_guest = seq + size + (flags & FIN)
        state["frames"] += 1
        if state["frames"] > PATIENCE or time.monotonic() > state["end"]:  # the only way to be sure that the guest ends
            del self.state[source]
            # In a flood, the guest loses some: it could then wait for ever, as with any peer that is gone.
            last = segment(ack, next_from_guest, RST | ACK, 0)
            self.last_words += [(time.monotonic() + 0.2 * n, last) for n in range(1, 6)]
            return [last]
        state["quiet"], state["again"] = time.monotonic() + 0.2, frame
        # What the guest allows, and has ever allowed: a real sender may already have used it.
        now = state["seq"] - ((state["seq"] - ack) % WRAP if (state["seq"] - ack) % WRAP < 1 << 31 else 0)
        state["acked"] = max(state["acked"], now)
        state["edge"] = max(state["edge"], now + (window << state["shift"]))
        if state["greedy"] and self.random.random() < 0.8:
            return self._flood(segment, state, next_from_guest)
        if size and self.random.random() < 0.7:  # the guest sends: most of the lies are for it
            return [self._lie(segment, state, next_from_guest) for _ in range(self.random.randrange(1, 4))]
        return [self._one(segment, state, next_from_guest) for _ in range(self.random.randrange(1, 12))]

    def _lie(self, segment, state: dict, ack: int) -> bytes:
        """Has received other pieces than the first ones, or says so. Goes on often enough to get the rest."""
        behind = self.random.choice([0, 0, 1460, 1460, 14600, 100_000])
        blocks = b""
        for _ in range(self.random.randrange(1, 4)):
            start = ack - behind + self.random.randrange(-3000, 150_000)
            end = start + self.random.choice([0, 1, 1460, 1460, 14600, -1460, 1 << 31])
            blocks += struct.pack("!II", start % WRAP, end % WRAP)
        return segment(state["seq"], ack - behind, ACK, self.random.choice([65535, 65535, 1024, 0]),
                       options=b"\x01\x01\x05" + bytes([2 + len(blocks)]) + blocks)

    def _flood(self, segment, state: dict, ack: int) -> list[bytes]:
        """All that the window allows, in order, and a little more: up to the last byte, then past it."""
        frames, end = [], state["edge"] + self.random.choice([0, 0, 1, 7, 100, 3000])
        while state["seq"] < end and len(frames) < 64:
            data = self.random.randbytes(min(1460, end - state["seq"]))
            frames.append(segment(state["seq"], ack, ACK, 65535, data))
            state["seq"] += len(data)
        return frames or [self._one(segment, state, ack)]

    def tick(self) -> list[bytes]:
        """More for those who say nothing: they may wait for a segment that is lost for good."""
        now = time.monotonic()
        frames = [frame for at, frame in self.last_words if at < now]
        self.last_words = [word for word in self.last_words if word[0] >= now]
        late = [state["again"] for state in self.state.values() if state["quiet"] < now]
        return frames + [frame for again in late for frame in self(again) or []]

    def _one(self, segment, state: dict, ack: int) -> bytes:
        pick, room = self.random.random(), max(0, state["edge"] - state["seq"])
        data = self.random.randbytes(self.random.choice([1, 7, 536, 1460]))
        window = self.random.choice([65535, 65535, 1024, 1, 0])
        if pick < 0.45:  # right, up to the last byte that has ever been allowed
            data = data[:room]
            frame = segment(state["seq"], ack, ACK | PSH, window, data)
            state["seq"] += len(data)
            return frame
        if pick < 0.60:  # further in the window: a segment is missing before
            return segment(state["seq"] + self.random.randrange(1, max(2, room)), ack, ACK, window, data)
        if pick < 0.68:  # already received, or half
            return segment(state["seq"] - self.random.randrange(1, 3000), ack, ACK, window, data)
        if pick < 0.78:  # around and past the edge of the window
            return segment(state["edge"] + self.random.randrange(-1500, 1500), ack, ACK, window, data)
        if pick < 0.84:  # acknowledges what was never sent, or long ago
            return segment(state["seq"], ack + self.random.choice([-(1 << 31), -9000, -1, 1, 9000, 1 << 30]), ACK, window, data[:room])
        if pick < 0.90:  # options that lie about their size
            options = self.random.choice([b"\x05\x00", b"\x05\x0a" + self.random.randbytes(8), b"\x05\x22" + self.random.randbytes(6), b"\x08\x0a" + b"\xff" * 8, b"\x02\x01", b"\x03\x03\xff", b"\xfe\xff"])
            return segment(state["seq"], ack, ACK, window, options=options)
        if pick < 0.96:  # anywhere
            return segment(self.random.randrange(WRAP), self.random.randrange(WRAP), self.random.choice([ACK, ACK | URG, 0, PSH, RST, SYN, SYN | FIN]), window, data)
        return segment(state["seq"], ack, self.random.choice([ACK | URG, SYN | ACK, SYN | FIN | ACK, 63]), window, data)
