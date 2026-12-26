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
  encrypted       encrypted disk, a wrong password, then the right one: boots to the shell
  enc-usb         the same on a USB stick
  enc-no-key      encrypted disk, nobody knows the password: the disk is left alone, nothing starts
  enc-changed     one bit of a server changed on the encrypted disk: it does not run
  enc-flag        the disk says that it is not encrypted any more: nothing starts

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
PASSWORD = "open sesame"
QUESTION = "Mot de passe du disque"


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
    # What the person answers each time that the password of the disk is asked. "esc": gives up.
    answers: tuple[str, ...] = ()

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
    "encrypted": Case("signed", ("Mot de passe faux", "Disque ouvert", SHELL, "programmes du systeme : verifies"), root="encrypted",
                      answers=("open sesam", PASSWORD), never=(PASSWORD,)),
    "enc-usb": Case("signed", ("Disque ouvert", SHELL, "root disk: memory"), root="encrypted", bus="usb", answers=(PASSWORD,)),
    "enc-no-key": Case("signed", ("Mot de passe faux", "the root disk is encrypted"), root="encrypted", answers=("guess", "esc"),
                       never=(INIT, SHELL)),
    "enc-changed": Case("signed", ("Disque ouvert", SHELL, "exec failed audio_server"), root="enc-changed", answers=(PASSWORD,),
                        never=("audio_server: service",)),
    "enc-flag": Case("signed", (REFUSED,), root="enc-flag", never=(INIT, SHELL, QUESTION)),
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
        image, password = work / f"{name}.img", work / "password"
        password.write_text(PASSWORD + "\n")
        run(REPO / "target/debug/exofs-mkroot", "--image", image, "--size", "128M", "--root", root,
            *(["--password-file", password] if name.startswith("enc") else []), stdout=subprocess.DEVNULL)
        if name == "enc-changed":
            # The same disk, not encrypted, tells where the server is.
            clear = work / "clear.img"
            run(REPO / "target/debug/exofs-mkroot", "--image", clear, "--size", "128M", "--root", root, stdout=subprocess.DEVNULL)
            where = clear.read_bytes().index(audio.read_bytes()[:4096])
            clear.unlink()
            with image.open("r+b") as disk:
                disk.seek(where + 2000)
                byte = disk.read(1)[0]
                disk.seek(where + 2000)
                disk.write(bytes([byte ^ 1]))
        if name == "enc-flag":
            clear_the_flag(image)


def clear_the_flag(image: Path) -> None:
    """The three superblocks say that the disk is not encrypted, with a right checksum: it has no key."""
    with image.open("r+b") as disk:
        size = disk.seek(0, 2)
        for at in (0, 12 << 10, size - 4096):
            disk.seek(at)
            block = bytearray(disk.read(512))
            block[8] &= ~4
            block[480:] = blake3(bytes(block[:480]))
            disk.seek(at)
            disk.write(block)


def blake3(data: bytes) -> bytes:
    """Of at most 1024 bytes: one chunk."""
    first = [0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19]
    mask, chain = 0xFFFFFFFF, first
    order = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8]
    blocks = [data[at:at + 64] for at in range(0, max(len(data), 1), 64)]
    for number, block in enumerate(blocks):
        flags = (number == 0) | (10 if number == len(blocks) - 1 else 0)
        words = [int.from_bytes(block.ljust(64, b"\0")[i:i + 4], "little") for i in range(0, 64, 4)]
        v = [*chain, *first[:4], 0, 0, len(block), flags]
        for _ in range(7):
            for i, (a, b, c, d) in enumerate(((0, 4, 8, 12), (1, 5, 9, 13), (2, 6, 10, 14), (3, 7, 11, 15),
                                              (0, 5, 10, 15), (1, 6, 11, 12), (2, 7, 8, 13), (3, 4, 9, 14))):
                for word, turn_d, turn_b in ((words[2 * i], 16, 12), (words[2 * i + 1], 8, 7)):
                    v[a] = (v[a] + v[b] + word) & mask
                    v[d] = ((v[d] ^ v[a]) >> turn_d | (v[d] ^ v[a]) << (32 - turn_d)) & mask
                    v[c] = (v[c] + v[d]) & mask
                    v[b] = ((v[b] ^ v[c]) >> turn_b | (v[b] ^ v[c]) << (32 - turn_b)) & mask
            words = [words[i] for i in order]
        chain = [v[i] ^ v[i + 8] for i in range(8)]
    return b"".join(word.to_bytes(4, "little") for word in chain)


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
    seen = machine(box, box / "disk.img", box / "console", code, smp, case.bus or bus, timeout, case.expect, 0 if SHELL in case.expect else 10,
                   case.answers)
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
            expect: tuple[str, ...], then: float = 0, answers: tuple[str, ...] = ()) -> str:
    """Starts a machine until everything expected is on its consoles, then `then` seconds more: a
    refusal must hold. `answers` are typed on its keyboard, each time that a password is asked."""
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
        "-serial", f"file:{serial}", "-debugcon", f"file:{e9}", "-monitor", "stdio",
    ]
    with (console / "qemu.log").open("wb") as log:
        qemu = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT)

    def press(answer: str) -> None:
        for key in ["esc"] if answer == "esc" else [*("spc" if letter == " " else letter for letter in answer), "ret"]:
            qemu.stdin.write(f"sendkey {key} 40\n".encode())
            qemu.stdin.flush()
            time.sleep(0.12)

    try:
        deadline, given = time.time() + timeout, 0
        while time.time() < deadline and qemu.poll() is None:
            time.sleep(1)
            if given < len(answers) and text(serial).count(QUESTION) > given:
                press(answers[given])
                given += 1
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
