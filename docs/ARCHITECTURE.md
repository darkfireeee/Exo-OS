# Exo-OS Architecture (`v0.2.0 "Strata"`)

> **Code = Only Truth.** Every figure, path, and invariant below is verified directly against the repository at `v0.2.0 "Strata"`. Deep per-subsystem references live in [`docs-en/README.md`](../docs-en/README.md); verifiable evidence lives in [`CLAIMS.md`](../CLAIMS.md).

---

## 1. Kernel Model & Measured Footprint

Exo-OS is a **hybrid Rust kernel** for `x86_64` — **not** a minimal-TCB microkernel:

| Scope | Files (`.rs`) | Non-blank, non-comment lines | Raw lines | Notes |
| :--- | :---: | :---: | :---: | :--- |
| `kernel/src/` (excluding dedicated test files/dirs) | `741` | `168,849` | `238,464` | Ring 0 `#![no_std]` kernel (release binary `~29.5 MiB`, 2-pass LTO build) |
| `kernel/src/` (all `.rs` files, including tests) | `764` | `174,022` | `244,884` | Verified on `main` post-ExoFS dead-code pruning |
| `kernel/src/fs/exofs/` (excluding dedicated test files/dirs) | `186` | `59,951` | `83,502` | Core object store retained in Ring 0 (see § 4) |

Ring 0 retains low-level hardware arbitration (memory, SMP scheduler, process/signals, IPC, security policy, GI-03 IOMMU/DMA/PCI/IRQ, ExoPhoenix, and ExoFS), while supervised system servers, hardware drivers, the network stack, and userspace applications run in isolated unprivileged processes.

---

## 2. Privilege & Strata Model

On `x86_64`, hardware privilege levels 1 and 2 are **not** used. System servers execute in **logical Stratum 1** using hardware **DPL 3 / Ring 3** selectors (`GDT_USER_DS = 0x20 | 3`, `GDT_USER_CS64 = 0x28 | 3` in `kernel/src/arch/x86_64/gdt.rs`), separated from Stratum 2 applications by kernel-enforced capabilities, `ServiceClass` attestation, and the 100-route IPC policy.

| Layer | Hardware Ring | Runtime | Components |
| :--- | :---: | :--- | :--- |
| **Ring 0 (Stratum 0)** | DPL 0 | `#![no_std]`, `panic = "abort"` | `kernel/` (one kernel; ExoPhoenix is part of it) |
| **Logical Stratum 1** | **DPL 3 (Ring 3)** | `#![no_std]`, `panic = "abort"`, `exo-srv-rt` | `init_server` (PID 1), `memory_server`, `vfs_server`, `crypto_server`, `device_server`, `scheduler_server`, `input_server`, `fb_server`, `tty_server`, `network_server`, `audio_server`, `usb_server`, `exo_shield`, `virtio_drivers`, hardware drivers |
| **Stratum 2 / Userspace** | **DPL 3 (Ring 3)** | Rust `std` (`x86_64-unknown-exo.json`, `-Z build-std`) | `exo_compositor`, `exosh`, `net_policy_server`, `userspace/apps/coreutils` (`33` binaries) |

---

## 3. Kernel Layer Hierarchy & Lock Ordering (`kernel/src/`)

Enforced by architecture and audited across `kernel/src/lib.rs`:

1. **Layer 0 — `memory/`**: physical buddy/frame allocator, SLUB/hybrid heap, CoW, VMA, KPTI, and IOMMU hardware tables (`memory/dma/iommu/`).
2. **Layer 1 — `scheduler/`**: per-CPU runqueues, TCB, context switch, lazy FPU, SMP load balancing.
3. **Layer 1.5 — `process/`**: PCB registry, `fork`/`execve`/`exit`, POSIX signals, 0-syscall `SignalTcb` (`AT_SIGNAL_TCB = 51`).
4. **Layer 2a — `security/`**: `ExoSeal`, `ExoVeil`, `ExoCage`, `ExoKairos`, `ExoLedger`, `ExoArgos`, `ExoNmi`, capabilities, Zero-Trust `pledge()`, 100-route `ipc_policy.rs`, kernel CSPRNG & crypto.
5. **Layer 2b — `ipc/`**: 200-byte fixed `IpcMessage` (`192 B` inline payload, unforgeable kernel `sender_pid`), raw mailboxes, endpoint names, calls and their answers.
6. **Layer 3 — `fs/`**: ExoFS object filesystem, `exofs_hal/`, and ELF64 loader (`PT_TLS`, `auxv`).
7. **Cross-cutting**: `arch/x86_64/`, `drivers/` (GI-03 arbitration), `exophoenix/` (Stage0, SSR v7, Golden RAM Mirror, forge), and `syscall/` (`550` entries, `0..=549`).

Locks are ordered strictly from Layer 0 (`memory/`) down to Layer 3 (`fs/`); FS locks must be released before any blocking IPC call.

---

## 4. ExoPhoenix Recovery & ExoFS Placement

- **One kernel:** the names `Kernel A` and `Kernel B` come from the design. A single kernel runs: it stops its other processors, checks its own code against the mirror, repairs it and goes on. When it cannot go on, an untouched copy of it starts in its place (`exophoenix/spare.rs`): the files are there, the programs that were running are not.

- **Shared Status Region (SSR v7, `libs/exo-phoenix-ssr/src/lib.rs`):** `64 KiB` (`0x1_0000`) physical region at `SSR_BASE_PHYS = 0x0100_0000` (`SSR_MAGIC = "EXPH"`, `v7.0`, `SSR_MAX_CORES_LAYOUT = 256`).
- **Golden RAM Mirror (`kernel/src/exophoenix/golden_mirror.rs`):** Read-only RAM copy (`<= 8 MiB` budget, `~2.69 MiB` used) holding Kernel A `.text`, `.rodata`, and the **6 critical Stratum 1 `#![no_std]` ELFs** (`init_server`, `memory_server`, `vfs_server`, `crypto_server`, `device_server`, `fb_server`).
- **Why ExoFS remains in Ring 0:** `kernel/src/exophoenix/forge.rs` and `golden_mirror.rs` load Kernel A and driver images from `BLOB_CACHE` / `BlobId`. Moving ExoFS wholesale to Stratum 1 creates a circular recovery dependency with ExoPhoenix. Ongoing consolidation therefore keeps the minimal core in Ring 0 while pruning dead code (what the kernel never reached is gone, all over the kernel: 260,000 lines became 149,000).
- **Why the NVMe, SATA and VirtIO disk adapters are in Ring 0 (`kernel/src/fs/exofs_hal/`):** the disk holds the drivers, the last log lines before a fault, and the files that ExoPhoenix needs while the servers are down. A driver in Stratum 1 would have to be loaded from the disk that it drives. The adapters stay small (about 900 lines, one queue, no interrupt), and take everything read from the controller as hostile. The IOMMU does not confine a disk yet (`HW-02` in the register): a disk whose firmware is hostile can reach the memory. Network cards, USB, sound and video stay in Stratum 1.
- **Who may be in the kernel at the same time (`arch/x86_64/smp/kernel_lock.rs`):** the kernel was written for one processor, and a single lock keeps that true for all that was not made for more. Several processors share it for what was checked one by one, in `kernel/src/syscall/together/`: reads and writes of files in memory, `open`, `stat` and `close`, pipes, sockets and messages, memory and page faults, `fork`, the end of a program. A tick of the clock only takes it if it has something to do there. While one waits for the disk, the others go on.
- **Network recovery model (Option A):** ExoPhoenix assumes **documented fast reconvergence** (stateless UDP recovery + client-side TCP reconnect). In-SSR TCP state survival is explicitly rejected: `TcpStateStore` (`64 × 6,176 B = 386 KiB` in `servers/network_server/src/tcp_store.rs`) does not fit in the `64 KiB` SSR, excludes `smoltcp` internal state, and `transient_drain.rs` clears `store` on drain.

---

## 5. Cargo Workspaces & Build Profiles

Six lockfile-pinned Cargo workspaces isolate `#![no_std]` bare-metal builds from `std` libraries and tooling:

| Workspace | Manifest | Lockfile | Scope |
| :--- | :--- | :--- | :--- |
| Root | `Cargo.toml` | `Cargo.lock` | `kernel`, `loader`, `drivers/*`, `servers/*`, `tests/ring1-unit`, `tools/{exofs_mkroot,kernel_signer,net_pacts,tls_roots}` |
| Bootloader | `exo-boot/Cargo.toml` | `exo-boot/Cargo.lock` | UEFI/BIOS `#![no_std]` bootloader |
| Shared libs | `libs/Cargo.toml` | `libs/Cargo.lock` | ABI (`exo-abi`, `exo-wire`, `exo-srv-rt`), `exo_types`, `exo-verity`, `exo-phoenix-ssr`, `exo-ui`, runtimes |
| Wayland stack | `libs/wayland-rs/Cargo.toml` | `libs/wayland-rs/Cargo.lock` | Pure-Rust `wayland-rs` crates + `exo-rustix` |
| Userspace | `userspace/Cargo.toml` | `userspace/Cargo.lock` | `exo-coreutils` (`33` `std` binaries) |
| Compliance | `tests/exo-compliance/Cargo.toml` | `tests/exo-compliance/Cargo.lock` | In-guest compliance and ExoPhoenix qualification runner |

**Build profiles (`Makefile`):**
- `EXO_PROFILE=pure` *(default)*: Rust + required hardware assembly, no `libc`/`musl`/`ld-exo.so` staged in rootfs, enables `strict_exec_signatures`, excludes `phoenix-fault-injection`.
- `EXO_PROFILE=compat`: separate confined profile staging `ld-exo.so`, `musl-exo`, and `/etc/exoshield/compat_default.policy`.

---

## 6. Further Reading

- [`docs-en/architecture/overview.md`](../docs-en/architecture/overview.md) — Detailed kernel init sequence, `ServiceClass` table, and SSR offsets
- [`docs-en/architecture/repository-layout.md`](../docs-en/architecture/repository-layout.md) — Full crate inventory and audit scripts
- [`docs-en/architecture/kernel-types-and-abi.md`](../docs-en/architecture/kernel-types-and-abi.md) — Shared `#![no_std]` contracts and syscall table (`0..=549`)
- [`docs-en/kernel/exofs.md`](../docs-en/kernel/exofs.md) — Code-audited ExoFS status and limits
