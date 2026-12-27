#!/usr/bin/env python3
"""Checks the network stack, its signed policy and TLS 1.3 in QEMU, without Internet access.

The host plays the other side: a DNS server, two HTTPS servers (one with a certificate from an
unknown authority), a certificate authority and a TCP port the policy does not allow. The
policy is in `enforce` mode. Then ExoPhoenix switches kernels, and each network process is
killed in turn: every time the network must come back, with the same rules. A second machine
does the essential with Intel cards instead of virtio-net. Keys, certificates and policy are thrown away: the root image is
built in a copy of the tree, and the project keys are neither read nor needed.

Usage (after `make iso-release`; needs qemu-system-x86 and openssl):

    python3 scripts/qemu/run_network_check.py [--iso exo-os.iso] [--work target/network-check]
"""
from __future__ import annotations

import argparse
import fcntl
import ipaddress
import re
import shutil
import socket
import ssl
import subprocess
import sys
import threading
import time
from pathlib import Path

from guest import REPO, GuestError, Machine

DNS, TLS, TLS_UNKNOWN, FORBIDDEN, CA_PORT = 15353, 18443, 18444, 18445, 18446
HOST = "10.0.2.2"  # the host, seen from the guest
PAGE = b"hello from the host"
CPU = ("-cpu", "max")  # RDRAND: without it the kernel refuses to seed TLS
CARD = "netdev=net0,mac=02:45:58:4f:00:01"
POLICY = f"""mode enforce
admission_ttl 300 3600
resolver udp {HOST} {DNS}
pact 1 class:exosh name_tls ports={TLS},{TLS_UNKNOWN} names=api.exo.test,unknown.exo.test
pact 2 class:exosh pinned {HOST} proto=icmp
pact 3 class:exosh pinned {HOST} ports={CA_PORT}
pact 4 class:exosh listen ports=8443
"""
LEAF = "subjectAltName=DNS:{}\nbasicConstraints=CA:FALSE\nauthorityKeyIdentifier=keyid\n"
PUBKEYS = ("libs/exo-tls-client/src/roots_pubkey.rs", "libs/exo-netpolicy/src/pacts_pubkey.rs")


def sh(*cmd: object, cwd: Path = REPO, **kwargs) -> None:
    done = subprocess.run([str(c) for c in cmd], cwd=cwd, capture_output=True, text=True, **kwargs)
    if done.returncode:
        raise SystemExit(f"{' '.join(map(str, cmd))[:200]}\n{(done.stdout + done.stderr)[-3000:]}")


def copy_tree(tree: Path) -> None:
    """Tracked and new files only: never `.secrets/`. Unchanged files keep their date."""
    listed = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
                            cwd=REPO, capture_output=True, check=True).stdout
    for name in filter(None, listed.decode().split("\0")):
        src, dst = REPO / name, tree / name
        if name in PUBKEYS and dst.exists() or not src.is_file():
            continue
        if dst.exists() and dst.stat().st_mtime == src.stat().st_mtime:
            continue
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
    # A module that has become a folder would be there twice.
    known = {tree / name for name in listed.decode().split("\0") if (REPO / name).is_file()}
    for old in set(tree.glob("*/**/*.rs")) - known:
        if old.relative_to(tree).parts[0] != "target":
            old.unlink()


def certificate(work: Path, name: str, ca: str | None, host: str) -> None:
    """`name`.pem and `name`.key: an authority if `ca` is None, else a server of that authority."""
    key, pem = work / f"{name}.key", work / f"{name}.pem"
    sh("openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", key)
    ext = work / f"{name}.ext"
    if ca is None:
        sh("openssl", "req", "-x509", "-new", "-key", key, "-sha256", "-days", "30", "-subj", f"/CN={host}",
           "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-out", pem)
        return
    ext.write_text(LEAF.format(host))
    csr = work / f"{name}.csr"
    sh("openssl", "req", "-new", "-key", key, "-subj", f"/CN={host}", "-out", csr)
    sh("openssl", "x509", "-req", "-in", csr, "-CA", work / f"{ca}.pem", "-CAkey", work / f"{ca}.key",
       "-CAcreateserial", "-days", "30", "-sha256", "-extfile", ext, "-out", pem)


def build(work: Path, own: Path) -> Path:
    """Compiles in `work`, shared by the benches. The certificates and the image are for one bench: they
    go to `own`, so that another bench cannot change them while this one runs."""
    own.mkdir(parents=True, exist_ok=True)
    with (work / "lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        tree = work / "tree"
        copy_tree(tree)
        if not (tree / ".secrets/net_pacts.seed").exists():
            sh("make", "keygen-tls-roots", "keygen-net-pacts", cwd=tree)
        certificate(own, "ca", None, "Exo-OS test authority")
        certificate(own, "other-ca", None, "Unknown authority")
        certificate(own, "api", "ca", "api.exo.test")
        certificate(own, "unknown", "other-ca", "unknown.exo.test")
        (own / "pacts.conf").write_text(POLICY)
        sh("make", "rootfs-image", "EXO_PROFILE=pure", f"EXO_TLS_ROOTS={own / 'ca.pem'}",
           f"EXO_NET_PACTS={own / 'pacts.conf'}", cwd=tree)
        shutil.copyfile(tree / "target/qemu/exofs-root.img", own / "root.img")
    return own / "root.img"


class Host:
    """The other side of the network: listens on `address`, that the guest sees as `seen_as`."""

    def __init__(self, work: Path, address: str = "127.0.0.1", seen_as: str = HOST) -> None:
        self.work = work
        self.seen_as = ipaddress.ip_address(seen_as)
        family = socket.AF_INET6 if ":" in address else socket.AF_INET
        self.asked: list[str] = []
        self.reached: list[int] = []
        self.dns = socket.socket(family, socket.SOCK_DGRAM)
        self.dns.bind((address, DNS))
        threading.Thread(target=self._dns, daemon=True).start()
        for port, handler in ((TLS, lambda s: self._https(s, "api")), (FORBIDDEN, lambda s: None),
                              (TLS_UNKNOWN, lambda s: self._https(s, "unknown")), (CA_PORT, self._sign)):
            listener = socket.create_server((address, port), family=family)
            threading.Thread(target=self._serve, args=(listener, port, handler), daemon=True).start()

    def _dns(self) -> None:
        while True:
            query, peer = self.dns.recvfrom(1500)
            self.dns.sendto(self.resolve(query), peer)

    def resolve(self, query: bytes) -> bytes:
        labels, at = [], 12
        while query[at]:
            labels.append(query[at + 1:at + 1 + query[at]].decode())
            at += 1 + query[at]
        name, end = ".".join(labels).lower(), at + 5
        self.asked.append(name)
        known = name.endswith(".exo.test")
        kind, data = b"\0\1" if self.seen_as.version == 4 else b"\0\x1c", self.seen_as.packed
        answer = b"\xc0\x0c" + kind + b"\0\1" + (600).to_bytes(4, "big") + len(data).to_bytes(2, "big") + data
        if not known or query[end - 4:end - 2] != kind:
            answer = b""
        head = query[:2] + (b"\x81\x80" if known else b"\x81\x83") + b"\0\1" + bytes([0, bool(answer), 0, 0, 0, 0])
        return head + query[12:end] + answer

    def _serve(self, listener: socket.socket, port: int, handler) -> None:
        while True:
            conn, _ = listener.accept()
            self.reached.append(port)
            conn.settimeout(30)
            try:
                handler(conn)
            except OSError:
                pass  # the guest refused the certificate: that is one of the checks
            finally:
                conn.close()

    def _https(self, conn: socket.socket, name: str) -> None:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.minimum_version = ssl.TLSVersion.TLSv1_3
        context.load_cert_chain(self.work / f"{name}.pem", self.work / f"{name}.key")
        with context.wrap_socket(conn, server_side=True) as tls:
            tls.recv(4096)
            tls.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\n\r\n" % len(PAGE) + PAGE)
            tls.unwrap()

    def _sign(self, conn: socket.socket) -> None:
        """Certificate for the Ed25519 key that the guest keeps in `crypto_server`."""
        line = b""
        while not line.endswith(b"\n"):
            got = conn.recv(256)
            if not got:
                return
            line += got
        der, pub, out = (self.work / f"guest.{x}" for x in ("der", "pub", "pem"))
        der.write_bytes(bytes.fromhex("302a300506032b6570032100") + bytes.fromhex(line.decode().strip()))
        sh("openssl", "pkey", "-pubin", "-inform", "DER", "-in", der, "-out", pub)
        ext = self.work / "guest.ext"
        ext.write_text(LEAF.format("guest.exo.test"))
        sh("openssl", "x509", "-new", "-force_pubkey", pub, "-subj", "/CN=guest.exo.test", "-days", "30",
           "-CA", self.work / "ca.pem", "-CAkey", self.work / "ca.key", "-CAcreateserial", "-extfile", ext,
           "-out", out)
        conn.sendall(out.read_bytes())


def ask_guest(work: Path, port: int, address: str = "127.0.0.1") -> str:
    """Connects to the HTTPS server of the guest and checks its certificate."""
    context = ssl.create_default_context(cafile=work / "ca.pem")
    with socket.create_connection((address, port), timeout=30) as raw:
        with context.wrap_socket(raw, server_hostname="guest.exo.test") as tls:
            tls.sendall(b"GET / HTTP/1.1\r\nHost: guest.exo.test\r\n\r\n")
            page = b""
            while b"crypto)" not in page:
                got = tls.recv(4096)
                if not got:
                    break
                page += got
            return f"{tls.version()} {page.decode()}"


def works_again(vm: Machine, host: Host, timeout: float = 60, address: str = HOST) -> str | None:
    """Waits for TLS to work, then checks that the policy still holds. None if all is well."""
    deadline = time.time() + timeout
    while "200 OK" not in (out := vm.run(f"tlsget api.exo.test {TLS}")):
        if time.time() > deadline:
            return f"no TLS after {timeout:.0f} s: {out}"
        time.sleep(2)
    out = vm.run(f"tcping {address} {FORBIDDEN}") + vm.run("resolve secret.other.test 443")
    if out.count("errno -13") != 2 or FORBIDDEN in host.reached or any("other" in name for name in host.asked):
        return f"the policy no longer holds: {out}"
    return None


def kill_and_check(vm: Machine, host: Host, victim: str, address: str = HOST) -> str | None:
    """Ends a server. None if there is a new one, and the network is back."""
    mark = len(vm.log())
    wrong = vm.restart(victim) or works_again(vm, host, address=address)
    if b"cannot register" in vm.log()[mark:]:
        return "a restarted server could not register its name"
    return wrong


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--work", type=Path, default=REPO / "target/network-check")
    args = ap.parse_args()
    work = args.work.resolve()
    work.mkdir(parents=True, exist_ok=True)
    own = work / "network"
    root, disk = build(work, own), own / "disk.img"
    shutil.copyfile(root, disk)

    host = Host(own)
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        forwarded = probe.getsockname()[1]
    # `iommu_platform`: the card must sit behind the IOMMU.
    extra = (*CPU, "-netdev", f"user,id=net0,hostfwd=tcp:127.0.0.1:{forwarded}-:8443", "-device",
             f"virtio-net-pci-non-transitional,iommu_platform=on,{CARD}")
    failed = 0

    def check(name: str, ok: bool, detail: str) -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}" + ("" if ok else f"\n      {detail[-600:]}"), flush=True)

    try:
        with Machine(args.iso, disk, extra=extra) as vm:
            vm.boot()
            out = vm.run(f"ping {HOST}")
            check("ping: the host answers", bool(re.search(r"\b(reply|bytes) from|time[=<]", out)), out)
            out = vm.run(f"resolve api.exo.test {TLS}")
            check("DNS: an allowed name is resolved", HOST in out, out)
            out = vm.run("resolve secret.other.test 443")
            check("policy: another name is refused", "failed" in out and "-13" in out, out)
            check("policy: a refused name never leaves the machine",
                  not any("other" in name for name in host.asked), str(host.asked))
            out = vm.run(f"tlsget api.exo.test {TLS}")
            check("TLS 1.3: page received, certificate verified",
                  "certificate verified" in out and "TLSv1_3" in out and "200 OK" in out, out)
            out = vm.run(f"tlsget unknown.exo.test {TLS_UNKNOWN}")
            check("TLS: a certificate from an unknown authority is refused",
                  "UnknownIssuer" in out and "200 OK" not in out, out)
            out = vm.run(f"tcping {HOST} {FORBIDDEN}")
            check("policy: a port outside the pacts is refused", "errno" in out and FORBIDDEN not in host.reached,
                  f"{out} reached={host.reached}")
            start = vm.start(f"tlsserve 8443 {HOST} {CA_PORT} 1")
            listening = vm.wait(b"listening on port", 40, start)
            page = ask_guest(own, forwarded) if listening else vm.log()[start:].decode("utf-8", "replace")
            check("TLS server: key in crypto_server, page served",
                  page.startswith("TLSv1.3") and "hello from Exo-OS" in page, page)
            for _ in range(2):
                out = vm.admin("switch")
                wrong = works_again(vm, host) if "switch completed" in out else out
                check("ExoPhoenix switch: network and policy are back", not wrong, str(wrong))
            for victim in ("network_server", "net_policy_server", "crypto_server", "virtio_net_driver"):
                wrong = kill_and_check(vm, host, victim)
                check(f"{victim} killed: network and policy are back", not wrong, str(wrong))
            out = vm.run("uptime")
            check("the machine still answers", bool(out), out)
        # An old card, and the one of many PCs (82574L).
        for card in ("e1000", "e1000e", "rtl8139"):
            shutil.copyfile(root, disk)
            # Most PCs have memory above 4 GiB, where some cards cannot write.
            mem = "6G" if card == "rtl8139" else "2G"
            with Machine(args.iso, disk, mem=mem, extra=(*CPU, "-netdev", "user,id=net0", "-device", f"{card},{CARD}")) as vm:
                wrong = works_again(vm.boot(), host)
                check(f"{card}: TLS works, the policy holds", not wrong, str(wrong))
                wrong = kill_and_check(vm, host, "e1000_driver")
                check(f"{card}: driver killed, network and policy are back", not wrong, str(wrong))
    except (GuestError, OSError) as err:
        check("bench", False, str(err))
    disk.unlink(missing_ok=True)
    print(f"network: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
