#!/usr/bin/env python3
"""Checks the USB driver on a PC without PS/2: every key below comes from a USB keyboard.

Direct plug, hubs behind hubs, other devices around, a second kind of controller, plugging and
unplugging while typing, the death of the driver, and an ExoPhoenix switch.

Usage (needs qemu-system-x86):

    python3 scripts/qemu/run_usb_check.py [--iso exo-os.iso] [--root target/iso/exofs-root.img]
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

XHCI = ("-device", "qemu-xhci,id=usb")
KEYBOARD = ("-device", "usb-kbd,id=kbd,bus=usb.0,port=1")
MOUSE = ("-device", "usb-mouse,id=mouse,bus=usb.0,port=2")
HUBS = ("-device", "usb-hub,id=h1,bus=usb.0,port=1", "-device", "usb-hub,id=h2,bus=usb.0,port=1.3",
        "-device", "usb-kbd,id=kbd,bus=usb.0,port=1.3.2", "-device", "usb-mouse,id=mouse,bus=usb.0,port=1.1")
CROWD = ("-drive", "if=none,id=stick,format=raw,file={stick}", "-device", "usb-storage,bus=usb.0,port=3,drive=stick",
         "-device", "usb-tablet,bus=usb.0,port=4")


class Bench:
    def __init__(self, iso: Path, root: Path, work: Path) -> None:
        self.iso, self.root, self.work, self.failed = iso, root, work, 0

    def check(self, name: str, ok: bool, detail: object = "") -> None:
        self.failed += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name}{'' if ok else f': {str(detail)[-400:]}'}", flush=True)

    def machine(self, *devices: str) -> Machine:
        disk = self.work / "root.img"
        shutil.copyfile(self.root, disk)
        return Machine(self.iso, disk, ps2=False, extra=devices)

    def run(self, name: str, body) -> None:
        try:
            body()
        except GuestError as err:
            self.check(name, False, err)


def types(vm: Machine) -> bool:
    return "up " in vm.run("uptime")


def screen(vm: Machine, path: Path) -> list[bytes]:
    """Rows of the screen, without the bar at the top, where the clock is."""
    vm._qmp("screendump", {"filename": str(path)})
    time.sleep(0.5)
    data = path.read_bytes()
    width, height = map(int, re.match(rb"P6\s+(\d+)\s+(\d+)", data).groups())
    pixels = data[-width * height * 3:]
    return [pixels[y * width * 3:(y + 1) * width * 3] for y in range(60, height)]


def plug(vm: Machine, device: str, port: str) -> None:
    vm._qmp("device_add", {"driver": f"usb-{device}", "id": device, "bus": "usb.0", "port": port})


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iso", type=Path, default=REPO / "exo-os.iso")
    ap.add_argument("--only", default="", help="run the machines whose name contains this")
    ap.add_argument("--root", type=Path, default=REPO / "target/iso/exofs-root.img", help="root image")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="exo-usb-") as tmp:
        bench = Bench(args.iso, args.root, Path(tmp))
        stick = Path(tmp) / "stick.img"
        stick.write_bytes(bytes(8 << 20))

        def direct() -> None:
            with bench.machine(*XHCI, *KEYBOARD, *MOUSE) as vm:
                vm.boot()
                bench.check("keyboard plugged in directly", types(vm))
                bench.check("capitals and symbols", "Hi_There=1" in vm.run("echo Hi_There=1"))
                dump = Path(tmp) / "screen.ppm"
                still = screen(vm, dump) == screen(vm, dump)
                before = screen(vm, dump)
                for _ in range(10):
                    vm._qmp("input-send-event", {"events": [
                        {"type": "rel", "data": {"axis": axis, "value": 20}} for axis in ("x", "y")]})
                    time.sleep(0.05)
                time.sleep(1)
                bench.check("the mouse moves the pointer", still and screen(vm, dump) != before, f"still={still}")

                down = {"type": "key", "data": {"down": True, "key": {"type": "qcode", "data": "z"}}}
                vm._qmp("input-send-event", {"events": [down]})
                time.sleep(0.5)
                vm._qmp("device_del", {"id": "kbd"})
                time.sleep(1.5)
                vm._qmp("device_add", {"driver": "usb-kbd", "id": "kbd", "bus": "usb.0", "port": "3"})
                time.sleep(2)
                vm.type("\n")
                bench.check("unplugged with a key down, plugged elsewhere", types(vm))
                for turn in range(40):
                    vm._qmp("device_del", {"id": "mouse"})
                    time.sleep(0.15 if turn % 2 else 0.4)
                    vm._qmp("device_add", {"driver": "usb-mouse", "id": "mouse", "bus": "usb.0", "port": "2"})
                    time.sleep(0.05 if turn % 3 else 0.4)
                bench.check("still there after 40 bad contacts of another device", types(vm))

                pid = re.search(r"^(\d+)\s+usb_server", vm.run("ps"), re.M)
                killed = vm.start(f"kill {pid[1]}")
                vm.wait(b"usb_server: keyboard", 15, killed)
                time.sleep(1)
                bench.check("back after the death of the driver", types(vm))
                bench.check("ExoPhoenix switch", "switch completed" in (out := vm.run("exo phoenix switch")), out)
                bench.check("keyboard after the switch", types(vm))

        def hubs() -> None:
            with bench.machine(*XHCI, *HUBS, *(a.format(stick=stick) for a in CROWD)) as vm:
                vm.boot()
                bench.check("keyboard behind two hubs, among other devices", types(vm))
                vm._qmp("device_del", {"id": "h2"})
                time.sleep(2)
                vm._qmp("device_add", {"driver": "usb-kbd", "id": "kbd2", "bus": "usb.0", "port": "1.2"})
                time.sleep(2)
                bench.check("a whole hub unplugged, a new keyboard on the other", types(vm))
            bench.check("the USB stick was not written to", stick.read_bytes() == bytes(8 << 20))

        def other_controller() -> None:
            with bench.machine("-device", "nec-usb-xhci,id=usb", *KEYBOARD) as vm:
                vm.boot()
                bench.check("another controller (NEC)", types(vm))

        def late() -> None:
            with bench.machine(*XHCI) as vm:
                vm.boot()
                vm._qmp("device_add", {"driver": "usb-kbd", "id": "kbd", "bus": "usb.0", "port": "2"})
                time.sleep(2)
                bench.check("keyboard plugged in after the start", types(vm))

        for name, body in (("direct plug", direct), ("hubs", hubs), ("other controller", other_controller),
                           ("late plug", late)):
            if args.only in name:
                bench.run(name, body)
    print(f"usb: {'PASS' if not bench.failed else f'{bench.failed} FAILED'}")
    return 1 if bench.failed else 0


if __name__ == "__main__":
    sys.exit(main())
