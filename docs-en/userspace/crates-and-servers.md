# Userspace Crates, Logical Stratum 1 Servers, and Coreutils

This reference inventories the **actual crates, servers, and CLI binaries** present in the Exo-OS repository (verified against `Cargo.toml`, `libs/Cargo.toml`, `servers/`, and `userspace/apps/coreutils/src/bin/`).

---

## 1. Workspaces Overview

Exo-OS uses **six separate lockfile-pinned Cargo workspaces** to isolate `#![no_std]` kernel/server/bootloader builds from mixed `std`/`no_std` libraries, `wayland-rs`, userspace coreutils, and compliance tests:

| Workspace | Manifest | Lockfile | Scope / Excluded Directories |
| :--- | :--- | :--- | :--- |
| **Root workspace** | `Cargo.toml` | `Cargo.lock` | Excludes `libs`, `libs/wayland-rs`, `library`, `library/std`, `tests/exo-compliance` |
| **UEFI/BIOS Bootloader** | `exo-boot/Cargo.toml` | `exo-boot/Cargo.lock` | Standalone `#![no_std]` bootloader |
| **Shared libraries** | `libs/Cargo.toml` | `libs/Cargo.lock` | Excludes `musl-exo` (C project), `vendors`, `wayland-rs` |
| **Wayland stack** | `libs/wayland-rs/Cargo.toml` | `libs/wayland-rs/Cargo.lock` | 14 member crates |
| **Userspace** | `userspace/Cargo.toml` | `userspace/Cargo.lock` | `apps/coreutils` (`33` `std` binaries) |
| **Compliance runner** | `tests/exo-compliance/Cargo.toml` | `tests/exo-compliance/Cargo.lock` | In-guest compliance & qualification runner |

---

## 2. Actual Crates in `libs/`

### 2.1 Cargo Workspace Members (`libs/Cargo.toml` — 21 crates)

| Category | Crate | Notes |
| :--- | :--- | :--- |
| **ABI, wire, font, UI & formats (Wave W0)** | `exo-abi` | Core ABI definitions |
| | `exo-wire` | IPC wire encoding |
| | `exo-srv-rt` | Logical Stratum 1 (DPL 3) server runtime ABI helpers |
| | `exo-font` | Shared bitmap/font rendering (used by `fb_server`) |
| | `exo-ui` | 2D UI toolkit (used by `exo_compositor`; `-O3` in dev profile) |
| | `exo-verity` | Signed files: kernel, list of programs, security version |
| | `exo-shell` | Language of the shell: words, variables, patterns, `if`, loops |
| | `exo-wifi` | Station side of 802.11 with WPA2: checked against `hostapd`, not used yet (no driver for a card) |
| | `exo-partition` | Partition table parsing |
| | `exo-fscrypt` | Filesystem encryption primitives |
| | `exo-fs-formats` | Shared filesystem format definitions |
| **Internal kernel-space & observability** | `exo_types` | Shared kernel/userspace `#![no_std]` types |
| | `exo_allocator` | Allocator primitives |
| | `exo_text` | Text helpers |
| | `exo-observability` | Telemetry & observability helpers |
| | `exo-service-catalog` | Service catalog definitions |
| **ExoPhoenix SSR** | `exo-phoenix-ssr` | Fault-tolerance SSR contracts (`#![no_std]`) |
| **Kernel locks** | `exo-spin` | `spin` with held-lock accounting, kernel only (`#![no_std]`) |
| **Ring 3 userspace runtime** | `exo-alloc` | Pure-Rust `GlobalAlloc` over `SYS_MMAP`/`SYS_MREMAP`/`SYS_MUNMAP` |
| | `exo-syscall` | Userspace syscall wrappers |
| | `exo-rt` | Userspace runtime startup |
| | `exo-libc` | Minimal `#![no_std]` C-compat layer |
| | `generic-rt` | Generic runtime support |
| | `exo-pkg` | Package format/tooling library |

### 2.2 Non-Workspace Subdirectories in `libs/`

- `musl-exo/` — C project (excluded from Cargo workspace).
- `vendors/` — Vendored upstream crates (including `libc`, patched via `[patch.crates-io]`, and `smoltcp-upstream`).
- `wayland-rs/` — Separate 14-crate Cargo workspace (see [wayland-integration.md](wayland-integration.md)).

### 2.3 Doc-vs-Code Correction vs `SPEC-EXO-CRATES-STRATA.md`

`docs/archive/Vision v0.2.0/SPEC-EXO-CRATES-STRATA.md` describes five native Ring 3 crates: `exo-alloc`, `exo-net`, `exo-crypto`, `exo-fs`, and `exo-runtime`.

- **Actually implemented in `libs/`:** `exo-alloc` only.
- **Not present in `libs/`:** `exo-net`, `exo-crypto`, `exo-fs`, and `exo-runtime`. Applications instead use native Rust `std` (`std::net`, `std::fs`, `std::thread`, `std::os::exo`) directly against Ring 0 syscalls and logical Stratum 1 IPC servers.

---

## 3. Actual Servers in `servers/` (21 crates)

Every directory under `servers/` is a member of the root `Cargo.toml` workspace (system servers run in logical Stratum 1 / hardware DPL 3):

| Server Directory | Role |
| :--- | :--- |
| `audio_server` | Intel HDA audio server (Stratum 1 Wave 4) |
| `crypto_server` | Cryptographic primitives (XChaCha20-Poly1305, Ed25519, BLAKE3, internal `ExoIPC-KX`) |
| `device_server` | Hardware device enumeration and management |
| `exo_compositor` | Stratum 2 isolated Wayland & desktop compositor (`std`, zero MMIO) |
| `exo_shield` | NGAV module, AI containment, behavioral monitoring & forensics |
| `exosh` | Interactive user console and shell (`std` + `wayland-rs`) |
| `ext_server` | ext filesystem server |
| `fat_server` | FAT filesystem server |
| `fb_server` | Stratum 1 framebuffer MMIO guardian & emergency VT100 console |
| `init_server` | PID 1 root supervisor, DAG service orchestration, fault recovery |
| `input_server` | Keyboard and mouse event multiplexer |
| `ipc_router` | IPC message routing and endpoint name registry |
| `memory_server` | Logical Stratum 1 shared memory allocation and management |
| `net_policy_server` | The Arbiter: signed network policy (Pacts), name resolution, admissions ([netpolicy](../networking/netpolicy.md)) |
| `network_server` | ExoNet network stack (`smoltcp`, IP/TCP/UDP/DHCP/ICMP/routing) |
| `scheduler_server` | Logical Stratum 1 cooperative scheduling service |
| `syscall_abi` | Shared `#![no_std]` syscall ABI definitions (workspace crate) |
| `tty_server` | Virtual terminal manager and ANSI emulation |
| `usb_server` | xHCI USB host controller server (Stratum 1 Wave 4) |
| `vfs_server` | Virtual File System bridged over ExoFS |
| `virtio_drivers` | VirtIO control plane & VirtIO-GPU scanout/flush |

*(Note: `syscall_abi` is a shared ABI library crate under `servers/`, while the remaining 20 entries are server/shell binaries. `ps2_driver`, `loopback_driver`, `e1000_driver`, and `virtio_net_driver` live under `drivers/` rather than `servers/`.)*

---

## 4. Actual Coreutils Binaries (`userspace/apps/coreutils/src/bin/`)

Package `exo-coreutils` (`userspace/apps/coreutils/Cargo.toml`) compiles against Rust `std` on `target_os = "exo"`. There are **45 actual binaries** in `userspace/apps/coreutils/src/bin/`:

| Category | Binaries |
| :--- | :--- |
| **Files & Directories (16)** | `basename`, `cat`, `chmod`, `cp`, `dd`, `dirname`, `find`, `ls`, `mkdir`, `mv`, `pwd`, `rm`, `rmdir`, `stat`, `touch`, `tree` |
| **Text & Shell Utilities (16)** | `clear`, `cut`, `echo`, `env`, `false`, `grep`, `head`, `seq`, `sleep`, `sort`, `tail`, `tee`, `tr`, `true`, `uniq`, `wc` |
| **System, Process & Diagnostics (13)** | `calendar`, `date`, `exo`, `ipc-stat`, `kill`, `meminfo`, `ps`, `sync`, `syscall-stat`, `top`, `uname`, `uptime`, `whoami` |

> **Doc-vs-code correction:** Legacy `docs/archive/std_integration.md` stated **35** coreutils binaries. The actual count of `.rs` entry points in `userspace/apps/coreutils/src/bin/` is **45**.
