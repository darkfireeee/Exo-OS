#!/usr/bin/env python3
"""Checks that the date comes from the network, and that nobody on the way can change it.

Three real NTS servers (`chronyd`) run here, one of them three days ahead. Between them and the guest, a
relay forges, repeats or holds back what they say. The clock of the guest starts in 2031. Keys,
certificates and policy are thrown away, as in `run_network_check.py`.

Usage (after `make iso-release`; needs chrony and faketime):

    python3 scripts/qemu/run_time_check.py [--iso exo-os.iso] [--work target/network-check]
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

import run_network_check as network
from guest import REPO, GuestError, Machine

# Name, port of the keys, port of the time. The guest sees 10.0.2.2, that is 127.0.0.1: the relay.
SERVERS = {"one": (14461, 11231), "two": (14462, 11232), "liar": (14463, 11233)}
REAL = "127.0.0.2"
DOT = 15853
YEAR = 365 * 86_400
START = "2031-03-01T00:00:00"


class Relay:
    """Carries the packets of one server, and changes them as `mode` says."""

    def __init__(self, keys: int, ntp: int) -> None:
        self.mode, self.forged = "pass", 0
        self.old: list[bytes] = []
        self.udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.udp.bind(("127.0.0.1", ntp))
        self.ntp = ntp
        threading.Thread(target=self._time, daemon=True).start()
        listener = socket.create_server(("127.0.0.1", keys))
        threading.Thread(target=self._keys, args=(listener, keys), daemon=True).start()

    def _keys(self, listener: socket.socket, port: int) -> None:
        while True:
            client, _ = listener.accept()
            threading.Thread(target=self._pipe, args=(client, port), daemon=True).start()

    @staticmethod
    def _pipe(client: socket.socket, port: int) -> None:
        def copy(source: socket.socket, target: socket.socket) -> None:
            try:
                while data := source.recv(4096):
                    target.sendall(data)
                target.shutdown(socket.SHUT_WR)
            except OSError:
                pass

        try:
            server = socket.create_connection((REAL, port), timeout=10)
        except OSError:
            client.close()
            return
        back = threading.Thread(target=copy, args=(server, client), daemon=True)
        back.start()
        copy(client, server)
        back.join(10)
        client.close()
        server.close()

    def _time(self) -> None:
        while True:
            question, guest = self.udp.recvfrom(2000)
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server:
                server.settimeout(1)
                server.sendto(question, (REAL, self.ntp))
                try:
                    answer = server.recv(2000)
                except OSError:
                    continue
            for packet in self._change(question, answer):
                self.udp.sendto(packet, guest)

    def _change(self, question: bytes, answer: bytes) -> list[bytes]:
        def tomorrow(packet: bytes) -> bytes:
            later = [(int.from_bytes(packet[at:at + 4], "big") + 86_400).to_bytes(4, "big") + packet[at + 4:at + 8] for at in (32, 40)]
            return packet[:32] + b"".join(later) + packet[48:]

        # What somebody on the way can send: a changed date, an old answer with the right question copied
        # into it, plain NTP, a refusal, and the question itself.
        lies = [tomorrow(answer), tomorrow(answer)[:48], tomorrow(answer)[:48 + 36], question]
        lies += [old[:24] + answer[24:32] + old[32:48] + answer[48:84] + old[84:] for old in self.old[-3:]]
        self.old.append(answer)
        if self.mode == "pass":
            return [answer]
        self.forged += len(lies)
        return lies if self.mode == "forge" else [*lies, answer]


def dns_over_tls(own: Path, host: network.Host) -> None:
    """The names are asked over TLS, as with the policy of the image: its certificate has dates too."""
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(own / "dns.pem", own / "dns.key")
    listener = socket.create_server(("127.0.0.1", DOT))

    def serve(conn: socket.socket) -> None:
        try:
            with context.wrap_socket(conn, server_side=True) as tls:
                while size := tls.recv(2):
                    answer = host.resolve(tls.recv(int.from_bytes(size, "big")))
                    tls.sendall(len(answer).to_bytes(2, "big") + answer)
        except OSError:
            pass

    def accept() -> None:
        while True:
            threading.Thread(target=serve, args=(listener.accept()[0],), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()


def chronyd(own: Path, name: str, later: int) -> subprocess.Popen:
    keys, ntp = SERVERS[name]
    config, state = own / f"{name}.conf", own / f"{name}-state"
    state.mkdir(exist_ok=True)
    config.write_text(f"local stratum 2\nallow all\nport {ntp}\nntsport {keys}\nbindaddress {REAL}\ncmdport 0\nbindcmdaddress /\n"
                      f"ntsserverkey {own / name}.key\nntsservercert {own / name}.pem\nntsdumpdir {state}\npidfile {state}/pid\n")
    # AppArmor holds the installed one to the settings of the host.
    program = own / "chronyd"
    if not program.exists():
        shutil.copy2(shutil.which("chronyd", path=f"{os.environ['PATH']}:/usr/sbin"), program)
    command = [str(program), "-x", "-d", "-U", "-u", "root", "-f", str(config)]
    if later:
        command = ["faketime", "-f", f"+{later}s", *command]
    # `faketime` starts another process: a group, to end both.
    journal = own / f"{name}.log"
    server = subprocess.Popen(command, stdout=journal.open("w"), stderr=subprocess.STDOUT, start_new_session=True)
    time.sleep(1)
    if server.poll() is not None:
        raise SystemExit(f"chronyd does not start: {journal.read_text()[-600:]}")
    return server


def stop(server: subprocess.Popen) -> None:
    os.killpg(server.pid, signal.SIGKILL)
    server.wait()


def clock_of(vm: Machine) -> float:
    """Date of the guest, in seconds."""
    out = vm.run("date +%s")
    if not (found := re.search(r"^(\d{9,11})$", out, re.M)):
        raise GuestError(f"date: {out}")
    return float(found.group(1))


def machine_clock(vm: Machine) -> float:
    """Date of the clock that a battery would keep running, as the emulated PC has it."""
    vm.qmp.sendall(b'{"execute": "qom-get", "arguments": {"path": "/machine", "property": "rtc-time"}}\r\n')
    text = b""
    while b"tm_year" not in text or not text.rstrip().endswith(b"}"):
        text += vm.qmp.recv(65536)
    tm = next(json.loads(line)["return"] for line in text.splitlines() if b"tm_year" in line)
    import calendar
    return calendar.timegm((tm["tm_year"] + 1900, tm["tm_mon"] + 1, tm["tm_mday"], tm["tm_hour"], tm["tm_min"], tm["tm_sec"]))


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--work", type=Path, default=REPO / "target/network-check")
    args = ap.parse_args()
    work = args.work.resolve()
    work.mkdir(parents=True, exist_ok=True)
    own = work / "time"
    network.POLICY += "".join(f"time nts {name}.exo.test {keys}\n" for name, (keys, _) in SERVERS.items())
    network.POLICY = re.sub(r"resolver .*", f"resolver dot {network.HOST} {DOT} dns.exo.test", network.POLICY)
    root = network.build(work, own)
    for name in (*SERVERS, "dns"):
        network.certificate(own, name, "ca", f"{name}.exo.test")
    dns_over_tls(own, network.Host(own))
    relays = {name: Relay(*ports) for name, ports in SERVERS.items()}
    servers = {name: chronyd(own, name, 3 * 86_400 if name == "liar" else 0) for name in SERVERS}
    failed = 0

    def check(name: str, ok: bool, detail: object = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {str(detail)[-500:]}'}", flush=True)

    def guest(tmp: str, start: str = START) -> Machine:
        disk = Path(tmp) / "root.img"
        shutil.copyfile(root, disk)
        card = f"virtio-net-pci-non-transitional,iommu_platform=on,{network.CARD}"
        return Machine(args.iso, disk, extra=(*network.CPU, "-rtc", f"base={start}", "-netdev", "user,id=net0", "-device", card))

    def says(vm: Machine) -> str:
        return "\n".join(re.findall(r"net_policy_server: .*", vm.log().decode("utf-8", "replace"))[-6:])

    def is_right(vm: Machine) -> bool:
        return abs(clock_of(vm) - time.time()) < 4

    try:
        time.sleep(1)
        check("the three servers run", all(server.poll() is None for server in servers.values()), (own / "one.log").read_text())
        with tempfile.TemporaryDirectory(prefix="exo-time-") as tmp, guest(tmp) as vm:
            for relay in relays.values():
                relay.mode = "noise"
            vm.boot()
            ok = vm.wait(b"clock set:", 60)
            check("a wrong clock is set, with lies among the right answers", ok and is_right(vm), says(vm))
            check("lies have been sent", all(relay.forged > 0 for relay in relays.values()))
            check("two servers win against one", b"3 of 3 servers" in vm.log(), says(vm))
            out = vm.run(f"tlsget api.exo.test {network.TLS}")
            check("then certificates are good", "200 OK" in out, out)
            check("the clock of the machine follows", abs(machine_clock(vm) - time.time()) < 4, machine_clock(vm) - time.time())
        with tempfile.TemporaryDirectory(prefix="exo-time-") as tmp, guest(tmp) as vm:
            for relay in relays.values():
                relay.mode, relay.forged = "forge", 0
            vm.boot()
            ok = vm.wait(b"no answer", 60)
            # Each of the three has been asked, and has lied. On a slow computer, this takes longer than the first refusal.
            limit = time.time() + 60
            while time.time() < limit and not all(relay.forged > 0 for relay in relays.values()):
                time.sleep(0.5)
            time.sleep(10)
            check("only lies: the clock does not move", ok and b"clock set" not in vm.log() and clock_of(vm) - time.time() > 4 * YEAR, says(vm))
            check("lies have been sent", all(relay.forged > 0 for relay in relays.values()))
            for relay in relays.values():
                relay.mode = "pass"
            check("then it is set as soon as the truth passes", vm.wait(b"clock set:", 90) and is_right(vm), says(vm))
        stop(servers["two"])
        with tempfile.TemporaryDirectory(prefix="exo-time-") as tmp, guest(tmp) as vm:
            vm.boot()
            ok = vm.wait(b"2 of 3 time servers answer, and most do not agree: clock not changed", 60)
            check("one server against another: the clock does not move", ok and clock_of(vm) - time.time() > 4 * YEAR, says(vm))
            stop(servers["liar"])
            ok = vm.wait(b"1 of 3 time servers answer", 60)
            check("one server while the others are silent: the clock does not move", ok and clock_of(vm) - time.time() > 4 * YEAR, says(vm))
        # A certificate of somebody else, for the right name.
        stop(servers["one"])
        network.certificate(own, "one", "other-ca", "one.exo.test")
        servers["one"] = chronyd(own, "one", 0)
        with tempfile.TemporaryDirectory(prefix="exo-time-") as tmp, guest(tmp) as vm:
            vm.boot()
            ok = vm.wait(b"time server one.exo.test: TLS:", 60)
            check("a certificate of an unknown authority is refused", ok, says(vm))
        # The battery of the PC is empty, and nobody answers: still not before this software was made.
        for server in servers.values():
            if server.poll() is None:
                stop(server)
        with tempfile.TemporaryDirectory(prefix="exo-time-") as tmp, guest(tmp, "2001-01-01T00:00:00") as vm:
            vm.boot()
            date = clock_of(vm)
            made = int(subprocess.run(["git", "log", "-1", "--format=%ct"], cwd=REPO, capture_output=True, text=True).stdout or 0)
            check("without battery, the date is that of the build", made - 86_400 <= date < time.time(), date)
    except GuestError as err:
        check("the machine answers", False, err)
    finally:
        for server in servers.values():
            if server.poll() is None:
                stop(server)
    print(f"time: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
