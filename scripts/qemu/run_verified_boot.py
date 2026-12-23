#!/usr/bin/env python3
"""Checks the boot chain in QEMU: firmware -> exo-boot -> kernel.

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


@dataclass(frozen=True)
class Case:
    kernel: str
    expect: tuple[str, ...]
    config: tuple[str, ...] = ()
    secure_boot: bool = False
    loader_signed: bool = True

    @property
    def boots(self) -> bool:
        return SHELL in self.expect


CASES = {
    "signed": Case("signed", (SHELL, "noyau verifie par exo-boot, mais Secure Boot UEFI inactif")),
    "tampered": Case("tampered", ("image kernel ALTEREE",)),
    "other-key": Case("other-key", ("image kernel ALTEREE",)),
    "unsigned": Case("unsigned", ("kernel NON signe alors qu'une signature est requise",)),
    "unsigned-dev": Case("unsigned", (SHELL, "noyau NON verifie par le chargeur de demarrage"), (DEV,)),
    "sb-signed": Case("signed", (SHELL, "[SECURITE] chaine de demarrage verifiee"), secure_boot=True),
    "sb-unsigned": Case("unsigned", ("kernel NON signe alors qu'une signature est requise",), (DEV,), True),
    "sb-loader": Case("signed", ("Access Denied",), secure_boot=True, loader_signed=False),
}


def run(*cmd: object, **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run([str(c) for c in cmd], check=True, **kwargs)


def prepare(work: Path, kernel: Path) -> None:
    """Builds exo-boot with a throwaway key, and the kernel variants."""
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

    footer = 256
    data = kernel.read_bytes()
    if data[-footer:].startswith(b"EXOSIG01"):
        data = data[:-footer]
    (work / "unsigned.elf").write_bytes(data)
    for name, seed in (("signed", key), ("other-key", other)):
        (work / f"{name}.elf").write_bytes(data)
        run(signer, "sign", work / f"{name}.elf", "--seed", seed, stdout=subprocess.DEVNULL)
    altered = bytearray((work / "signed.elf").read_bytes())
    altered[len(data) // 2] ^= 1
    (work / "tampered.elf").write_bytes(altered)


def text(path: Path) -> str:
    raw = path.read_bytes().decode("utf-8", "replace") if path.exists() else ""
    return re.sub(r"\x1b\[[0-9;=?]*[A-Za-z]", "", raw.replace("\0", ""))


def boot(name: str, work: Path, rootfs: Path, smp: int, timeout: float, out: Path | None, bus: str) -> bool:
    case = CASES[name]
    box = work / name
    box.mkdir()
    efi = work / "unsigned.efi"
    if case.secure_boot and case.loader_signed:
        efi = box / "signed.efi"
        # The passphrase of this public test key is documented in the ovmf package.
        plain = box / "snakeoil.key"
        run("openssl", "rsa", "-in", SNAKEOIL_KEY, "-passin", "pass:snakeoil", "-out", plain, stderr=subprocess.DEVNULL)
        run("sbsign", "--key", plain, "--cert", SNAKEOIL_CERT, "--output", efi, work / "unsigned.efi",
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    config = [arg for line in ("serial_debug=true", *case.config) for arg in ("--config", line)]
    run(sys.executable, REPO / "tools/make_uefi_image.py", "--efi", efi, "--kernel", work / f"{case.kernel}.elf",
        "--rootfs", rootfs, "--out", box / "disk.img", *config, stdout=subprocess.DEVNULL)
    code, variables = ("secboot", ".snakeoil") if case.secure_boot else (None, "")
    shutil.copy(OVMF / f"OVMF_VARS_4M{variables}.fd", box / "vars.fd")
    serial, e9 = box / "serial.txt", box / "e9.txt"
    cmd = [
        "qemu-system-x86_64", "-machine", "q35,smm=on",
        # Exo-OS has no suspend; with S3 on, OVMF keeps memory for it where the kernel is linked.
        "-global", "ICH9-LPC.disable_s3=1",
        "-global", "driver=cfi.pflash01,property=secure,value=on",
        "-device", "intel-iommu,intremap=off,caching-mode=on",
        "-smp", str(smp), "-m", "2G", "-display", "none", "-vga", "std", "-no-reboot",
        "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={OVMF}/OVMF_CODE_4M{'.' + code if code else ''}.fd",
        "-drive", f"if=pflash,format=raw,unit=1,file={box}/vars.fd",
        "-drive", f"if=none,id=disk0,format=raw,file={box}/disk.img",
        "-device", BUSES[bus].replace("exofs0", "disk0"),
        "-serial", f"file:{serial}", "-debugcon", f"file:{e9}", "-monitor", "none",
    ]
    with (box / "qemu.log").open("wb") as log:
        qemu = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)
    try:
        deadline = time.time() + timeout
        seen = ""
        while time.time() < deadline and qemu.poll() is None:
            time.sleep(1)
            seen = text(serial) + text(e9)
            if all(want in seen for want in case.expect):
                break
        # A refusal must hold: leave the kernel a chance to start anyway.
        if not case.boots:
            time.sleep(10)
    finally:
        qemu.kill()
        qemu.wait()
    seen = text(serial) + text(e9)
    missing = [want for want in case.expect if want not in seen]
    started = "stage ok" in text(e9)
    ok = not missing and started == case.boots
    detail = f" missing: {missing}" if missing else ""
    print(f"{name:13} {'PASS' if ok else 'FAIL'}  kernel {'started' if started else 'not started'}{detail}", flush=True)
    if out:
        out.mkdir(parents=True, exist_ok=True)
        lines = [ln.rstrip() for ln in (text(serial) + "\n--- port 0xE9\n" + text(e9)).replace("\r", "\n").splitlines()]
        (out / f"{name}.txt").write_text("\n".join(ln for ln in lines if ln) + "\n", "utf-8")
    shutil.rmtree(box)
    return ok


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--case", action="append", choices=CASES, help="default: all")
    ap.add_argument("--kernel", type=Path, default=REPO / "target/x86_64-unknown-none/release/exo-os-kernel")
    ap.add_argument("--rootfs", type=Path, default=REPO / "target/iso/exofs-root.img")
    ap.add_argument("--smp", type=int, default=4)
    ap.add_argument("--bus", choices=("virtio", "nvme", "sata"), default="virtio", help="how the disk is plugged in")
    ap.add_argument("--jobs", type=int, default=2, help="virtual machines at the same time")
    ap.add_argument("--timeout", type=float, default=120, help="seconds per case")
    ap.add_argument("--out", type=Path, help="directory receiving the console of each case")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="exo-verified-boot-") as tmp:
        work = Path(tmp)
        prepare(work, args.kernel.resolve())
        with ThreadPoolExecutor(args.jobs) as pool:
            results = list(pool.map(
                lambda n: boot(n, work, args.rootfs.resolve(), args.smp, args.timeout, args.out, args.bus), args.case or CASES))
    print(f"{sum(results)}/{len(results)} PASS")
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
