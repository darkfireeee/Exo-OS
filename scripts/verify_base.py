#!/usr/bin/env python3
"""Checks the whole system with one command: the common base of every session, human or AI.

    python3 scripts/verify_base.py                 # everything (about 40 minutes on 4 cores)
    python3 scripts/verify_base.py --only audits,host      # without QEMU (about 8 minutes)
    python3 scripts/verify_base.py --only network          # one check, by name
    python3 scripts/verify_base.py --list

Groups, in order: `audits` (invariants, ABI, documentation), `host` (unit tests), `wifi` (the station
against the real hostapd), `images` (the three system images), `qemu` (the running system). A check that ran no test fails: a moved
file or a wrong filter must not look like a success. Logs and REPORT.md go to target/verify/.

Needs Linux, the toolchain of rust-toolchain.toml, and for QEMU: qemu-system-x86, xorriso,
grub-pc-bin, mtools, ovmf, sbsigntool, openssl. With $BOCHS set to a Bochs 3 binary, the
system also runs in Bochs.
"""
from __future__ import annotations

import argparse
import importlib.util
import os
import re
import shutil
import signal
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from fnmatch import fnmatch
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "target/verify"
PURE, COMPAT, FAULT, SIGNED = (OUT / f"{name}.iso" for name in ("pure", "compat", "fault", "signed"))
PURE_KERNEL, PURE_DISK, PURE_ROOT = OUT / "pure-kernel", OUT / "pure-disk.img", OUT / "pure-root.img"
COMPAT_DISK = OUT / "compat-disk.img"
QEMU = "scripts/qemu"
PY = sys.executable
RELEASE_KERNEL = REPO / "target/x86_64-unknown-none/release/exo-os-kernel"

# ExoPhoenix fault injection on the unmodified image: (case, CPUs, seconds observed, ends well).
# `False`: the machine cannot go on and must stop by itself, saying why.
PHOENIX = [
    ("switch", 4, 3, True), ("switch-cut", 4, 3, True), ("switch-deaf", 4, 3, True), ("ud2", 1, 3, True), ("ud2", 4, 3, True), ("pf", 4, 3, True),
    ("panic", 4, 3, True), ("server", 4, 12, True), ("text", 4, 3, True), ("uptr", 4, 3, True),
    ("counters", 4, 2, True), ("heal", 4, 2, True), ("heal-cold", 4, 2, True),
    ("deadlock", 2, 16, True), ("loop", 1, 16, True),
    ("deadlock-lock", 4, 16, True), ("loop-lock", 4, 16, True), ("lock", 4, 3, True),
    ("irq", 4, 3, True), ("mirror", 4, 14, False),
]


@dataclass
class Check:
    name: str
    group: str
    command: list[str]
    cwd: str = "."
    env: dict[str, str] = field(default_factory=dict)
    timeout: int = 1800
    expect: str | None = None  # text that the output must contain
    copies: list[tuple[Path, Path]] = field(default_factory=list)  # done after a success
    alone: bool = False  # keeps four processors busy, and measures time


def can_make_sticks() -> bool:
    """`mkfs` is often outside of the path of a user."""
    path = f"{os.environ['PATH']}:/usr/sbin:/sbin"
    return all(shutil.which(tool, path=path) for tool in ("mkfs.fat", "mkfs.exfat", "mcopy"))


def can_make_a_link() -> bool:
    """The slow link of `run_link_check.py` needs a network card of its own."""
    return os.geteuid() == 0 and Path("/dev/net/tun").exists()


def linux_peer() -> Path | None:
    """The kernel that plays the other side of IPv6: see `linux_peer.py`."""
    path = Path(os.environ.get("EXO_LINUX_PEER", REPO / "target/linux-peer"))
    return path if any(path.glob("boot/vmlinuz-*")) else None


def can_play_the_air() -> bool:
    """`run_wifi_check.py` compiles hostapd, and encrypts as its card would."""
    return shutil.which("gcc") is not None and importlib.util.find_spec("cryptography") is not None


def cargo_test(name: str, *args: str, cwd: str = ".") -> Check:
    return Check(name, "host", ["cargo", "test", "--locked", "--no-fail-fast", *args], cwd,
                 {"EXOPHOENIX_BUILD_ROLE": "A"})


def checks() -> list[Check]:
    audits = [Check(p.stem, "audits", [PY, str(p.relative_to(REPO))]) for p in sorted((REPO / "tools").glob("check_*.py"))]
    audits.append(Check("audit_constants", "audits", [PY, "tools/audit_constants.py", "--fail-on-warn"]))
    if shutil.which("semgrep"):
        audits.append(Check("semgrep", "audits", ["semgrep", "--config", "tools/semgrep-rules/exoos.yaml", "--error",
                                                  "--metrics=off", "kernel/"]))
    host = [
        cargo_test("kernel", "--lib", "-Z", "panic-abort-tests", "--target", "x86_64-unknown-linux-gnu", cwd="kernel"),
        cargo_test("ring1-unit", "-p", "exo-ring1-unit"),
        cargo_test("syscall-abi", "-p", "exo-syscall-abi"),
        cargo_test("exo-shield", "-p", "exo-shield", "--lib"),
        cargo_test("network-server", "-p", "exo-network-server", "--lib", "--test", "*"),
        cargo_test("net-policy-server", "-p", "exo-net-policy-server", "--lib"),
        cargo_test("compositor", "-p", "exo-compositor"),
        cargo_test("virtio-blk", "-p", "exo-virtio-blk", "--lib"),
        cargo_test("ps2", "-p", "exo-ps2-input", "--lib"),
        cargo_test("realtek", "-p", "exo-realtek", "--lib"),
        cargo_test("usb", "-p", "exo-usb-server", "-p", "exo-usb-hid", "--lib"),
        cargo_test("tty", "-p", "exo-tty", "--lib"),
        cargo_test("mkroot", "-p", "exofs-mkroot"),
        cargo_test("kernel-signer", "-p", "exo-kernel-signer"),
        cargo_test("loader", cwd="loader"),
        cargo_test("libs", "--workspace", cwd="libs"),
        cargo_test("smoltcp", "--lib", cwd="libs/vendors/smoltcp"),
        cargo_test("coreutils", "--workspace", cwd="userspace"),
    ]

    if can_play_the_air():
        audits.append(Check("wifi", "wifi", [PY, "scripts/wifi/run_wifi_check.py"]))

    def image(name: str, copies: list[tuple[Path, Path]], *make: str) -> Check:
        return Check(name, "images", ["make", *make], copies=copies)

    images = [
        # First: the images below must not keep its signatures.
        image("image-signed", [], "iso-signed-test", "EXO_PROFILE=pure", f"SIGNED_ISO={SIGNED}"),
        image("image-pure", [(RELEASE_KERNEL, PURE_KERNEL), (REPO / "target/qemu/exofs-root.img", PURE_DISK),
                             (REPO / "target/iso/exofs-root.img", PURE_ROOT)],
              "iso-release", "rootfs-image", "EXO_PROFILE=pure", f"ISO_OUTPUT={PURE}"),
        image("image-compat", [(REPO / "target/qemu/exofs-root.img", COMPAT_DISK)],
              "iso-release", "rootfs-image", "EXO_PROFILE=compat", "COMPLIANCE_PROBE=1", "P3_PROBE=1",
              "KERNEL_EXTRA_FEATURES=qemu-compliance-exit", f"ISO_OUTPUT={COMPAT}"),
        image("image-fault", [(REPO / "target/qemu/exo-os-fault-test.iso", FAULT)], "iso-phoenix-fault-test"),
    ]

    def bench(name: str, script: str, *args: object, **kwargs) -> Check:
        return Check(name, "qemu", [PY, f"{QEMU}/{script}", *map(str, args)], **kwargs)

    qemu = [
        bench("compliance", "run_compliance_matrix.py", COMPAT_DISK, COMPAT),
        bench("pure-hygiene", "run_security_audit.py", "--s0-only", "--pure-kernel", PURE_KERNEL),
        bench("security-audit", "run_security_audit.py", "--skip-s0", "--smp", 4, "--disk", COMPAT_DISK, "--iso", COMPAT, alone=True),
        bench("shield", "run_ngav_check.py", "--iso", COMPAT, "--disk", COMPAT_DISK),
        bench("memory", "run_memory_check.py", "--iso", COMPAT, "--disk", COMPAT_DISK, alone=True),
        bench("ipc-speed", "run_ipc_speed_check.py", "--iso", COMPAT, "--disk", COMPAT_DISK),
        bench("load", "run_load_check.py", "--iso", COMPAT, "--disk", COMPAT_DISK, alone=True),
        bench("verified-boot", "run_verified_boot.py", "--jobs", 1, "--timeout", 200, "--kernel", PURE_KERNEL),
        bench("signed-iso", "run_signed_iso_check.py", "--iso", SIGNED, "--seed", OUT / "throwaway.seed"),
        bench("replace", "run_replace_check.py", "--iso", PURE, "--disk", PURE_ROOT, "--kernel", PURE_KERNEL,
              "--rootfs", "target/rootfs-pure-staging", "--runner", "target/exofs-rootfs/bin/exo-compliance-runner"),
        bench("versions", "run_versions_check.py", "--iso", COMPAT, "--disk", COMPAT_DISK, timeout=3600),
        bench("storage", "run_storage_check.py", "--iso", PURE, "--rootfs", "target/rootfs-pure-staging", "--jobs", 2),
        *(bench(f"storage-{bus}", "run_storage_check.py", "--iso", PURE, "--rootfs", "target/rootfs-pure-staging",
                "--jobs", 2, "--bus", bus, "--cuts", 6 if bus != "ide" else 0) for bus in ("nvme", "sata", "ide")),
        bench("verified-boot-nvme", "run_verified_boot.py", "--bus", "nvme", "--case", "sb-signed", "--timeout", 200,
              "--kernel", PURE_KERNEL),
        bench("network", "run_network_check.py", "--iso", PURE),
        *([bench("link", "run_link_check.py", "--iso", PURE)] if can_make_a_link() else []),
        *([bench("ipv6", "run_ipv6_check.py", "--iso", PURE, "--linux", linux_peer())] if linux_peer() else []),
        *([bench("time", "run_time_check.py", "--iso", PURE)] if shutil.which("chronyd") and shutil.which("faketime") else []),
        bench("kernel-place", "run_kernel_place_check.py", "--iso", PURE, "--root", PURE_ROOT, "--kernel", PURE_KERNEL),
        bench("shell", "run_shell_check.py", "--iso", PURE),
        bench("stop-and-journal", "run_journal_check.py", "--iso", PURE, "--root", PURE_ROOT),
        bench("user-session", "run_user_session_check.py", "--iso", PURE, "--root", PURE_ROOT),
        bench("given-files", "run_given_files_check.py", "--iso", PURE, "--root", PURE_ROOT, "--only", "work,script"),
        bench("given-for-ever", "run_given_files_check.py", "--iso", PURE, "--root", PURE_ROOT, "--only", "program,backup,always"),
        bench("usb-devices", "run_usb_check.py", "--iso", PURE, "--root", PURE_ROOT),
        *([bench("usb-sticks", "run_usb_stick_check.py", "--iso", PURE, "--root", PURE_ROOT, "--rootfs", "target/rootfs-pure-staging")] if can_make_sticks() else []),
        *([bench("bochs", "run_bochs_check.py", "--smp", 2, "--iso", PURE, "--rootfs", PURE_ROOT, "--attack", COMPAT, COMPAT_DISK)] if os.environ.get("BOCHS") else []),
        *(bench(f"phoenix-{suite}", "run_phoenix_qualification.py", "--suite", suite, "--skip-f0", "--iso", FAULT, "--disk", COMPAT_DISK)
          for suite in ("faults", "smp-cold", "gi05")),
        *(bench(f"phoenix-{case}-{smp}cpu", "run_phoenix_pure_injection.py", "--case", case, "--smp", smp, "--observe",
                seconds, "--iso", PURE, "--disk", PURE_DISK, "--kernel", PURE_KERNEL, timeout=600,
                expect="VERDICT: SURVIVED" if survives else "EXPECTED REPLACEMENT: explicit reason given, and a new kernel")
          for case, smp, seconds, survives in PHOENIX),
    ]
    return audits + host + images + qemu


def run(check: Check) -> tuple[bool, str, float]:
    """Runs a check. A crash of QEMU says nothing of Exo-OS: the check is run once more, and the report says so."""
    ok, detail, seconds = run_once(check)
    crash = re.search(r"QEMU itself crashed \(\w+\)", (OUT / f"{check.name}.log").read_text(errors="replace"))
    if ok or not crash:
        return ok, detail, seconds
    ok, detail, more = run_once(check)
    return ok, f"{detail} [second try: {crash[0]} during the first one]".strip(), seconds + more


def run_once(check: Check) -> tuple[bool, str, float]:
    start = time.time()
    log = OUT / f"{check.name}.log"
    with log.open("w") as out:
        # A group of its own: a virtual machine must not outlive the bench that started it.
        process = subprocess.Popen(check.command, cwd=REPO / check.cwd, env=os.environ | check.env, stdout=out,
                                   stderr=subprocess.STDOUT, start_new_session=True)
        try:
            code = process.wait(check.timeout)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            code = -1
    text = log.read_text(errors="replace")
    ok, detail = code == 0, "" if code >= 0 else f"no answer after {check.timeout} s"
    if check.expect:  # the bench reports what happened: this decides whether it is right
        ok = ok and check.expect in text
        detail = check.expect if ok else detail or f"expected {check.expect!r}"
    if check.group == "host":
        results = re.findall(r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored", text, re.M)
        passed, failed, ignored = (sum(int(r[i]) for r in results) for i in range(3))
        ok = ok and passed > 0
        detail = f"{passed} passed, {failed} failed" + (f", {ignored} ignored" if ignored else "")
        if not ok:  # the logs of the CI go away with its machine
            reasons = re.findall(r"^test .+ FAILED$|^thread .*panicked at .*\n.*|^error.*", text, re.M)
            detail += "".join(f"\n      {reason}" for reason in reasons[:8])
    elif not ok:
        print(f"---- end of {log.name}\n{text[-2500:]}\n----", flush=True)
    if ok:
        for src, dst in check.copies:
            shutil.copyfile(src, dst)
    return ok, detail, time.time() - start


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--only", default="", help="groups or names, separated by commas; `phoenix-*` takes them all")
    ap.add_argument("--jobs", type=int, default=2, help="QEMU benches at the same time")
    ap.add_argument("--list", action="store_true")
    args = ap.parse_args()
    wanted = set(filter(None, args.only.split(",")))
    known = checks()

    def takes(pattern: str, check: Check) -> bool:
        return fnmatch(check.name, pattern) or check.group == pattern

    if unknown := [pattern for pattern in wanted if not any(takes(pattern, c) for c in known)]:
        ap.error(f"unknown: {', '.join(sorted(unknown))} (see --list)")
    todo = [c for c in known if not wanted or any(takes(pattern, c) for pattern in wanted)]
    if args.list:
        for check in todo:
            print(f"{check.group:7} {check.name}")
        return 0
    OUT.mkdir(parents=True, exist_ok=True)
    results: dict[str, tuple[bool, str, float]] = {}

    def do(check: Check) -> None:
        ok, detail, seconds = results[check.name] = run(check)
        print(f"{'PASS' if ok else 'FAIL'}  {check.group:7} {check.name:28} {seconds:5.0f} s  {detail}"
              + ("" if ok else f"\n      see {(OUT / check.name).relative_to(REPO)}.log"), flush=True)

    # Builds share target/: one at a time. The benches only read the images.
    for check in todo:
        if check.group != "qemu":
            do(check)
    if any(not results[c.name][0] for c in todo if c.group == "images"):
        print("      an image is missing: QEMU benches not run")
    else:
        benches = [c for c in todo if c.group == "qemu"]
        for check in benches:
            if check.alone:
                do(check)
        with ThreadPoolExecutor(args.jobs) as pool:
            list(pool.map(do, [c for c in benches if not c.alone]))

    def git(*command: str) -> str:
        return subprocess.run(["git", *command], cwd=REPO, capture_output=True, text=True).stdout.strip()

    missing = [c.name for c in todo if c.name not in results]
    failed = [name for name, (ok, _, _) in results.items() if not ok] + missing
    dirty = " with uncommitted changes" if git("status", "--porcelain") else ""
    tests = sum(int(d.split()[0]) for c in todo if c.group == "host" for _, d, _ in [results[c.name]])
    lines = [f"# Base check of `{git('rev-parse', '--short', 'HEAD')}`{dirty}", "",
             f"{time.strftime('%Y-%m-%d %H:%M')} — {len(results) - len(failed) + len(missing)} of {len(todo)} checks pass"
             + (f", {tests} host tests" if tests else "") + (f". Failed: {', '.join(failed)}" if failed else "") + ".",
             "", "| Group | Check | Result | Seconds | Detail |", "|---|---|---|---|---|"]
    for check in todo:
        ok, detail, seconds = results.get(check.name, (False, "not run", 0))
        lines.append(f"| {check.group} | {check.name} | {'PASS' if ok else 'FAIL'} | {seconds:.0f} | {detail.splitlines()[0] if detail else ""} |")
    (OUT / "REPORT.md").write_text("\n".join(lines) + "\n")
    print(f"\n{lines[2]}\nReport: target/verify/REPORT.md")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
