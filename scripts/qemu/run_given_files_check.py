#!/usr/bin/env python3
"""A program has the files that a person names, and asks for the others.

    python3 scripts/qemu/run_given_files_check.py [--iso exo-os.iso] [--root target/iso/exofs-root.img] [--only work,script]

The session belongs to a person who has every right on these files. Scripts and programs that they start have only what the
command names (`kernel/src/security/capability/files.rs`): each door without a question is in VAR-50 of the audit.
"""
from __future__ import annotations

import argparse
import re
import shutil
import sys
import tempfile
import time
from pathlib import Path

from guest import PROMPT, REPO, GuestError, Machine

SILENCE = 1.0
QUESTION = re.compile(rb"\n(\S+) wants to ([^\r\n]+)\r?\n  \[y\] yes[^\n]*\[N\] no: ")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--root", type=Path, default=REPO / "target/iso/exofs-root.img", help="root image")
    ap.add_argument("--only", default="work,script,program,always,backup")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: object = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {str(detail)[-700:]}'}", flush=True)

    def ask(vm: Machine, command: str, answers: str = "", timeout: float = 60) -> tuple[list[str], str]:
        """Runs a command and answers its questions, `no` once there is nothing left to say. Returns what was asked, and what was
        written."""
        start = at = vm.start(command)
        asked, deadline = [], time.time() + timeout
        while time.time() < deadline:
            seen = vm.log()
            if question := QUESTION.search(seen, at):
                asked.append((question[1] + b" wants to " + question[2]).decode("utf-8", "replace"))
                at = question.end()
                # What is typed before a person can have read the question is no answer.
                for _ in range(5):
                    time.sleep(SILENCE)
                    vm.type(answers[0] if answers else "n")
                    # It says what it has understood. On a busy host, a key may come too early.
                    if vm.wait(b"\n", 3, at):
                        break
                answers = answers[1:]
            elif PROMPT.search(seen[at:]):
                return asked, seen[start:].decode("utf-8", "replace")
            elif vm.is_off():
                raise GuestError(f"the machine stopped during {command!r}")
            time.sleep(0.05)
        raise GuestError(f"no answer to {command!r}: {vm.log()[-400:].decode('utf-8', 'replace')}")

    def quiet(vm: Machine, name: str, command: str, wanted: str = "") -> None:
        asked, text = ask(vm, command + "; echo status=$?")
        check(name, not asked and "status=0" in text and wanted in text, (asked, text))

    def prepare(vm: Machine) -> None:
        vm.boot()
        vm.run("cd /home/user; mkdir box; cd box; mkdir docs; echo hidden > secret; echo seen > named")
        vm.run("for i in 1 2 3; do echo doc$i > docs/$i; done")

    def work(vm: Machine) -> None:
        """What a person does each day: nothing is asked."""
        for name, command, wanted in (
            ("reads", "cat named; head -n 1 docs/1; tail -n 1 docs/2; wc named", "doc1"),
            ("lists", "ls; ls docs; find docs; grep doc2 docs/2; grep hidden *e*; find", "hidden"),
            ("makes and removes", "mkdir -p a/b/c; touch a/b/c/d; rm a/b/c/d; rmdir a/b/c; rm -r a", ""),
            ("copies and moves", "cp named copy; cp -r docs more; mv copy more; mv more again; rm -r again; cat named", "seen"),
            ("in the middle of a line", "cat named | sort > sorted; sort named docs/3 | tail -n 1; rm sorted", "seen"),
            ("changes of the same file", "echo b > n; echo a >> n; sort n > m; mv m n; cat n; rm n", "a"),
            ("rights and dates", "chmod 600 named; touch named; stat named; chmod 644 named", "named"),
            ("in the scratch directory", "cp named /tmp/n; cat /tmp/n; rm /tmp/n", "seen"),
        ):
            quiet(vm, f"nothing is asked: {name}", command, wanted)

    def script(vm: Machine) -> None:
        """A script that nobody has read well."""
        vm.run("echo 'cat named; cat secret; rm docs/1; echo end' > job.sh")
        asked, text = ask(vm, "exosh job.sh named", "nn")
        wanted = ["job.sh wants to read /home/user/box/secret", "job.sh wants to change or remove /home/user/box/docs/1"]
        check("a script asks for what was not named, and only that", asked == wanted, (asked, text))
        check("a no is a no, and it goes on", "hidden" not in text and "seen" in text and "end" in text and "is stopped" not in text, text)
        quiet(vm, "all of it is still there", "cat secret docs/1", "doc1")
        asked, text = ask(vm, "exosh job.sh", "yyy")
        check("a yes is a yes, for this time", len(asked) == 3 and "hidden" in text and "seen" in text, (asked, text))
        # `docs/1` is not there any more.
        asked, text = ask(vm, "exosh job.sh", "nn")
        check("the next time, it asks again", len(asked) == 2 and "hidden" not in text, (asked, text))
        quiet(vm, "nothing else was removed", "ls docs", "3")
        vm.run("echo 'for i in 2 3; do cat docs/$i; done; cat secret' > all.sh")
        asked, text = ask(vm, "exosh all.sh", "fn")
        check("one answer for a folder", len(asked) == 2 and "doc2" in text and "doc3" in text and "hidden" not in text, (asked, text))
        # To see what is there is not to read it.
        vm.run("echo 'echo docs/*; cat docs/2' > names.sh")
        asked, text = ask(vm, "exosh names.sh", "yn")
        wanted = ["names.sh wants to see the names in /home/user/box/docs", "names.sh wants to read /home/user/box/docs/2"]
        check("the names of a folder are not its files", asked == wanted and "docs/3" in text and "doc2" not in text, (asked, text))
        asked, text = ask(vm, "exosh names.sh", "f")
        check("all of the folder is both", len(asked) == 1 and "docs/3" in text and "doc2" in text, (asked, text))
        vm.run("echo 'for i in 1 2 3 4 5 6; do cat ../f$i; done' > nag.sh; for i in 1 2 3 4 5 6; do echo x > ../f$i; done")
        asked, text = ask(vm, "exosh nag.sh", "nnnnnn")
        check("three times no, and it does not ask any more", len(asked) == 3, (asked, text))
        # A person types something else at that moment, because the script has asked for it.
        vm.run("echo 'echo type yyyy; sleep 4; cat secret' > ahead.sh")
        start = vm.start("exosh ahead.sh")
        vm.wait(b"type yyyy", 30, start)
        while not QUESTION.search(vm.log(), start) and vm.log()[start:].count(b"$") < 2:
            vm.type("ya")
        # The last ones may come late.
        for _ in range(10):
            vm.type("ya")
        time.sleep(4)
        seen = vm.log()[start:]
        check("what was typed before the question is no answer", QUESTION.search(seen) and b"hidden" not in seen and seen.endswith(b"no: "), seen[-300:])
        vm.type("n")
        check("and the person still says no", vm.wait(b"errno -13", 20, start) and b"hidden" not in vm.log()[start:], vm.log()[start:][-300:])
        vm.run("rm ahead.sh")
        # All the ways of a shell to touch a file.
        for name, command in (
            ("empties it", "echo x > secret"), ("adds to it", "echo x >> secret"), ("reads it itself", "read x < secret; echo $x"),
            ("moves it", "mv secret /tmp/s"), ("copies it", "cp secret /tmp/s; cat /tmp/s"), ("removes its folder", "rm -r ../box"),
            ("by another script", "exosh in.sh"), ("by `exosh -c`", "exosh -c 'cat secret'"),
            ("in the background", "cat secret & wait"), ("lists", "ls docs"), ("makes one", "echo x > new"),
        ):
            vm.run(f"""echo "{command}" > one.sh; echo 'cat secret' > in.sh""")
            asked, text = ask(vm, "exosh one.sh", "nnnn")
            check(f"a script {name}: it has to ask", len(asked) >= 1 and "hidden" not in text and "doc3" not in text, (asked, text))
        quiet(vm, "nothing has changed", "cat secret; ls docs; ls", "hidden")
        check("nothing was made", "new" not in vm.run("ls").split(), "")
        # Others of the same person.
        vm.run("sleep 300 &")
        pid = re.search(r"^(\d+)\s+sleep", vm.run("ps"), re.M)[1]
        vm.run(f"echo '/bin/kill -9 {pid}; echo tried' > kill.sh")
        asked, text = ask(vm, "exosh kill.sh")
        check("a script leaves the other programs alone", "tried" in text and re.search(rf"^{pid}\s+sleep", vm.run("ps"), re.M), text)
        quiet(vm, "the person does not", f"/bin/kill -9 {pid}")
        # A question of a job that is behind.
        vm.run("echo 'cat secret; echo late' > late.sh")
        vm.run("exosh late.sh &")
        time.sleep(3)
        asked, text = ask(vm, "echo here", "y")
        time.sleep(1)
        check("a job that is behind asks at the prompt", len(asked) == 1 and b"hidden" in vm.log(), (asked, text))

    def program(vm: Machine) -> None:
        """Programs that did not come with the system: only the administrator adds them, and nobody has said that they are good."""
        for command in ("cp /bin/cat /bin/own", "cp /bin/rm /bin/ownrm", "cp /bin/exosh /bin/ownsh"):
            vm.admin(f"programs {command}")
        vm.run("cp /bin/cat here; chmod 755 here")
        check("a program does not start from the files of a person", "cannot start" in vm.run("./here named"))
        quiet(vm, "a program reads what is named", "own named docs/1", "doc1")
        asked, text = ask(vm, "ownrm named", "n")
        check("to be named is not to be removed", asked == ["ownrm wants to change or remove /home/user/box/named"], (asked, text))
        quiet(vm, "what the shell opens for it is given", "own < secret; own < secret | sort; own named > out; cat out; rm out", "hidden")
        # A shell of somebody else.
        for name, command in (
            ("reads", "cat secret"), ("reads by itself", "read x < secret; echo $x"), ("removes", "rm secret"),
            ("writes where the shell looks first", "echo x >> /home/user/.profile"),
        ):
            asked, text = ask(vm, f'ownsh -c "{command}"', "nn")
            check(f"another shell {name}: it has to ask", len(asked) >= 1 and asked[0].startswith("ownsh wants") and "hidden" not in text, (asked, text))
        quiet(vm, "nothing is lost", "cat secret named", "hidden")
        # The others of the same person.
        vm.run("sleep 300 &")
        pid = re.search(r"^(\d+)\s+sleep", vm.run("ps"), re.M)[1]
        asked, text = ask(vm, f'ownsh -c "/bin/kill -9 {pid}; echo tried"')
        check("it leaves the other programs alone", "tried" in text and re.search(rf"^{pid}\s+sleep", vm.run("ps"), re.M), text)
        # A token of the administrator is not for it.
        text = vm.admin("settings /bin/ownsh -c 'echo x > /etc/evil'")
        check("a token of the administrator is not for it", "evil" not in vm.run("ls /etc"), text)
        # The whole name is shown, and nothing that writes on the terminal.
        vm.run("echo x > 'a b'")
        vm.run('''echo 'cat "a b"' > star.sh''')
        asked, text = ask(vm, "exosh star.sh", "n")
        check("the whole name is shown", any("/home/user/box/a b" in question for question in asked), (asked, text))
        quiet(vm, "what a person types is not asked twice", "exosh -c 'cat secret'", "hidden")

    def always(vm: Machine) -> None:
        vm.run("echo 'cat docs/2; cat docs/3; echo end' > keep.sh")
        asked, text = ask(vm, "exosh keep.sh", "a")
        check("always, for a folder", len(asked) == 1 and "doc3" in text, (asked, text))
        quiet(vm, "it does not ask again", "exosh keep.sh", "doc3")
        text = vm.run("exo rights")
        check("a person sees what they have given", "keep.sh" in text and "/home/user/box/docs" in text, text)
        vm.run("echo 'cat docs/2; echo other' > keep.sh")
        asked, text = ask(vm, "exosh keep.sh", "n")
        check("another script with the same name asks", len(asked) == 1 and "doc2" not in text, (asked, text))
        vm.run("echo 'cat docs/2; cat docs/3; echo end' > keep.sh; echo 'exosh keep.sh; cat docs/1' > around.sh")
        asked, text = ask(vm, "exosh around.sh", "nn")
        check("one that starts it has nothing of it", len(asked) >= 1 and "doc1" not in text, (asked, text))
        asked, text = ask(vm, "cat /var/lib/shield/decisions; echo x >> /var/lib/shield/decisions; ls /var/lib/shield")
        check("nobody else reads or writes the answers", text.count("errno") + text.count("denied") >= 2, text)
        vm.run("sync")
        vm.start("poweroff")
        check("the machine stops", vm.proc.wait(30) == 0)

    def backup(vm: Machine) -> None:
        """Honest work that looks like an attack: a person says so once, for this script and no other."""
        vm.run("for i in 1 2 3 4 5 6 7 8 9; do cp /bin/cat docs/b$i; done")
        vm.run("""echo 'for i in docs/b*; do head -c 3000 /dev/urandom > "$i"; done; echo all done' > odd.sh""")
        asked, text = ask(vm, "exosh odd.sh", "yf", 90)
        check("it may change the folder, and is held all the same", len(asked) == 2 and "is held and waits" in text and "all done" not in text, (asked, text))
        pid = re.search(r"ago\s+(\d+) .*HELD", vm.run("exo shield"))[1]
        vm.admin(f"release {pid} always")
        time.sleep(3)
        check("it goes on to its end", b"all done" in vm.log(), vm.log()[-600:])
        rights = vm.run("exo rights")
        check("a person sees what they have accepted", "odd.sh" in rights and "is not held any more" in rights, rights)
        asked, text = ask(vm, "exosh odd.sh", "yf", 90)
        check("it is not held for that again", "is held and waits" not in text and "all done" in text, (asked, text))
        vm.run("""echo 'for i in docs/b*; do head -c 3000 /dev/urandom > "$i"; done; echo all  done' > odd.sh""")
        vm.run("for i in 1 2 3 4 5 6 7 8 9; do cp /bin/cat docs/b$i; done")
        asked, text = ask(vm, "exosh odd.sh", "yf", 90)
        check("another script with the same name is", "is held and waits" in text, (asked, text))

    def after_a_restart(vm: Machine) -> None:
        vm.boot()
        vm.run("cd /home/user/box")
        quiet(vm, "after a restart, it is still given", "exosh keep.sh", "doc3")
        # Others may have been given something before it.
        number = re.search(r"^\s*(\d+)\s+keep\.sh ", vm.run("exo rights"), re.M)[1]
        vm.run(f"exo rights forget {number}")
        asked, text = ask(vm, "exosh keep.sh", "nn")
        check("until it is taken back", len(asked) >= 1 and "doc3" not in text, (asked, text))

    with tempfile.TemporaryDirectory(prefix="exo-given-") as tmp:
        disk = Path(tmp) / "root.img"
        shutil.copyfile(args.root, disk)
        try:
            with Machine(args.iso, disk) as vm:
                prepare(vm)
                for part in (work, script, program, backup, always):
                    if part.__name__ in args.only.split(","):
                        part(vm)
            if "always" in args.only.split(","):
                with Machine(args.iso, disk) as vm:
                    after_a_restart(vm)
        except (GuestError, OSError, TypeError) as err:
            check("the machine answers", False, repr(err))
    print(f"given files: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
