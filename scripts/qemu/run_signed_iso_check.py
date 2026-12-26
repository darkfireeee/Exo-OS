#!/usr/bin/env python3
"""Checks what the GRUB ISO protects when its builder has the private key.

GRUB checks nothing. A kernel built with the public key of its builder then checks the disk itself:
programs, and the settings that say what programs may do.

Usage (after `make iso-signed-test`, that uses a throwaway key):

    python3 scripts/qemu/run_signed_iso_check.py [--iso target/verify/signed.iso] [--seed target/verify/throwaway.seed]
"""
from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from guest import REPO, GuestError, Machine

REFUSED = "DEMARRAGE REFUSE : PROGRAMMES DU SYSTEME"
BAD_SETTING = "settings: not the signed content, refused: "


def cargo(package: str) -> Path:
    subprocess.run(["cargo", "build", "--locked", "-q", "-p", package], cwd=REPO, check=True)
    return REPO / "target/debug"


def last_line(out: str) -> str:
    """What the command says: the console moves its cursor before."""
    return (out.strip().splitlines() or [""])[-1].strip()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "target/verify/signed.iso")
    ap.add_argument("--seed", type=Path, default=REPO / "target/verify/throwaway.seed")
    ap.add_argument("--rootfs", type=Path, default=REPO / "target/rootfs-pure-staging")
    args = ap.parse_args()
    signer, mkroot = cargo("exo-kernel-signer") / "kernel-signer", cargo("exofs-mkroot") / "exofs-mkroot"
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {detail[-400:]}'}", flush=True)

    with tempfile.TemporaryDirectory(prefix="exo-signed-") as tmp:
        work = Path(tmp)

        def disk(name: str, change=lambda root: None, seal: bool = True) -> Path:
            """A root volume with settings, signed, then changed by someone who can write on the disk."""
            root, image = work / f"{name}-root", work / f"{name}.img"
            shutil.copytree(args.rootfs, root)
            (root / "etc/exo/system.signed").unlink(missing_ok=True)
            for folder, text in (("exoshield", "promises=0x1\n"), ("exonet", "good\n"), ("exo-desktop", "light\n")):
                (root / "etc" / folder).mkdir(parents=True, exist_ok=True)
                (root / "etc" / folder / "test.conf").write_text(text)
            if seal:
                subprocess.run([signer, "seal-root", root, "--seed", args.seed, "--security-version", "1"], check=True,
                               stdout=subprocess.DEVNULL)
            change(root)
            subprocess.run([mkroot, "--image", image, "--size", "128M", "--root", root], check=True, stdout=subprocess.DEVNULL)
            return image

        def settings_changed(root: Path) -> None:
            (root / "etc/exoshield/test.conf").write_text("promises=0xffff\n")
            (root / "etc/exonet/added.conf").write_text("added\n")
            (root / "etc/exo-desktop/test.conf").write_text("dark\n")

        def server_changed(root: Path) -> None:
            server = root / "sbin/exo-audio-server"
            content = bytearray(server.read_bytes())
            content[len(content) // 2] ^= 1
            server.write_bytes(content)

        # Without a shell: the machine must refuse, and hold.
        for name, image, reason in (("not signed", disk("unsigned", seal=False), "absente du disque"),):
            with Machine(args.iso, image) as vm:
                ok = vm.wait(REFUSED.encode(), 120) and not vm.wait(b"init: start", 10)
                log = vm.log().decode("utf-8", "replace")
                check(f"disk {name}: nothing starts", ok and reason in log, log)
        try:
            with Machine(args.iso, disk("good")) as vm:
                vm.boot()
                log = vm.log().decode("utf-8", "replace")
                check("signed disk: starts, and says that it was checked", "programmes du systeme : verifies" in log, log)
                for path, text in (("exoshield/test.conf", "promises=0x1"), ("exonet/test.conf", "good"), ("exo-desktop/test.conf", "light")):
                    out = vm.run(f"cat /etc/{path}")
                    check(f"signed disk: /etc/{path} is read", last_line(out) == text, out)
                # `admin` answers "New password" or "Password of", whichever is asked.
                asked = []
                for _ in range(2):
                    start = len(vm.log())
                    out = vm.admin("settings id")
                    asked.append((vm.log()[start:].count(b"New password"), "uid=" in out))
                check("the administrator has one password, that nobody else chooses again", asked == [(1, True), (0, True)], str(asked))
            with Machine(args.iso, disk("settings", settings_changed)) as vm:
                vm.boot()
                for path in ("exoshield/test.conf", "exonet/added.conf"):
                    for asked in (f"/etc/{path}", f"/etc/exo-desktop/../{path}"):
                        out = vm.run(f"cat {asked}")
                        check(f"changed setting: {asked} is refused", "promises" not in out and "added" not in out.replace("added.conf", ""), out)
                    check(f"changed setting: {path} is in the log", f"{BAD_SETTING}/etc/{path}" in vm.log().decode("utf-8", "replace"))
                vm.run("ln -s /etc/exoshield/test.conf /tmp/link")
                out = vm.run("cat /tmp/link")
                check("changed setting: refused through a link", "promises" not in out, out)
                out = vm.run("cat /etc/exonet/test.conf")
                check("the other settings are still read", last_line(out) == "good", out)
                out = vm.run("cat /etc/exo-desktop/test.conf")
                check("a preference belongs to the user", last_line(out) == "dark", out)
            with Machine(args.iso, disk("server", server_changed)) as vm:
                vm.boot()
                log = vm.log().decode("utf-8", "replace")
                check("changed server: does not run, the rest does", "exec failed audio_server rc=-13" in log, log)
        except GuestError as err:
            check("the machine answers", False, str(err))
    print(f"signed-iso: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
