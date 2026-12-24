#!/usr/bin/env python3
"""Checks IPv6 against the kernel of Linux, on a network that has nothing else.

A small Linux machine (`linux_peer.py`) is the router, the name server and every service. The guest must
find its address and its router alone, and speak TLS, resolve names, receive and send at a fair rate, and
serve a page. Then an address is already taken, the network changes its numbers, its router leaves and
comes back, somebody sends everything that is wrong, ExoPhoenix switches kernels, and the network server is
killed: every time the network must come back, with the same rules. Keys and policy are thrown away, as in
`run_network_check.py`.

Usage (after `make iso-release`; `linux_peer.py` says how to get the packages):

    python3 scripts/qemu/run_ipv6_check.py [--iso exo-os.iso] [--work target/network-check] --linux DIRECTORY
"""
from __future__ import annotations

import argparse
import ipaddress
import os
import re
import shutil
import socket
import sys
import time
from pathlib import Path

import ipv6_peer
import run_link_check as link_check
import run_network_check as network
from guest import REPO, GuestError, Machine
from ipv6_peer import ME, OTHER_PREFIX, PREFIX
from linux_peer import LinuxPeer, PeerError
from run_link_check import MIB, SINK, SIZE, SOURCE

# Behind the router.
FAR = "2001:db8:ffff::1"
POLICY = f"""mode enforce
admission_ttl 300 3600
resolver udp 10.9.9.9 53
resolver udp {ME} {network.DNS}
pact 1 class:exosh name_tls ports={network.TLS},{network.TLS_UNKNOWN} names=api.exo.test,unknown.exo.test
pact 2 class:exosh pinned {ME} proto=icmp
pact 3 class:exosh pinned {ME} ports={network.CA_PORT},{SOURCE},{SINK}
pact 4 class:exosh listen ports=8443
pact 5 class:exosh pinned {FAR} ports=80
"""
CARD_MAC = "02:45:58:4f:00:01"


def cable() -> tuple[str, str]:
    """Options of QEMU for the two ends of a cable."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as one, socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as two:
        ports = []
        for end in (one, two):
            end.bind(("127.0.0.1", 0))
            ports.append(end.getsockname()[1])
    ends = [f"dgram,id=net0,local.type=inet,local.host=127.0.0.1,local.port={here},remote.type=inet,"
            f"remote.host=127.0.0.1,remote.port={there}" for here, there in (ports, ports[::-1])]
    return ends[0], ends[1]


class Services:
    """What the services have seen, as `works_again` reads it."""

    def __init__(self, linux: LinuxPeer) -> None:
        self.linux = linux

    @property
    def asked(self) -> list[str]:
        return self.linux.ask("state")["asked"]

    @property
    def reached(self) -> list[int]:
        return self.linux.ask("state")["reached"]


def addresses(linux: LinuxPeer, prefix: str) -> list[str]:
    """Those that the guest has used."""
    inside = ipaddress.ip_network(f"{prefix}/64")
    return [address for address, mac in linux.ask("state")["seen"].items() if ipaddress.ip_address(address) in inside and mac == CARD_MAC]


def announced(vm: Machine, prefix: str, start: int = 0) -> str | None:
    """Waits for the guest to say that it has an address there."""
    start_of_it, deadline = prefix.rstrip(":"), time.time() + 60
    while time.time() < deadline:
        found = re.findall(rb"IPv6 address ([0-9a-f:]+)", vm.log()[start:])
        for address in reversed(found):
            if address.decode().startswith(start_of_it):
                return address.decode()
        time.sleep(0.5)
    return None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--work", type=Path, default=REPO / "target/network-check")
    ap.add_argument("--linux", type=Path, default=os.environ.get("EXO_LINUX_PEER"), help="see linux_peer.py")
    ap.add_argument("--seed", type=int, default=1, help="of the hostile packets")
    ap.add_argument("--hostile", type=float, default=60, help="seconds of hostile packets")
    args = ap.parse_args()
    if not args.linux:
        ap.error("--linux, or EXO_LINUX_PEER: the kernel of the other side")
    network.POLICY = POLICY
    work = args.work.resolve()
    work.mkdir(parents=True, exist_ok=True)
    own = work / "ipv6"
    root, disk = network.build(work, own), own / "disk.img"
    program = Path(ipv6_peer.__file__).resolve()
    failed = 0

    def check(name: str, ok: bool, detail: object = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}" + ("" if ok else f"\n      {str(detail)[-600:]}"), flush=True)

    def card(end: str) -> tuple[str, ...]:
        return (*network.CPU, "-netdev", end, "-device",
                f"virtio-net-pci-non-transitional,iommu_platform=on,netdev=net0,mac={CARD_MAC}")

    def is_back(vm: Machine, linux: LinuxPeer) -> str | None:
        return network.works_again(vm, Services(linux), address=ME)

    def essentials(vm: Machine, linux: LinuxPeer) -> str:
        address = announced(vm, PREFIX)
        check("the guest finds an address alone", bool(address), vm.log()[-600:])
        wrong = is_back(vm, linux)
        start = len(vm.log())
        check("TLS 1.3 by name, and the policy holds", not wrong, wrong)
        check("no part of the address says which card this is", address and "58ff:fe4f" not in address, address)
        out = vm.run(f"ping {ME}")
        check("ping: Linux answers", f"bytes from {ME}" in out, out)
        out = vm.run(f"resolve api.exo.test {network.TLS}")
        check("DNS: the address is an IPv6 one", ME in out, out)
        out = vm.run(f"tlsget unknown.exo.test {network.TLS_UNKNOWN}")
        check("TLS: a certificate from an unknown authority is refused", "UnknownIssuer" in out and "200 OK" not in out, out)
        check("the IPv4 name server is left aside", b"10.9.9.9" not in vm.log()[start:], vm.log()[start:])
        return address or ""

    try:
        ours, theirs = cable()
        with LinuxPeer(args.linux, program, own, theirs, ipv6_peer.SETUP) as linux:
            shutil.copyfile(root, disk)
            with Machine(args.iso, disk, extra=card(ours)) as vm:
                vm.boot()
                address = essentials(vm, linux)
                for name, port, arguments in (("receives", SOURCE, ""), ("sends", SINK, f" {SIZE // MIB}")):
                    out = vm.run(f"netrate {ME} {port}{arguments}", 180)
                    time.sleep(1)
                    state = linux.ask("state")
                    got = state["received"] if arguments else int((re.search(r"(\d+) bytes in", out) or [0, 0])[1])
                    check(f"{name} {SIZE // MIB} MiB, in pieces that every link carries", got == SIZE and state["largest"] <= 1220,
                          f"{got} bytes, pieces of {state['largest']}: {out}")
                    print(f"      {out.splitlines()[-1] if out else ''}")
                start = vm.start(f"tlsserve 8443 {ME} {network.CA_PORT} 1")
                listening = vm.wait(b"listening on port", 40, start)
                page = linux.ask("page", address) if listening else vm.log()[start:]
                check("the guest serves a page to Linux", "hello from Exo-OS" in str(page), page)
                for size in (56, 1200):
                    wrong = linux.ask("echo", address, size)
                    check(f"the guest answers a ping of {size} bytes", not wrong, wrong)
                check("one address, and nothing else is ever said on the link",
                      addresses(linux, PREFIX) == [address], linux.ask("state")["seen"])

                # The network is renumbered: the old prefix is there for the connections that it has, no more.
                start = len(vm.log())
                linux.ask("announce", [[PREFIX, 7200, 0], [OTHER_PREFIX, 7200, 3600]], 1800)
                later = announced(vm, OTHER_PREFIX, start)
                check("another prefix: another address", bool(later) and later.split(":")[-4:] != address.split(":")[-4:], later)
                wrong = is_back(vm, linux)
                check("another prefix: the network works", not wrong and later in addresses(linux, OTHER_PREFIX),
                      f"{wrong} {linux.ask('state')['seen']}")

                linux.ask("announce", [[PREFIX, 7200, 3600]], 0)
                time.sleep(3)
                out = vm.run(f"tcping {FAR} 80")
                check("the router leaves: nothing far is reached", "errno -101" in out, out)
                linux.ask("announce", [[PREFIX, 7200, 3600]], 1800)
                wrong = is_back(vm, linux)
                check("the router is back: so is the network", not wrong, wrong)

                mark = len(vm.log())
                sent = linux.ask("hostile", address, CARD_MAC, args.seed, args.hostile, timeout=args.hostile + 60)
                log = vm.log()[mark:].decode("utf-8", "replace")
                check(f"{sent} hostile packets: nothing breaks", sent > 1000 and "panic" not in log, log[-600:])
                # The router says again what is so.
                linux.ask("announce", [[PREFIX, 7200, 3600]], 1800)
                wrong = is_back(vm, linux) or linux.ask("echo", address, 56)
                check("after them, the network works", not wrong, wrong)
                check("the prefix of a stranger is not taken", not addresses(linux, "2001:db8:bad::"), linux.ask("state")["seen"])

                for _ in range(2):
                    out = vm.run("exo phoenix switch")
                    wrong = is_back(vm, linux) if "switch completed" in out else out
                    check("ExoPhoenix switch: network and policy are back", not wrong, wrong)
                for victim in ("network_server", "net_policy_serve", "virtio_net_drive"):
                    mark = len(vm.log())
                    wrong = network.kill_and_check(vm, Services(linux), victim, ME)
                    check(f"{victim} killed: network and policy are back", not wrong, wrong)
                    if victim == "network_server":
                        again = announced(vm, PREFIX, mark)
                        check("the address is the same as before", again == address, f"{address} then {again}")
                out = vm.run("cat /etc/resolv.conf")
                check("/etc/resolv.conf has the name server of the network", f"nameserver {ME}" in out, out)

        # The two first addresses of the guest are taken: for the link, then for the network.
        ours, theirs = cable()
        with LinuxPeer(args.linux, program, own, theirs, ipv6_peer.SETUP) as linux:
            linux.ask("claim", 2)
            shutil.copyfile(root, disk)
            with Machine(args.iso, disk, extra=card(ours)) as vm:
                vm.boot()
                address = announced(vm, PREFIX)
                wrong = is_back(vm, linux)
                claimed = linux.ask("state")["claimed"]
                used = [other for other in claimed if other in linux.ask("state")["seen"]]
                check("addresses that somebody has: others are found", len(claimed) == 2 and not used and not wrong and address not in claimed,
                      f"claimed {claimed}, used {used}, {address}: {wrong}")
    except (GuestError, PeerError, OSError) as err:
        check("bench", False, str(err))
    disk.unlink(missing_ok=True)
    print(f"ipv6: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
