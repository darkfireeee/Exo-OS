# Building and Running Exo-OS

This guide covers building the Exo-OS kernel, root filesystem, and bootable ISO, launching QEMU, and running the repository's verification targets. All commands run in **Linux or WSL2** (never native Windows `cargo`).

> From Windows PowerShell, wrap commands with:
> `wsl -e bash -lc "cd /mnt/c/Users/xavie/Desktop/Exo-OS && <command>"`

---

## Prerequisites

```bash
sudo apt update
sudo apt install -y build-essential qemu-system-x86 xorriso grub-pc-bin grub-common mtools llvm rsync
rustup toolchain install nightly
rustup component add rust-src rustfmt clippy llvm-tools-preview --toolchain nightly
```

`llvm-strip` (or GNU `strip` ≥ 2.41 with `--strip-section-headers`) is required to strip section headers from `std`-linked userspace binaries so they fit cleanly in the ExoFS image.

---

## Build Pipeline Overview

Running `make iso` executes `build` and `rootfs-image`, then assembles `exo-os.iso` with `grub-mkrescue`:

```text
make iso
├── build
│   ├── 1/2  ExoPhoenix Kernel A (release, EXOPHOENIX_BUILD_ROLE=A) → target/exophoenix/kernel-a-debug.elf
│   ├── 2/2  Kernel B (debug, embeds Kernel A via KERNEL_A_IMAGE_PATH) → target/x86_64-unknown-none/debug/exo-os-kernel
│   └──      Optional Ed25519 signing (_sign_kernel via exo-kernel-signer if .secrets/kernel_signing.seed exists)
├── rootfs-image (runs build-rootfs-binaries first)
│   ├──      Logical Stratum 1 (DPL 3) #![no_std] servers (x86_64-exo-userspace.json) → target/exofs-rootfs/sbin/
│   ├──      exo-compositor + exosh + coreutils (x86_64-unknown-exo.json, Rust std) → target/exofs-rootfs/{sbin,bin}/
│   ├──      Optional compat assets (exo-loader → /lib/ld-exo.so, musl-exo) when EXO_PROFILE=compat
│   └──      exofs-mkroot → target/qemu/exofs-root.img (512M default)
└── _make_iso
    ├──      Copies & strips kernel ELF into iso_build/boot/exo-os-kernel (unstripped copy kept in target/ for GDB)
    ├──      Copies bootloader/grub.cfg → iso_build/boot/grub/grub.cfg
    ├──      exofs-mkroot → target/iso/exofs-root.img (64M default) → iso_build/boot/exofs-root.img
    └──      grub-mkrescue --compress=xz → exo-os.iso
```

> **Note on older docs:** `docs/archive/kernel/BOOT_PAYLOADS_QEMU_RUNBOOK.md` still describes an older v0.1.0 pipeline (`build-boot-payloads`, `target/boot-payloads-stripped`, `EXO_BOOT_PAYLOAD_DIR`). The current `Makefile` uses `build-rootfs-binaries`, `rootfs-image`, and `exofs-mkroot`.

### Security Profiles (`EXO_PROFILE`)

| Profile | Default | Kernel Feature Flags | Userspace Extras |
| :--- | :---: | :--- | :--- |
| `pure` | Yes | `strict_exec_signatures` | Strips `libc.a`, `libc.so`, `crt*.o`, `ld-exo.so`, and P3 probes from staging |
| `compat` | No | *(none)* | Builds `exo-loader` (`/lib/ld-exo.so`), `/etc/exoshield/compat_default.policy`, and `musl-exo` |

Pass `EXO_PROFILE=compat` on the command line (e.g. `EXO_PROFILE=compat make iso`) to build the compatibility profile.

### Optional Kernel Signing

If `.secrets/kernel_signing.seed` is missing, `_sign_kernel` emits a warning and leaves the kernel unsigned (permissive dev mode). To generate a keypair and manage signatures:

```bash
make keygen-kernel   # Generates keypair (private seed stored in gitignored .secrets/)
make sign-kernel     # Signs target/x86_64-unknown-none/debug/exo-os-kernel (EXOSIG01 footer)
make verify-kernel   # Verifies signature (exits non-zero if not verified)
```

---

## Core `Makefile` Targets

### Building

| Target | Description |
| :--- | :--- |
| `make build` | Build Kernel A (release) + Kernel B (debug) and sign if key exists |
| `make release` | Build Kernel A (release) + Kernel B (release) and sign if key exists |
| `make build-rootfs-binaries` | Compile logical Stratum 1 (DPL 3) servers, `exo-compositor`, `exosh`, and `coreutils` into `target/exofs-rootfs/` |
| `make build-musl-exo` | Build the `musl-exo` C sysroot (`libc.a` + `crt1`/`Scrt1`/`rcrt1`) |
| `make rootfs-image` | Build rootfs binaries and pack `target/qemu/exofs-root.img` (`512M`) |
| `make iso` | Build debug `exo-os.iso` (`build` + `rootfs-image` + GRUB 2) |
| `make iso-release` | Build release `exo-os.iso` |
| `make iso-phoenix-resurrection` | Debug ISO with `EXOPHOENIX_RESCUE_TEST=1` and `qemu-compliance-exit` (`exo-os-phoenix.iso`) |
| `make iso-release-phoenix-resurrection` | Release variant (`exo-os-phoenix-release.iso`) |
| `make iso-phoenix-fault-test` | Release ISO with `EXO_PROFILE=compat`, probes, `qemu-compliance-exit`, and `phoenix-fault-injection` |
| `make sbom` | Generate deterministic CycloneDX 1.5 SBOM + `SHA256SUMS` in `target/sbom/` |
| `make clean` | Run `cargo clean` in `kernel/` and remove `iso_build/`, `exo-os.iso`, and QEMU log files |
| `make info` | Print target, kernel binary sizes, GRUB version, and QEMU version |

> **Quirk:** The `Makefile`'s `help` target still prints stale entries (`make bootimage`, `make test-ps`, `make warnings`) that do not exist as targets. Use the tables in this guide or inspect `Makefile` directly.

### Running in QEMU

| Target | Description |
| :--- | :--- |
| `make qemu` (`make run`) | Canonical graphical launch (VirtIO-GPU `1920x1080`, GTK window, persistent ExoFS disk, VirtIO-net + e1000, Intel HDA audio, xHCI USB disk) |
| `make qemu-release` | Same as `make qemu`, built from `iso-release` |
| `make qemu-nographic` | Headless launch with serial/monitor multiplexed on stdio (`Ctrl+A` then `X` to quit) |
| `make qemu-headless-safe` | Headless launch with dedicated log files (`/tmp/exoos-serial.log`, `/tmp/exoos-qemu-int.log`, `/tmp/exoos-e9.log`), `-no-reboot -no-shutdown`, and `-d int,cpu_reset` |
| `make qemu-e1000` / `make qemu-virtio-net` | Compatibility aliases to `make qemu` |
| `make qemu-nographic-virtio-net` | Alias to `make qemu-nographic` |
| `make qemu-headless-safe-virtio-net` | Alias to `make qemu-headless-safe` |

`make qemu` automatically detects:
- **KVM**: Uses `-machine q35,accel=kvm,kernel-irqchip=split -cpu host -smp 2` when `/dev/kvm` is readable and writable; falls back to `-machine q35` (TCG) otherwise. Override with `QEMU_MACHINE_FLAGS="-machine q35"`.
- **WSLg display**: Exports `DISPLAY=:0` if `/tmp/.X11-unix/X0` exists, and sets `GDK_BACKEND=x11` under `/mnt/wslg/` to avoid GTK3 Wayland freezes.
- **Audio**: Uses PulseAudio via `/mnt/wslg/PulseServer` if present; otherwise `none`.
- **Memory & devices**: `-m 4G`, `-boot d`, `virtio-vga` (`1920x1080`), legacy `virtio-blk-pci` (`disable-modern=on,disable-legacy=off,indirect_desc=off,event_idx=off,queue-size=16`) backed by `target/qemu/exofs-root.img`, `virtio-net-pci-non-transitional` + `e1000`, `intel-hda` + `hda-duplex`, and `qemu-xhci` + `usb-storage` (`target/qemu/usb.img`, 32 MiB FAT).

### Launching Without Rebuilding

When `exo-os.iso`, `target/qemu/exofs-root.img`, and `target/qemu/usb.img` already exist, you can invoke QEMU directly matching the current `Makefile` flags:

```bash
qemu-system-x86_64 \
  -machine q35 -m 4G -boot d \
  -device virtio-vga,xres=1920,yres=1080 \
  -serial stdio \
  -debugcon file:/tmp/e9k.txt \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -qmp unix:/tmp/qmp-sock,server,nowait \
  -drive if=none,file=target/qemu/exofs-root.img,format=raw,id=exofs0,cache=writeback \
  -device virtio-blk-pci,drive=exofs0,disable-modern=on,disable-legacy=off,indirect_desc=off,event_idx=off,queue-size=16 \
  -cdrom exo-os.iso
```

> Keep QMP Unix sockets in `/tmp` — WSL does not support Unix sockets under `/mnt/c`.

---

## Testing & Verification Targets

| Target | What It Runs |
| :--- | :--- |
| `make check` | `cargo clippy --locked` on `kernel/` for `x86_64-unknown-none` (`EXOPHOENIX_BUILD_ROLE=A`) |
| `make fmt` | `cargo fmt` inside `kernel/` |
| `make test` | `audit_constants.py --fail-on-warn`, `check_service_order.py`, `check_phoenix_strata.py`, then kernel host unit tests (`cargo test --locked --lib -Z panic-abort-tests --target x86_64-unknown-linux-gnu`) |
| `make test-exofs` | Filtered kernel host tests for `fs::exofs::` |
| `make test-drivers` | Host tests for `drivers/input/ps2`, `drivers/tty`, `drivers/display/vga`, and `drivers/storage/virtio_blk` *(does **not** run `exo-nvme` or `exo-ahci`; run those manually with `cargo test --manifest-path`)* |
| `make test-loader` | Host tests for `loader/Cargo.toml` |
| `make test-userspace` | Workspace tests inside `userspace/` |
| `make qemu-shell-smoke` | Automated QMP shell smoke test (`scripts/qemu/shell_smoke_qmp.sh`) |
| `make qemu-compliance` | Compliance matrix (`T0`→`T6`) on `compat` profile with `COMPLIANCE_PROBE=1 P3_PROBE=1` |
| `make qemu-security-audit` | Adversarial security audit (`S0` pure kernel check + `S1`..`S6` / `VAR-01`..`VAR-18` live QEMU) |
| `make qemu-phoenix-bench` | ExoPhoenix 3-Strata benchmark (`scripts/qemu/run_phoenix_bench.py --release`) |
| `make qemu-phoenix-faults` | Fault-injection qualification Sprint A (`F0` + `F1`) |
| `make qemu-phoenix-smp-cold` | Qualification Sprint B (`F2` SMP + `F3` cold respawn) |
| `make qemu-phoenix-gi05` | Qualification Sprint C (`F4`..`F9`) |
| `make qemu-phoenix-kvm` | Full `F0`..`F9` qualification under KVM + Intel VT-d (`-smp 4`, `--release`) |

For fast iteration on a single crate without rebuilding the full kernel (3–4 min), use `cargo check -p <crate>`.

---

## Logs and Debugging

| Log / Artifact | Purpose |
| :--- | :--- |
| `/tmp/e9k.txt` | Port `0xE9` debugcon output (boot stages, logical Stratum 1 services, shell) |
| `/tmp/qemu-exoos.log` | QEMU `-d int,cpu_reset` trace (only enabled when `QEMU_INT_TRACE=1` is set for `make qemu`, to avoid disk slowdown) |
| `/tmp/exoos-serial.log`, `/tmp/exoos-e9.log`, `/tmp/exoos-qemu-int.log` | Dedicated logs for `make qemu-headless-safe` |
| `/tmp/qmp-sock` | QMP Unix socket for scripting/screenshots |

Monitor live boot output:

```bash
tail -f /tmp/e9k.txt
```

To enable verbose kernel interrupt tracing during `make qemu`:

```bash
QEMU_INT_TRACE=1 make qemu
```

Note on GRUB menu labels: `bootloader/grub.cfg` sets `timeout=0` and displays unified `Exo-OS v0.2.0` menu entries (standard, VirtualBox text fallback, and `console=ttyS0` serial mode).
