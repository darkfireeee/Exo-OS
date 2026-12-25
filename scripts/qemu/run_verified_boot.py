#!/usr/bin/env python3
"""Checks the boot chain in QEMU: firmware -> exo-boot -> kernel -> programs of the disk.

Builds exo-boot in a temporary directory with a throwaway key, signs a copy of the kernel, and
boots it next to altered variants. The project keys are neither read nor needed.

Cases:
  signed          valid signature: boots to the shell; the kernel says Secure Boot is off
  tampered        one byte of a signed kernel changed: refused
  other-key       signed with another key: refused
  unsigned        no signature: refused by default
  unsigned-dev    no signature, `secure_boot_required=false`: boots, but the kernel says so
  sb-signed       UEFI Secure Boot on: the whole chain is reported as verified
  sb-unsigned     Secure Boot on, unsigned kernel, `secure_boot_required=false`: still refused
  sb-loader       Secure Boot on, unsigned exo-boot: refused by the firmware
  old-kernel      a newer kernel starts, then an older one, well signed: refused
  root-unsigned   no signed list of programs on the disk: nothing starts
  root-other-key  list signed with another key: nothing starts
  root-old        an older disk, well signed, under a newer kernel: nothing starts
  root-init       one byte of `init` changed: it does not start
  root-swapped    two signed programs exchanged: `init` does not start
  root-server     one byte of a server changed: it does not run, the rest of the system does
  root-settings   a network policy changed, certificates added: not read, the system starts
  usb-stick       all of it on a USB stick: runs from memory, checked as usual

Usage (after `make iso-release`; needs qemu-system-x86, ovmf, mtools; sbsigntool for `sb-*`):

    python3 scripts/qemu/run_verified_boot.py [--case CASE ...] [--jobs 2] [--out DIR]
"""
from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

from guest import BUSES

REPO = Path(__file__).resolve().parents[2]
OVMF = Path("/usr/share/OVMF")
# Test keys published by the ovmf package, enrolled in OVMF_VARS_4M.snakeoil.fd.
SNAKEOIL_KEY = Path("/usr/share/ovmf/PkKek-1-snakeoil.key")
SNAKEOIL_CERT = Path("/usr/share/ovmf/PkKek-1-snakeoil.pem")
SHELL = "Exo-OS userspace console ready"
DEV = "secure_boot_required=false"
REFUSED = "DEMARRAGE REFUSE : PROGRAMMES DU SYSTEME"
INIT = "init: start"
# Read at each start by `net_policy_server`.
SETTINGS = ("etc/exonet/pacts.signed", "etc/exo-tls/roots.signed")


@dataclass(frozen=True)
class Case:
    kernel: str
    expect: tuple[str, ...]
    config: tuple[str, ...] = ()
    secure_boot: bool = False
    loader_signed: bool = True
    root: str = "signed"
    # Kernel started once before, on the same machine.
    before: str = ""
    # What must not appear.
    never: tuple[str, ...] = ()
    # How the disk is plugged in, if not as `--bus` says.
    bus: str = ""

    @property
    def boots(self) -> bool:
        """The kernel starts, whatever it does then."""
        return SHELL in self.expect or self.root != "signed"


CASES = {
    "signed": Case("signed", (SHELL, "programmes du systeme : verifies", "noyau verifie par exo-boot, mais Secure Boot UEFI inactif"),
                   never=("settings: not the signed content",)),
    "tampered": Case("tampered", ("image kernel ALTEREE",)),
    "other-key": Case("other-key", ("image kernel ALTEREE",)),
    "unsigned": Case("unsigned", ("kernel NON signe alors qu'une signature est requise",)),
    "unsigned-dev": Case("unsigned", (SHELL, "noyau NON verifie par le chargeur de demarrage"), (DEV,), root="unsigned"),
    "sb-signed": Case("signed", (SHELL, "[SECURITE] chaine de demarrage verifiee"), secure_boot=True),
    "sb-unsigned": Case("unsigned", ("kernel NON signe alors qu'une signature est requise",), (DEV,), True),
    "sb-loader": Case("signed", ("Access Denied",), secure_boot=True, loader_signed=False),
    "old-kernel": Case("signed", ("noyau trop ancien",), secure_boot=True, before="newer"),
    "root-unsigned": Case("signed", (REFUSED, "absente du disque"), root="unsigned", never=(INIT,)),
    "root-other-key": Case("signed", (REFUSED, "signee par une autre cle"), root="other-key", never=(INIT,)),
    "root-old": Case("newer", (REFUSED, "plus ancienne que ce noyau"), root="old", never=(INIT,)),
    "root-init": Case("signed", ("INIT ELF REFUSE",), root="init", never=(INIT,)),
    "root-swapped": Case("signed", ("INIT ELF REFUSE",), root="swapped", never=(INIT,)),
    "root-server": Case("signed", (SHELL, "exec failed audio_server rc=-13"), root="server", never=("audio_server: service",)),
    "root-settings": Case("signed", (SHELL, f"settings: not the signed content, refused: /{SETTINGS[0]}", "network frozen"), root="settings"),
    "usb-stick": Case("signed", (SHELL, "programmes du systeme : verifies", "root disk: memory"), bus="usb"),
}


def run(*cmd: object, **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run([str(c) for c in cmd], check=True, **kwargs)


def prepare(work: Path, kernel: Path, rootfs: Path) -> None:
    """Builds exo-boot with a throwaway key, and the variants of the kernel and of the disk."""
    tree = work / "tree"
    shutil.copytree(REPO / "exo-boot", tree / "exo-boot", ignore=shutil.ignore_patterns("target"))
    (tree / "libs").symlink_to(REPO / "libs")
    shutil.copy(REPO / "rust-toolchain.toml", tree)
    run("cargo", "build", "--locked", "-q", "-p", "exo-kernel-signer", cwd=REPO)
    signer = REPO / "target/debug/kernel-signer"

    def keygen(name: str, pubkey_rs: Path) -> Path:
        seed = work / f"{name}.seed"
        run(signer, "keygen", "--seed", seed, "--pubkey-rs", pubkey_rs, stdout=subprocess.DEVNULL)
        return seed

    key = keygen("test", tree / "exo-boot/src/kernel_loader/signing_key.rs")
    other = keygen("other", work / "other_key.rs")
    run("cargo", "build", "--locked", "-q", "--release", "--target", "x86_64-unknown-uefi", cwd=tree / "exo-boot")
    shutil.copy(tree / "exo-boot/target/x86_64-unknown-uefi/release/exo-boot.efi", work / "unsigned.efi")

    data = kernel.read_bytes()
    for marker, size in ((b"EXOSIG01", 256), (b"EXOVER01", 16)):
        if data[-size:].startswith(marker):
            data = data[:-size]
    (work / "unsigned.elf").write_bytes(data)
    for name, seed, version in (("signed", key, 1), ("other-key", other, 1), ("newer", key, 2)):
        (work / f"{name}.elf").write_bytes(data)
        run(signer, "sign", work / f"{name}.elf", "--seed", seed, "--security-version", version, stdout=subprocess.DEVNULL)
    altered = bytearray((work / "signed.elf").read_bytes())
    altered[len(data) // 2] ^= 1
    (work / "tampered.elf").write_bytes(altered)

    run("cargo", "build", "--locked", "-q", "-p", "exofs-mkroot", cwd=REPO)
    for name in {case.root for case in CASES.values()}:
        root = work / f"root-{name}"
        shutil.copytree(rootfs, root)
        (root / "etc/exo/system.signed").unlink(missing_ok=True)
        policy, roots = (root / path for path in SETTINGS)
        policy.parent.mkdir(parents=True, exist_ok=True)
        policy.write_text("a policy")
        roots.unlink(missing_ok=True)
        if name != "unsigned":
            seed, version = other if name == "other-key" else key, 0 if name == "old" else 1
            run(signer, "seal-root", root, "--seed", seed, "--security-version", version, stdout=subprocess.DEVNULL)
        # What someone who can write on the disk does next.
        init, tty, audio = (root / f"sbin/exo-{server}-server" for server in ("init", "tty", "audio"))
        if name in ("init", "server"):
            victim = init if name == "init" else audio
            content = bytearray(victim.read_bytes())
            content[len(content) // 2] ^= 1
            victim.write_bytes(content)
        if name == "settings":
            policy.write_text("another policy")
            roots.parent.mkdir(parents=True, exist_ok=True)
            roots.write_text("certificates")
        if name == "swapped":
            a, b = init.read_bytes(), tty.read_bytes()
            init.write_bytes(b), tty.write_bytes(a)
        run(REPO / "target/debug/exofs-mkroot", "--image", work / f"{name}.img", "--size", "128M", "--root", root,
            stdout=subprocess.DEVNULL)


def text(path: Path) -> str:
    raw = path.read_bytes().decode("utf-8", "replace") if path.exists() else ""
    return re.sub(r"\x1b\[[0-9;=?]*[A-Za-z]", "", raw.replace("\0", ""))


def boot(name: str, work: Path, smp: int, timeout: float, out: Path | None, bus: str) -> bool:
    case = CASES[name]
    box = work / f"case-{name}"
    box.mkdir()
    efi = work / "unsigned.efi"
    if case.secure_boot and case.loader_signed:
        efi = box / "signed.efi"
        # The passphrase of this public test key is documented in the ovmf package.
        plain = box / "snakeoil.key"
        run("openssl", "rsa", "-in", SNAKEOIL_KEY, "-passin", "pass:snakeoil", "-out", plain, stderr=subprocess.DEVNULL)
        run("sbsign", "--key", plain, "--cert", SNAKEOIL_CERT, "--output", efi, work / "unsigned.efi",
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    # The firmware without Secure Boot forgets its variables here: it cannot write its flash.
    config = [arg for line in ("serial_debug=true", *case.config) for arg in ("--config", line)]
    run(sys.executable, REPO / "tools/make_uefi_image.py", "--efi", efi, "--kernel", work / f"{case.kernel}.elf",
        "--rootfs", work / f"{case.root}.img", "--out", box / "disk.img", *config, stdout=subprocess.DEVNULL)
    code, variables = ("secboot", ".snakeoil") if case.secure_boot else (None, "")
    shutil.copy(OVMF / f"OVMF_VARS_4M{variables}.fd", box / "vars.fd")
    if case.before:
        earlier = box / "earlier"
        run(sys.executable, REPO / "tools/make_uefi_image.py", "--efi", efi, "--kernel", work / f"{case.before}.elf",
            "--rootfs", work / "signed.img", "--out", box / "earlier.img", *config, stdout=subprocess.DEVNULL)
        first = machine(box, box / "earlier.img", earlier, code, smp, bus, timeout, ("Demarrage du noyau",))
        if out:
            out.mkdir(parents=True, exist_ok=True)
            (out / f"{name}-before.txt").write_text(first, "utf-8")
    seen = machine(box, box / "disk.img", box / "console", code, smp, case.bus or bus, timeout, case.expect, 0 if SHELL in case.expect else 10)
    missing = [want for want in case.expect if want not in seen] + [f"NOT {bad}" for bad in case.never if bad in seen]
    started = "stage ok" in seen
    ok = not missing and started == case.boots
    detail = f" missing: {missing}" if missing else ""
    print(f"{name:14} {'PASS' if ok else 'FAIL'}  kernel {'started' if started else 'not started'}{detail}", flush=True)
    if out:
        out.mkdir(parents=True, exist_ok=True)
        lines = [ln.rstrip() for ln in seen.replace("\r", "\n").splitlines()]
        (out / f"{name}.txt").write_text("\n".join(ln for ln in lines if ln) + "\n", "utf-8")
    shutil.rmtree(box)
    return ok


def machine(box: Path, disk: Path, console: Path, code: str | None, smp: int, bus: str, timeout: float,
            expect: tuple[str, ...], then: float = 0) -> str:
    """Starts a machine until everything expected is on its consoles, then `then` seconds more: a
    refusal must hold."""
    console.mkdir()
    serial, e9 = console / "serial.txt", console / "e9.txt"
    cmd = [
        "qemu-system-x86_64", "-machine", "q35,smm=on",
        # Exo-OS has no suspend; with S3 on, OVMF keeps memory for it where the kernel is linked.
        "-global", "ICH9-LPC.disable_s3=1",
        "-global", "driver=cfi.pflash01,property=secure,value=on",
        "-device", "intel-iommu,intremap=off,caching-mode=on",
        # Most PCs have more than 4 GiB: the firmware then has memory above, and may use it.
        "-smp", str(smp), "-m", "2G" if bus == "virtio" else "6G", "-display", "none", "-vga", "std", "-no-reboot",
        "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={OVMF}/OVMF_CODE_4M{'.' + code if code else ''}.fd",
        "-drive", f"if=pflash,format=raw,unit=1,file={box}/vars.fd",
        "-drive", f"if=none,id=disk0,format=raw,file={disk}",
        *(["-device", "qemu-xhci,id=usb"] if bus == "usb" else []),
        "-device", BUSES[bus].replace("exofs0", "disk0"),
        "-serial", f"file:{serial}", "-debugcon", f"file:{e9}", "-monitor", "none",
    ]
    with (console / "qemu.log").open("wb") as log:
        qemu = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)
    try:
        deadline = time.time() + timeout
        while time.time() < deadline and qemu.poll() is None:
            time.sleep(1)
            if all(want in text(serial) + text(e9) for want in expect):
                break
        time.sleep(then)
    finally:
        qemu.kill()
        qemu.wait()
    return text(serial) + "\n--- port 0xE9\n" + text(e9)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--case", action="append", choices=CASES, help="default: all")
    ap.add_argument("--kernel", type=Path, default=REPO / "target/x86_64-unknown-none/release/exo-os-kernel")
    ap.add_argument("--rootfs", type=Path, default=REPO / "target/rootfs-pure-staging", help="folder of the root filesystem")
    ap.add_argument("--smp", type=int, default=4)
    ap.add_argument("--bus", choices=("virtio", "nvme", "sata"), default="virtio", help="how the disk is plugged in")
    ap.add_argument("--jobs", type=int, default=2, help="virtual machines at the same time")
    ap.add_argument("--timeout", type=float, default=120, help="seconds per case")
    ap.add_argument("--out", type=Path, help="directory receiving the console of each case")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="exo-verified-boot-") as tmp:
        work = Path(tmp)
        prepare(work, args.kernel.resolve(), args.rootfs.resolve())
        with ThreadPoolExecutor(args.jobs) as pool:
            results = list(pool.map(
                lambda n: boot(n, work, args.smp, args.timeout, args.out, args.bus), args.case or CASES))
    print(f"{sum(results)}/{len(results)} PASS")
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
