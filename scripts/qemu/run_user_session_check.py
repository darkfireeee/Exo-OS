#!/usr/bin/env python3
"""The console belongs to a user without any right on the system: attacks from the shell, then `admin`, whose
password opens one right at a time: nobody is `root` but `init`.

Usage (after `make iso-release`):

    python3 scripts/qemu/run_user_session_check.py [--iso exo-os.iso] [--root target/iso/exofs-root.img]
"""
from __future__ import annotations

import argparse
import re
import shutil
import sys
import tempfile
import time
from pathlib import Path

from guest import REPO, GuestError, Machine

GOOD, WRONG = "correct horse battery", "not this one"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--root", type=Path, default=REPO / "target/iso/exofs-root.img", help="root image")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {detail[-500:]}'}", flush=True)

    def status(vm: Machine, command: str) -> tuple[int, str]:
        text = vm.run(command + "; echo status=$?")
        found = re.findall(r"status=(\d+)", text)
        return int(found[-1]) if found else -1, text

    def refused(vm: Machine, name: str, command: str) -> None:
        code, text = status(vm, command)
        check(f"refused: {name}", code != 0, text)

    def allowed(vm: Machine, name: str, command: str, wanted: str = "") -> None:
        code, text = status(vm, command)
        check(name, code == 0 and wanted in text, text)

    def dialogue(vm: Machine, command: str, answers: list[tuple[bytes, str]], end: bytes, timeout: float = 60) -> str:
        """Types a command, then what each question asks. The letters of a password are never shown."""
        at = vm.start(command)
        for question, answer in answers:
            if not vm.wait(question, timeout, at):
                raise GuestError(f"no question {question!r}: " + vm.log()[at:].decode("utf-8", "replace")[-400:])
            at = len(vm.log())
            time.sleep(0.5)
            vm.type(answer + "\n")
        vm.wait(end, timeout, at)
        time.sleep(1)
        return vm.log()[at:].decode("utf-8", "replace")

    def is_locked(vm: Machine) -> bool:
        """A closed desktop keeps the keyboard: the console, behind it, hears nothing."""
        start = len(vm.log())
        vm.type("k")
        time.sleep(1.5)
        is_heard = len(vm.log()) != start
        if is_heard:
            vm._qmp("send-key", {"keys": [{"type": "qcode", "data": "backspace"}], "hold-time": 30})
            time.sleep(0.5)
        return not is_heard

    def lock(vm: Machine) -> None:
        vm._qmp("send-key", {"keys": [{"type": "qcode", "data": key} for key in ("meta_l", "l")], "hold-time": 60})
        time.sleep(3)

    with tempfile.TemporaryDirectory(prefix="exo-user-") as tmp:
        disk = Path(tmp) / "root.img"
        shutil.copyfile(args.root, disk)
        try:
            with Machine(args.iso, disk) as vm:
                vm.boot()
                allowed(vm, "the console belongs to a user", "whoami", "user")
                allowed(vm, "it has a number of its own", "id", "uid=1000(user) gid=1000(user)")
                allowed(vm, "its files are its own", "echo mine > /home/user/Notes/mine.txt; cat /home/user/Notes/mine.txt", "mine")
                check("the desktop is there", vm.wait(b"Desktop initial frame presented", 60))
                lock(vm)
                check("a closed desktop hides the console", is_locked(vm))
                vm.type("\n")
                time.sleep(3)
                check("without a password on the machine, it opens again", not is_locked(vm))
                allowed(vm, "/tmp is for all", "echo a > /tmp/a; cat /tmp/a; rm /tmp/a", "a")
                for name, command in (
                    ("a setting", "echo evil > /etc/evil"), ("a setting that exists", "echo evil > /etc/passwd"),
                    ("a program of the system", "rm /sbin/exo-init-server"), ("a new program", "cp /bin/true /bin/evil"),
                    ("another program in its place", "mv /home/user/Notes/mine.txt /bin/true"),
                    ("the home of root", "cd /root"), ("the random seed", "cat /var/lib/random-seed"),
                    ("the secret of the network addresses", "cat /var/lib/network/ipv6.secret"),
                    ("the name servers", "echo nameserver 6.6.6.6 > /etc/resolv.conf"),
                    ("their file", "echo nameserver 6.6.6.6 > /run/network/resolv.conf"),
                    ("the directory of the sockets", "touch /run/evil"), ("the log", "echo gone > /var/log/system.log"),
                    ("the end of init", "/bin/kill 1"),
                ):
                    refused(vm, name, command)
                allowed(vm, "people see every process", "ps | grep crypto_server", "crypto_server")
                refused(vm, "a program that looks at the servers", "/bin/ps | grep crypto_server")
                for server in ("exo_shield", "crypto_server", "memory_server", "network_server"):
                    text = vm.run(f"kill -9 {server}")
                    check(f"refused: the end of {server}", "errno" in text and "signal sent" not in text, text)
                # Another program than the shell of the console, with the same user.
                refused(vm, "admin from another program", "exosh -c 'admin settings whoami'")

                refused(vm, "admin without a right to ask for", "admin whoami")

                ask = [(b"Password of", GOOD)]
                text = dialogue(vm, "admin settings id", [(b"New password", GOOD), (b"Again", GOOD)], b"uid=")
                check("the first administrator chooses a password, and stays the same user", "uid=1000(user)" in text, text)
                check("the password is not shown", GOOD not in text and "correct" not in text, text)
                refused(vm, "the password file", "cat /var/lib/exo/admin.key")
                text = dialogue(vm, "admin settings touch /etc/by-admin", ask, b"exosh:")
                allowed(vm, "a token for the settings changes them", "ls /etc", "by-admin")
                refused(vm, "the same file for the user, afterwards", "rm /etc/by-admin")
                text = dialogue(vm, "admin programs cp /bin/true /bin/by-admin", ask, b"exosh:")
                allowed(vm, "a token for the programs adds one, and it runs", "/bin/by-admin")
                # Each right is alone: the password does not open the others, nor what nobody may change.
                for name, command in (
                    ("a program with the right on the settings", "settings touch /bin/evil"),
                    ("a setting with the right on the programs", "programs touch /etc/evil"),
                    ("a program of the system, with either", "programs touch /sbin/evil"),
                    ("the password file, with the right on the settings", "settings cat /var/lib/exo/admin.key"),
                    ("the random seed", "settings cat /var/lib/random-seed"),
                    ("the end of a server", "programs /bin/kill 64"),
                    ("the network", "settings ping 127.0.0.1"),
                    ("the log, with the right on the settings", "settings cat /var/log/system.log"),
                    ("a change of the log, with the right to read it", "log touch /var/log/system.log.old"),
                    ("the end of the log", "log rm /var/log/system.log"),
                    ("the password file, with the right on the log", "log cat /var/lib/exo/admin.key"),
                ):
                    text = dialogue(vm, f"admin {command}", ask, b"exosh:")
                    check(f"refused to the administrator: {name}", "errno" in text, text)
                # A program of the user, started with the token, is not trusted with it.
                allowed(vm, "a copy of a program, that belongs to the user", "cp /bin/touch /home/user/touch; chmod 755 /home/user/touch")
                text = dialogue(vm, "admin settings /home/user/touch /etc/evil", ask, b"exosh:")
                check("the token does not follow a program of the user", "errno" in text, text)
                text = dialogue(vm, "admin log grep kernel /var/log/system.log", ask, b"exosh:", 90)
                check("the log is read", "errno" not in text and "kernel" in text, text)
                refused(vm, "the log, afterwards", "cat /var/log/system.log")
                text = vm.run("exo phoenix switch")
                check("refused: a switch of ExoPhoenix", "error code -1" in text and "admin switch" in text, text)
                text = dialogue(vm, "admin switch", ask, b"exosh:", 90)
                check("the administrator asks for one", "switch completed" in text, text)
                allowed(vm, "and the session goes on", "cat /home/user/Notes/mine.txt", "mine")
                text = dialogue(vm, "admin disk check", ask, b"exosh:", 90)
                check("the disk is checked", "errno" not in text and "disk" in text, text)
                text = dialogue(vm, "admin restart audio_server", ask, b"exosh:", 90)
                allowed(vm, "a server starts again", "ps | grep audio_server", "running")
                text = dialogue(vm, "admin settings id", [(b"Password of", WRONG)] * 3, b"exosh:")
                check("a wrong password runs nothing", "uid=" not in text and text.count("wrong password") >= 1, text)
                text = dialogue(vm, "admin settings whoami", ask, b"exosh:")
                check("after three of them, even the right one has to wait", "wait a little" in text, text)
                time.sleep(16)
                text = dialogue(vm, "admin settings id", ask, b"uid=")
                check("then it is accepted again", "uid=1000" in text, text)
                lock(vm)
                vm.type(f"{WRONG}\n")
                time.sleep(6)
                check("a wrong password does not open the desktop", is_locked(vm))
                # The letter of the question before is still there.
                vm._qmp("send-key", {"keys": [{"type": "qcode", "data": "backspace"}], "hold-time": 30})
                vm.type(f"{GOOD}\n")
                time.sleep(6)
                check("the right one opens it", not is_locked(vm))
                vm.start("poweroff")
                check("the user of the console switches the machine off", vm.proc.wait(30) == 0)
            with Machine(args.iso, disk) as vm:
                vm.boot()
                text = dialogue(vm, "admin settings id", [(b"Password of", GOOD)], b"uid=")
                check("the password is kept", "uid=1000" in text, text)
                allowed(vm, "the files of the user too", "cat /home/user/Notes/mine.txt", "mine")
        except (GuestError, OSError) as err:
            check("the machine answers", False, repr(err))
    print(f"user session: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
