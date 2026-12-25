#!/usr/bin/env python3
"""Joins networks of the real `hostapd` with `libs/exo-wifi`, and attacks both on the way.

No radio is involved: the frames go through UDP ports of this machine, and this program is the air. It
is also the hardware encryption of the access point, made with OpenSSL, and the attacker: it drops,
changes, repeats and invents frames. **This proves the software half of Wi-Fi, and nothing about any
card**: Exo-OS has no driver for one yet.

Needs gcc, make, cargo, the Python package `cryptography`, and the network the first time (2.8 MB).

    python3 scripts/wifi/run_wifi_check.py [--source wpa_2.11.orig.tar.xz]
"""
from __future__ import annotations

import argparse
import hashlib
import os
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tarfile
import time
import urllib.request
from pathlib import Path

from cryptography.exceptions import InvalidTag
from cryptography.hazmat.primitives.ciphers.aead import AESCCM

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
SOURCE = "http://archive.ubuntu.com/ubuntu/pool/main/w/wpa/wpa_2.11.orig.tar.xz"
SHA256 = "9f1109e2aef8e591004bec8e9d8dd363be61c2edaf99f4cc14e35b74316d5a45"
BUILD = "CONFIG_DRIVER_NONE=y\nCONFIG_TLS=internal\nCONFIG_INTERNAL_LIBTOMMATH=y\nCONFIG_INTERNAL_AES=y\nNEED_AP_MLME=y\n"
AP, STATION, OTHER, ALL = (bytes.fromhex(a) for a in ("020000000001", "020000000002", "020000000003", "ffffffffffff"))
LLC = bytes.fromhex("aaaa03000000")
NETWORK = {"interface": "air0", "driver": "none", "ssid": "Maison", "hw_mode": "g", "channel": "6", "wpa": "2",
           "wpa_key_mgmt": "WPA-PSK", "rsn_pairwise": "CCMP", "wpa_passphrase": "correct horse battery"}


def build_hostapd(work: Path, source: Path | None) -> Path:
    binary = work / "hostapd-src/hostapd/hostapd"
    driver = HERE / "driver_none.c"
    if binary.exists() and binary.stat().st_mtime > driver.stat().st_mtime:
        return binary
    archive = source or work / "wpa.tar.xz"
    if not archive.exists():
        urllib.request.urlretrieve(SOURCE, archive)
    if (found := hashlib.sha256(archive.read_bytes()).hexdigest()) != SHA256:
        sys.exit(f"{archive}: unexpected content ({found})")
    shutil.rmtree(work / "hostapd-src", ignore_errors=True)
    with tarfile.open(archive) as tar:
        tar.extractall(work, filter="data")
    next(p for p in work.iterdir() if p.is_dir() and p.name.startswith("wpa")).rename(work / "hostapd-src")
    shutil.copyfile(driver, work / "hostapd-src/src/drivers/driver_none.c")
    (work / "hostapd-src/hostapd/.config").write_text(BUILD)
    subprocess.run(["make", f"-j{os.cpu_count()}", "hostapd"], cwd=work / "hostapd-src/hostapd", check=True, stdout=subprocess.DEVNULL)
    return binary


def aad(header: bytes) -> bytes:
    control = struct.unpack("<H", header[:2])[0] & 0xC78F | 0x4000
    return struct.pack("<H", control) + header[4:22] + bytes([header[22] & 15, 0])


class Air:
    """One access point, one station, and what is between them."""

    def __init__(self, tools: tuple[Path, Path, Path], password: str = "correct horse battery", **changes: str) -> None:
        self.ap_side, self.station_side = (socket.socket(socket.AF_INET, socket.SOCK_DGRAM) for _ in range(2))
        for side in (self.ap_side, self.station_side):
            side.bind(("127.0.0.1", 0))
        hostapd, station, work = tools
        config = work / f"air-{os.getpid()}.conf"
        config.write_text("".join(f"{k}={v}\n" for k, v in (NETWORK | changes).items() if v))
        self.log = (work / "hostapd.log").open("w")
        env = os.environ | {"EXO_AIR_PORT": str(self.ap_side.getsockname()[1])}
        self.hostapd = subprocess.Popen([hostapd, "-dd", config], env=env, stdout=self.log, stderr=subprocess.STDOUT)
        self.beacon = b""
        self.keys: dict[bytes, tuple[int, bytes]] = {}
        self.sent: dict[bytes, int] = {}  # last number of what the access point sent with each key
        self.seen: set[tuple[bytes, int]] = set()  # key and number of what the station sent
        self.texts: list[str] = []
        self.received: list[bytes] = []  # Ethernet frames that the station gave to its system
        self.early: list[bytes] = []  # protected before the access point had the key
        self.at_ap: list[bytes] = []  # content that the access point could read
        self.captured: list[bytes] = []
        self.wrong: list[str] = []
        self.to_station = lambda frame: [frame]  # the attacker, in each direction
        self.to_ap = lambda frame: [frame]
        self.change_beacon = lambda frame: frame
        self.station_address = None
        self.sequence = 0
        self.next_beacon = 0.0
        self.until(lambda: self.beacon, 5)
        self.station = subprocess.Popen([station, str(self.station_side.getsockname()[1]), "Maison", password], stderr=self.log)

    def __enter__(self) -> "Air":
        return self

    def __exit__(self, *_: object) -> None:
        for process in (self.hostapd, self.station):
            process.kill()
            process.wait()
        for side in (self.ap_side, self.station_side, self.log):
            side.close()

    # What the access point sends.

    def protect(self, header: bytes, body: bytes, number: int, key: bytes) -> bytes:
        self.sent[key] = n = self.sent.get(key, 0) + 1
        header = bytes([header[0], header[1] | 0x40]) + header[2:]
        p = n.to_bytes(6, "little")
        head = p[:2] + bytes([0, 0x20 | number << 6]) + p[2:]
        return header + head + AESCCM(key, 8).encrypt(b"\0" + header[10:16] + p[::-1], body, aad(header))

    def data(self, to: bytes, source: bytes, body: bytes, key: tuple[int, bytes] | None, control: int = 0x0208, fragment: int = 0) -> bytes:
        self.sequence = (self.sequence + 1) % 4096
        header = struct.pack("<HH", control, 0) + to + AP + source + struct.pack("<H", self.sequence << 4 | fragment)
        return self.protect(header, body, *key) if key else header + body

    def give(self, frame: bytes) -> None:
        """Lets the station hear a frame, whoever sent it."""
        if self.station_address:
            self.captured.append(frame)
            self.station_side.sendto(b"R" + frame, self.station_address)

    def group(self) -> tuple[int, bytes]:
        return self.keys[ALL]

    def pair(self) -> tuple[int, bytes]:
        return self.keys[STATION]

    def speak(self, text: bytes, to: bytes = STATION, **more) -> None:
        key = more.pop("key", self.pair() if to == STATION else self.group())
        self.give(self.data(to, more.pop("source", OTHER), LLC + b"\x08\x00" + text, key, **more))

    def say(self, text: bytes, to: bytes = OTHER) -> None:
        """Has the station send something."""
        self.station_side.sendto(b"S" + to + STATION + b"\x08\x00" + text, self.station_address)

    # What happens.

    def from_ap(self, packet: bytes) -> None:
        kind, rest = packet[:1], packet[1:]
        if kind == b"B":
            self.beacon = rest
        elif kind == b"K":
            number, is_set, address = rest[0], rest[1], rest[2:8]
            if number <= 3:  # the others protect management frames
                if is_set:
                    self.keys[address] = (number, rest[8:])
                    if address == STATION:
                        early, self.early = self.early, []
                        for frame in early:
                            self.at_the_ap(frame)
                elif address in self.keys and self.keys[address][0] == number:
                    del self.keys[address]
        elif kind == b"M":
            for frame in self.to_station(rest):
                self.give(frame)
        elif kind == b"E":
            key = self.keys.get(rest[:6]) if rest[6] else None
            for frame in self.to_station(self.data(rest[:6], AP, LLC + b"\x88\x8e" + rest[7:], key)):
                self.give(frame)

    def from_station(self, packet: bytes) -> None:
        kind, rest = packet[:1], packet[1:]
        if kind == b"T":
            self.texts.append(rest.decode())
        elif kind == b"V":
            self.received.append(rest)
        elif kind == b"R":
            for frame in self.to_ap(rest):
                self.at_the_ap(frame)

    def at_the_ap(self, frame: bytes) -> None:
        control = struct.unpack("<H", frame[:2])[0]
        if control & 0x0C == 0:
            self.ap_side.sendto(b"M" + frame, self.ap_address)
            return
        header, body = frame[:24], frame[24:]
        if control & 0x4000:
            if not (key := self.keys.get(STATION)):
                self.early.append(frame)
                return
            number = body[:2] + body[4:8]
            try:
                body = AESCCM(key[1], 8).decrypt(b"\0" + header[10:16] + number[::-1], body[8:], aad(header))
            except InvalidTag:
                return
            if (use := (key[1], int.from_bytes(number, "little"))) in self.seen:
                self.wrong.append(f"the station used the number {use[1]} twice with the same key")
            self.seen.add(use)
        elif body[6:8] != b"\x88\x8e":
            self.wrong.append(f"the station sent {body[:40]!r} in the clear")
        if body[6:8] == b"\x88\x8e":
            self.ap_side.sendto(b"E" + STATION + body[8:], self.ap_address)
        else:
            self.at_ap.append(header[16:22] + body[8:])

    def until(self, done, seconds: float = 8) -> bool:
        end = time.monotonic() + seconds
        while not (ok := done()) and time.monotonic() < end:
            for side in select.select([self.ap_side, self.station_side], [], [], 0.02)[0]:
                packet, sender = side.recvfrom(4096)
                if side is self.ap_side:
                    self.ap_address = sender
                    self.from_ap(packet)
                else:
                    self.station_address = sender
                    self.from_station(packet)
            if self.beacon and self.next_beacon and time.monotonic() > self.next_beacon or self.beacon and not self.next_beacon:
                self.next_beacon = time.monotonic() + 0.1
                if self.station_address:
                    self.station_side.sendto(b"R" + self.change_beacon(self.beacon), self.station_address)
        return bool(ok)

    def is_connected(self) -> bool:
        """On both sides: the access point is a little later."""
        return self.texts == ["connected"] and STATION in self.keys

    def ended(self) -> bool:
        return bool(self.texts) and self.texts[-1] != "connected"

    def talks(self, count: int = 20) -> bool:
        """Different texts in both directions, and to everybody."""
        tag = os.urandom(4).hex().encode()
        for i in range(count):
            self.speak(b"down %d " % i + tag)
            self.speak(b"all %d " % i + tag, to=ALL)
            self.say(b"up %d " % i + tag)
        down = [STATION + OTHER + b"\x08\x00down %d " % i + tag for i in range(count)]
        everybody = [ALL + OTHER + b"\x08\x00all %d " % i + tag for i in range(count)]
        up = [OTHER + b"up %d " % i + tag for i in range(count)]
        mine = lambda kept: [frame for frame in kept if tag in frame]
        return self.until(lambda: mine(self.received) == [f for pair in zip(down, everybody) for f in pair] and mine(self.at_ap) == up, 5)


def is_eapol(frame: bytes, info: int) -> bool:
    """True for the handshake message with these flags, in the clear."""
    return frame[0] == 8 and frame[30:32] == b"\x88\x8e" and frame[37:39] == struct.pack(">H", info)


THIRD, FOURTH = 0x13CA, 0x030A


def good_password(tools, check) -> None:
    with Air(tools) as air:
        check("joins with the right password", air.until(air.is_connected), air)
        check("everything arrives, both ways and to everybody", all(air.talks() for _ in range(10)), air)
        air.speak(bytes(1400))
        air.say(bytes(1400))
        check("long frames too", air.until(lambda: any(len(f) == 1414 for f in air.received) and any(len(f) == 1406 for f in air.at_ap), 3), air)


def wrong_password(tools, check) -> None:
    with Air(tools, "incorrect horse") as air:
        air.until(air.ended, 15)
        check("a wrong password is recognised", air.texts == ["lost: WrongPassword"], air)


def krack(tools, check) -> None:
    """Loses the last answer: the access point repeats its message, and the keys must not start again."""
    with Air(tools) as air:
        lost = []

        def lose(frame: bytes) -> list[bytes]:
            if is_eapol(frame, FOURTH) and len(lost) < 2:
                lost.append(frame)
                return []
            return [frame]

        air.to_ap = lose
        air.until(lambda: air.texts == ["connected"])
        # The station already speaks with its key while the access point repeats.
        for i in range(30):
            air.say(b"early %d" % i)
        ok = air.until(lambda: len(lost) == 2 and STATION in air.keys) and len(air.seen) >= 30
        check("the third message comes three times: no number is used twice", ok and air.talks() and not air.wrong, air)


def repeated(tools, check) -> None:
    with Air(tools) as air:
        air.until(air.is_connected)
        air.talks()
        before = len(air.received)
        for frame in list(air.captured):
            if frame[0] == 8:  # data, handshake included
                air.give(frame)
        air.until(lambda: False, 1)
        check("frames heard twice are given once", len(air.received) == before and air.talks() and not air.wrong, air)


def corrupted(tools, check) -> None:
    """Each message of the access point comes with 60 copies that somebody has changed."""
    with Air(tools) as air:
        def damage(frame: bytes) -> list[bytes]:
            if frame[0] != 8:
                return [frame]
            copies = []
            for _ in range(60):
                copy = bytearray(frame)
                copy[24 + int.from_bytes(os.urandom(2), "big") % (len(copy) - 24)] ^= 1 << os.urandom(1)[0] % 8
                copies.append(bytes(copy))
            return [*copies, frame]

        air.to_station = damage
        check("joins in spite of false messages", air.until(air.is_connected, 15), air)
        air.to_station = lambda frame: [frame]
        air.speak(b"to be changed")
        air.until(lambda: air.received, 2)
        frame, before = air.captured[-1], len(air.received)
        higher = int.from_bytes(frame[24:26], "little") + 1
        frame = frame[:24] + higher.to_bytes(2, "little") + frame[26:]
        for at in range(len(frame)):
            for bit in range(8):
                copy = bytearray(frame)
                copy[at] ^= 1 << bit
                air.give(bytes(copy))
        air.until(lambda: False, 1)
        check("no changed frame is accepted", len(air.received) == before and air.talks(), air)


def invented(tools, check) -> None:
    with Air(tools) as air:
        air.until(air.is_connected)
        air.talks(3)
        before = len(air.received)
        air.speak(b"clear", key=None)
        air.speak(b"clear for all", to=ALL, key=None)
        air.speak(b"key of the others", key=air.group())  # known by every station of the network
        air.speak(b"key of one", to=ALL, key=air.pair())
        air.speak(b"piece", control=0x0608)
        air.speak(b"last piece", fragment=1)
        air.speak(b"aggregate", control=0x0288)
        air.speak(b"echo", to=ALL, source=STATION)
        air.give(air.data(STATION, OTHER, LLC + b"\x88\x8e" + b"\2\3\0\x5f\2" + bytes(94), None))
        air.until(lambda: False, 1)
        check("clear frames, pieces, and the key of the others are refused", len(air.received) == before and air.talks(), air)


def downgraded(tools, check) -> None:
    """Somebody changes the beacons so that the station asks for less."""
    with Air(tools) as air:
        # The flags of the network say "no pre-authentication": the attacker says the contrary.
        def lie(frame: bytes) -> bytes:
            at = frame.index(bytes.fromhex("30140100000fac04"))
            return frame[: at + 20] + bytes([frame[at + 20] ^ 1]) + frame[at + 21 :]

        air.change_beacon = lie
        # Answers to probes say the same as beacons.
        air.to_station = lambda frame: [lie(frame)] if frame[0] == 0x50 else [frame]
        air.until(air.ended)
        check("changed beacons are found out", air.texts == ["lost: Deceived"], air)


def new_keys(tools, check) -> None:
    with Air(tools, wpa_group_rekey="2") as air:
        air.until(air.is_connected)
        seen = {air.group()}
        ok = all(air.until(lambda: air.group() not in seen, 6) and (seen.add(air.group()) or air.until(lambda: False, 0.3) or air.talks()) for _ in range(3))
        check("the key of the broadcasts changes three times", ok and not air.wrong, air)
    with Air(tools, wpa_ptk_rekey="3") as air:
        air.until(air.is_connected)
        first = air.pair()
        ok = air.until(lambda: air.keys.get(STATION, first) != first, 8) and not air.until(lambda: False, 0.5)
        check("the key of the station changes", ok and air.talks() and not air.wrong, air)


def ends(tools, check) -> None:
    with Air(tools) as air:
        air.until(air.is_connected)
        air.give(bytes([0xC0, 0, 0, 0]) + STATION + AP + AP + bytes([0, 0, 7, 0]))
        air.until(air.ended, 2)
        check("told to leave, it says so (known limit: anybody can)", air.texts[-1] == "lost: Disconnected(7)", air)
    with Air(tools) as air:
        air.until(air.is_connected)
        air.hostapd.kill()
        air.beacon = b""
        air.until(air.ended, 8)
        check("a network that goes away is noticed", air.texts[-1] == "lost: NoAnswer", air)
    with Air(tools, macaddr_acl="1") as air:
        air.until(air.ended)
        check("a refusal is told", bool(re.match(r"lost: (Refused|Disconnected|NoAnswer)", air.texts[-1])), air)


def refused_networks(tools, check) -> None:
    for name, changes in {
        "TKIP": {"rsn_pairwise": "TKIP"}, "WPA and WPA2 mixed": {"wpa": "3", "wpa_pairwise": "TKIP CCMP"},
        "protected management required": {"ieee80211w": "2", "wpa_key_mgmt": "WPA-PSK-SHA256"},
        "no password": {"wpa": "", "wpa_key_mgmt": "", "rsn_pairwise": "", "wpa_passphrase": ""},
    }.items():
        with Air(tools, **changes) as air:
            air.until(air.ended, 4)
            check(f"not joined: {name}", air.texts and air.texts[0].startswith("no network"), air)


CASES = {f.__name__.replace("_", "-"): f for f in (good_password, wrong_password, krack, repeated, corrupted, invented, downgraded, new_keys, ends, refused_networks)}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--source", type=Path, help="archive of hostapd, if already there")
    ap.add_argument("--work", type=Path, default=REPO / "target/wifi")
    ap.add_argument("--case", choices=CASES, action="append")
    args = ap.parse_args()
    args.work.mkdir(parents=True, exist_ok=True)
    hostapd = build_hostapd(args.work, args.source)
    subprocess.run(["cargo", "build", "--release", "--locked", "-p", "exo-wifi", "--example", "on_a_socket"], cwd=REPO / "libs", check=True)
    folder = Path(os.environ.get("CARGO_TARGET_DIR", REPO / "libs/target"))
    tools = (hostapd, folder / "release/examples/on_a_socket", args.work)
    failed = 0

    def check(name: str, ok: object, air: Air) -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {air.texts} {air.wrong[:3]}'}", flush=True)

    for case in args.case or CASES:
        CASES[case](tools, check)
    print(f"wifi: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
