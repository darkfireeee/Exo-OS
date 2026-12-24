#!/usr/bin/env python3
"""Runs the same scripts with `sh` here and with `exosh` in Exo-OS: the output must be the same.

Then what only a real console shows: background tasks, Ctrl-C in an endless loop, a line that goes on, a
command that does not exist.

Usage (after `make iso-release`):

    python3 scripts/qemu/run_shell_check.py [--iso exo-os.iso] [--rootfs target/rootfs-pure-staging]
"""
from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from guest import REPO, GuestError, Machine

SCRIPTS = {
    "words": r"""
x="a  b"; y='*'; echo $x "$x" '$x' \$x ${x}c "$y"
echo "quote ' and" 'double " one' a\ b "tab	end" ''"" end
echo number $# first $1 second "$2" all $@
none=; echo [$none] ["$none"] [$never]
""",
    "files": r"""
cd /tmp; mkdir w; cd w
echo one > a.txt; echo two > b.txt; echo three > .hidden; echo four > 'c d.txt'; mkdir dir; echo five > dir/a.txt
echo *; echo *.txt; echo [ab].txt; echo ?.txt; echo no*thing; echo "*.txt"; echo d*/; echo */a.txt; echo .h*
for f in *.txt; do echo "<$f>"; cat "$f"; done
cat < a.txt; cat a.txt b.txt > all; cat all; echo more >> all; cat all | grep o | cat
rm a.txt b.txt 'c d.txt' .hidden all dir/a.txt; rmdir dir; cd ..; rmdir w
""",
    "conditions": r"""
if [ -f /etc ]; then echo file; elif [ -d /etc ]; then echo folder; else echo nothing; fi
if [ 3 -gt 12 ]; then echo wrong; else echo "3 < 12"; fi
[ abc = abc ] && echo same || echo different
[ -n "" ] || echo empty
false; echo $?; true; echo $?; false || true; echo $?; false && true; echo $?
{ echo in a block; false; }; echo $?
if false; then echo no; fi; echo $?
""",
    "loops": r"""
for i in 1 2 3 4 5; do
  if [ $i = 2 ]; then continue; fi
  if [ $i = 4 ]; then break; fi
  for j in a b; do echo $i$j; done
done
n=x
while [ "$n" != xxxx ]; do n=x$n; echo $n; done
until [ $n = done ]; do n=done; done; echo $n
for f in; do echo never; done
echo end
""",
    "pipes": r"""
echo b > /tmp/p; echo a >> /tmp/p
cat /tmp/p | cat | cat | grep a
for i in 1 2 3; do echo line $i; done | grep 2
if echo hidden | grep -q hidden; then echo found; fi
echo to the file 2>&1 > /tmp/p; cat /tmp/p
{ echo x; echo y; } | while read v; do echo "<$v>"; done
for i in 1 2 3; do cat /tmp/p; echo $i; done | cat
{ cat /tmp/p; cat /tmp/p; echo after; } | cat
echo z | { cat; cat /tmp/p; echo end; }
echo "a b  c d" | while read first rest; do echo "$first|$rest"; done
cat /tmp/none 2> /dev/null || echo missing
rm /tmp/p
""",
    "variables": r"""
export SHOWN=yes; hidden=no
sh -c 'echo $SHOWN [$hidden]'
A=1 B="2 3" sh -c 'echo $A $B'; echo [$A]
unset SHOWN; sh -c 'echo [$SHOWN]'
shift; echo $1 $#
sh -c 'exit 7'; echo $?
. /home/user/part; echo $from_part
""",
}
ARGUMENTS = "one 'two words' three"


def here(folder: Path, name: str) -> str:
    script = (folder / name).read_text().replace("/home/user/", f"{folder}/")
    done = subprocess.run(["sh", "-c", f"set -- {ARGUMENTS}\n{script}"], capture_output=True, text=True)
    return done.stdout


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--rootfs", type=Path, default=REPO / "target/rootfs-pure-staging")
    args = ap.parse_args()
    failed = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}" + ("" if ok else f"\n{detail[-1500:]}"), flush=True)

    with tempfile.TemporaryDirectory(prefix="exo-shell-check-") as tmp:
        root, disk = Path(tmp) / "root", Path(tmp) / "root.img"
        shutil.copytree(args.rootfs, root)
        home = root / "home/user"
        home.mkdir(parents=True, exist_ok=True)
        for name, text in SCRIPTS.items():
            (home / name).write_text(text)
        (home / "part").write_text("from_part='read in place'\n")
        subprocess.run(["cargo", "run", "--locked", "-q", "-p", "exofs-mkroot", "--", "--image", disk, "--size", "128M",
                        "--root", root], cwd=REPO, check=True, stdout=subprocess.DEVNULL)
        try:
            with Machine(args.iso, disk) as vm:
                vm.boot()
                for name in SCRIPTS:
                    out = vm.run(f"exosh /home/user/{name} {ARGUMENTS}", 60)
                    out = re.sub(r"[\x00-\x08\x0e-\x1f]", "", out)  # the cursor of the console
                    got = [line.rstrip() for line in out.strip().splitlines() if not line.startswith(("exosh:", "netpolicy:"))]
                    wanted = [line.rstrip() for line in here(home, name).strip().splitlines()]
                    check(f"script '{name}' as in sh", got == wanted, f"--- wanted\n{chr(10).join(wanted)}\n--- got\n{out}")

                out = vm.run("nosuchcommand")
                check("unknown command", "not found" in out, out)
                out = vm.run("echo a > /tmp/b ; nosuchcommand || echo $? > /tmp/b ; cat /tmp/b")
                check("status 127", "127" in out, out)
                vm.run("while true; do sleep 1; echo turn >> /tmp/turns; done &")
                time.sleep(4)
                out = vm.run("wc /tmp/turns")
                check("a loop in the background goes on", (found := re.search(r"(\d+) \d+ \d+", out)) and int(found[1]) >= 2, out)
                check("and it can be stopped", "while" not in vm.run("kill %1; sleep 1; jobs"), vm.log()[-300:].decode("utf-8", "replace"))
                out = vm.run("sleep 3 &")
                check("a background task", re.search(r"\[1\] \d+", out) is not None, out)
                check("the shell goes on meanwhile", "sleep 3" in (out := vm.run("jobs")), out)
                mark = len(vm.log())
                for _ in range(20):  # told before the next prompt
                    vm.run("true")
                    if b"done: sleep 3" in vm.log()[mark:]:
                        break
                    time.sleep(1)
                check("its end is told", b"done: sleep 3" in vm.log()[mark:], vm.log()[mark:].decode("utf-8", "replace"))
                mark = vm.start("while true; do true; done")
                time.sleep(1.5)
                vm._qmp("send-key", {"keys": [{"type": "qcode", "data": "ctrl"}, {"type": "qcode", "data": "c"}]})
                check("Ctrl-C ends an endless loop", vm.wait(b"exosh:/$", 10, mark + 5), vm.log()[mark:].decode("utf-8", "replace"))
                out = vm.run("echo $?")
                check("and the shell is well", "130" in out or "0" in out, out)
                vm.start("for i in x y; do")
                time.sleep(0.5)
                vm.start("echo <$i>x")
                time.sleep(0.5)
                out = vm.run("done")
                check("a line that goes on", "syntax" not in out, out)
                out = vm.run("echo $(date)")
                check("what is not known is refused", "not supported" in out, out)
        except GuestError as err:
            check("the machine answers", False, str(err))
    print(f"shell: {'PASS' if not failed else f'{failed} FAILED'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
