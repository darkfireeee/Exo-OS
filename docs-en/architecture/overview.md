# Exo-OS System Overview

Exo-OS (`v0.2.0 "Strata"`) is a capability-based **hybrid Rust kernel** (`168,849` non-blank, non-comment lines across `741` non-test `.rs` files in `kernel/src/`; `174,022` across `764` total `.rs` files; release binary `~29.5 MiB`) for `x86_64`. It is positioned as a **reproducible research platform** focused on **ExoPhoenix** (Ring 0 fault survival and bounded service restart) and **hardware-enforced confinement** — see [`../../CLAIMS.md`](../../CLAIMS.md).

Ring 0 keeps low-level hardware primitives, scheduling, IPC, security enforcement, and ExoFS for performance, while system services, hardware drivers, the network stack, and the graphical compositor run in isolated unprivileged/supervised processes communicating over fixed-size, capability-checked IPC.

---

## Privilege Rings & Runtime Separation

> **Hardware privilege note:** Documentation historically refers to core system servers as "Ring 1". In hardware on `x86_64`, they run in **logical Stratum 1** using **DPL 3 / Ring 3** selectors (`GDT_USER_CS64 = 0x28 | 3`, `GDT_USER_DS = 0x20 | 3` in `kernel/src/arch/x86_64/gdt.rs`), separated from Stratum 2 / userspace apps by capabilities and IPC policies rather than hardware Ring 1.

| Ring / Layer | Runtime | Components | Notes |
| :--- | :--- | :--- | :--- |
| **Ring 0** | `#![no_std]`, `panic = "abort"` | `kernel/` (`memory`, `scheduler`, `process`, `security`, `ipc`, `fs`, `drivers`, `exophoenix`, `syscall`, `arch/x86_64`) | Compiles for `x86_64-unknown-none`. `EXO_PROFILE=pure` (no libc/musl; Rust + required hardware assembly) enables `strict_exec_signatures`. |
| **Logical Stratum 1 (Hardware DPL 3)** | `#![no_std]`, `panic = "abort"` | Core servers (`init_server`, `ipc_router`, `memory_server`, `vfs_server`, `crypto_server`, `device_server`, `scheduler_server`, `input_server`, `fb_server`, `tty_server`, `network_server`, `audio_server`, `usb_server`, `fat_server`, `ext_server`, `virtio_drivers`, `exo_shield`) and hardware drivers | Linked with `exo-srv-rt` (`_exo_ring1_entry`, `boot_log`, `register_endpoint`, `recv_ipc_timeout`, `send_reply`). Runs in hardware Ring 3 (`GDT_USER_CS64` / `GDT_USER_DS`). |
| **Stratum 2 / Ring 3** | Rust `std` (`x86_64-unknown-exo.json`) | `exo_compositor`, `exosh`, `userspace/apps/coreutils` (`exo-coreutils`, 33 binaries) | Built with `-Z build-std=core,alloc,std,panic_abort` against the native `library/std` port (`target_os = "exo"`). `compat` profile is separate and confined. |

---

## Kernel Layer Hierarchy (`kernel/src/`)

From `kernel/src/lib.rs`, the kernel enforces a strict layered dependency order:

```mermaid
flowchart TD
    ARCH["arch/x86_64 (cross-cutting)"]
    L0["Layer 0: memory/"]
    L1["Layer 1: scheduler/"]
    L15["Layer 1.5: process/"]
    L2A["Layer 2a: security/"]
    L2B["Layer 2b: ipc/"]
    L3["Layer 3: fs/ (ExoFS & ELF loader)"]
    DRV["drivers/ (GI-03: IOMMU, DMA, PCI, MSI)"]
    PHX["exophoenix/ (Stage0, SSR, forge)"]
    SYS["syscall/ (dispatch 0..=549, bridges)"]

    L0 --> L1
    L1 --> L15
    L15 --> L2A
    L2A --> L2B
    L2B --> L3
    L0 --> DRV
    L2A --> PHX
    L3 --> SYS
    L2B --> SYS
    ARCH -.-> L0
    ARCH -.-> L1
    ARCH -.-> L15
    ARCH -.-> L2A
    ARCH -.-> L2B
    ARCH -.-> L3
```

### Lock Ordering Convention

To prevent deadlocks and priority inversion during blocking IPC:

| Level | Subsystem | Rule |
| :---: | :--- | :--- |
| 1 (acquire first) | `memory/` | Never held while calling into upper layers. |
| 2 | `scheduler/` | RunQueue locks ordered by ascending `cpu_id`. Never held across IPC. |
| 3 | `security/` | Capability table locks. Never held during IPC or FS calls. |
| 4 | `ipc/` | Channel, endpoint, and SHM locks. Never held during FS calls. |
| 5 (acquire last) | `fs/` | Must release FS locks **before** any blocking IPC call. |

> [!NOTE]
> Lock ordering is enforced by architectural convention and code review; it is not yet validated by a compile-time trait or build-time lock graph checker.

---

## Kernel Initialization Sequence (`kernel/src/boot_seq.rs`)

After `arch_boot_init()` completes early `x86_64` setup, `kernel_init(cpu_count)` executes these phases on the BSP:

1. **Phase 2a — `EmergencyPool`**: `memory::physical::frame::emergency_pool::init()` (always first, `EMERGENCY-01`).
2. **Phase 2b — Heap & CoW**: `hybrid::init()`, `cow::init()`, and post-memory LAPIC fixmap initialization (`MEMORY`).
3. **Phase 2c — Time**: `arch::x86_64::time::time_init()` (HPET, TSC calibration, ktime seqlock) (`TIME`).
4. **Phase 2d — GI-03 Drivers**: `drivers::init()` (IOMMU fault queue, `BOOT_TSC_KHZ` for DMA, `device_server_ipc`) (`DRIVERS`).
5. **Phase 2e — Pre-scheduler Security**: `exoseal_boot_phase0()` (`EXOSEAL0`).
6. **Phase 2f — Resource Root**: `process::resource::cgroup::init()`.
7. **Phase 3 — Scheduler**: `scheduler::init()`, optional per-CPU runqueues, bootstrap idle threads, and address-space cloner registration (`SCHEDULER`).
8. **Phase 4 — Process**: `process::init()` under an IRQ-saved guard (`PROCESS`).
9. **Phase 5 — Security**: `security_init()` with TSC/RDRAND-mixed KASLR entropy, SipHash futex seed, and `start_integrity_monitor()` (`SECURITY`).
10. **Phase 5b — ExoPhoenix Stage0**: `exophoenix::stage0::stage0_init_all_steps(true)` (`STAGE0`).
11. **Phase 6 — IPC**: `init_spsc_rings()`, 1 MiB zeroed SHM pool (`order = 8`), `ipc_init()`, scheduler blocking hooks, and VMM SHM map/unmap hooks (`IPC`).
12. **Phase 7 — FS & Bridges**: `exofs_init()`, optional Kernel A blob seeding, ELF loader & `FileFaultProvider` registration, `fs_bridge_init()`, and `net_bridge_preinit()` (`FS`).

---

## Logical Stratum 1 Supervision & Booted Services (Hardware DPL 3)

`init_server` (PID 1) supervises the system service DAG (verified by `tools/check_service_order.py`). In the current codebase, the canonical `ServiceClass` IDs defined in `libs/exo-srv-rt/src/lib.rs` (mirroring `kernel::security::ipc_policy::ServiceClass`) are:

| `ServiceClass` Constant | Wire ID | Service / Role |
| :--- | :---: | :--- |
| `SVC_INIT_SERVER` | `0` | Root supervisor and service DAG bootstrap (`init_server`) |
| `SVC_IPC_BROKER` | `1` | IPC message routing and endpoint registry (`ipc_router`) |
| `SVC_MEMORY_SERVER` | `2` | Logical Stratum 1 shared memory allocation (`memory_server`) |
| `SVC_VFS_SERVER` | `3` | Virtual File System over ExoFS (`vfs_server`) |
| `SVC_CRYPTO_SERVER` | `4` | Cryptographic primitives and internal `ExoIPC-KX` session isolation (`crypto_server`) |
| `SVC_DEVICE_SERVER` | `5` | Hardware device enumeration and claims (`device_server`) |
| `SVC_NETWORK_SERVER` | `6` | ExoNet V5 TCP/UDP/IP/DNS/Unix stack (`network_server`) |
| `SVC_SCHEDULER_SERVER` | `7` | Logical Stratum 1 cooperative scheduling service (`scheduler_server`) |
| `SVC_INPUT_SERVER` | `8` | Keyboard and mouse event multiplexer (`input_server`) |
| `SVC_TTY_SERVER` | `9` | Virtual terminal manager and ANSI emulation (`tty_server`) |
| `SVC_FB_SERVER` | `10` | Framebuffer MMIO guardian and `SurfaceGrant` scanout (`fb_server`) |
| `SVC_PS2_DRIVER` | `11` | PS/2 keyboard & mouse driver (`drivers/input/ps2`) |
| `SVC_VIRTIO_DRIVER` | `12` | VirtIO control plane & VirtIO-GPU (`servers/virtio_drivers`) |
| `SVC_EXO_SHIELD` | `13` | NGAV/EDR, anomaly detection, and forensics (`exo_shield`) |
| `SVC_EXOSH` | `14` | Interactive user shell compiled with Rust `std` (`exosh`) |
| `SVC_EXO_COMPOSITOR` | `15` | Stratum 2 isolated Wayland compositor (`exo_compositor`) |
| `SVC_AUDIO_SERVER` | `16` | Intel HDA audio server (`audio_server`) |
| `SVC_USB_SERVER` | `17` | xHCI USB host controller server (`usb_server`) |
| `SVC_UNKNOWN` | `255` | Unclassified / non-system peer |

In addition, `Makefile` packages `exo-fat-server`, `exo-ext-server`, `exo-e1000-driver`, `exo-virtio-net-driver`, and `exo-loopback-driver` into the rootfs `/sbin`.

---

## Core Architectural Rules

| Rule | Requirement |
| :--- | :--- |
| **SRV-02** | Logical Stratum 1 crates outside `crypto_server` and shared kernel-space crates must not import `blake3` or `chacha20poly1305` (specifically enforced on `libs/exo_types`). |
| **IPC-02** | Wire and protocol types must be `Sized` and fixed-size (`#[repr(C)]`, `FixedString<N>`, `FixedVec<T, N>`). No `&str`, `Vec`, `String`, or `Box` in wire envelopes. |
| **IPC-03** | `IpcMessage.sender_pid: u32` is populated by the kernel and unforgeable from Ring 3. |
| **IPC-04** | Inline IPC payload is capped at **192 bytes** (`IpcMessage` = **200 bytes**). Larger transfers use shared memory handles. |
| **CAP-01** | Logical Stratum 1 servers verify their `CapToken` via `verify_cap_token()` (`subtle::ConstantTimeEq`) at startup. |
| **PHX-02** | Ring 0 and logical Stratum 1 binaries are `#![no_std]` with `panic = "abort"`. |
| **EMERGENCY-01** | `EmergencyPool` must be initialized before the hybrid heap allocator, scheduler, or IPC. |

> [!IMPORTANT]
> **Doc-vs-code correction vs. early `VISION-STRATA.md`:** The May 2026 founding doc `docs/archive/Vision v0.2.0/VISION-STRATA.md` marked Wayland, a compositor, and GUI apps as out of scope for `v0.2.0`. The actual codebase ships `servers/exo_compositor`, `libs/exo-ui`, `libs/wayland-rs/`, and `library/std/` (`target_os = "exo"`).

---

## ExoPhoenix Shared Status Region (SSR)

Defined in `libs/exo_types/src/ssr_layout.rs`, the SSR is a **64 KiB** (`0x1_0000`) physical region at `0x0100_0000` shared between Kernel A and Kernel B:

- `SSR_MAGIC`: `0x4558_5048` (`"EXPH"`), major version `7`, minor version `0`.
- `SSR_MAX_CORES_LAYOUT`: `256` cores.
- `SsrHeader` holds `magic_version`, `handoff_flag`, `epoch_generation`, `liveness_nonce`, `active_kernel` (`0 = A`, `1 = B`), `reserved`, and `cmd_ring_b2a: [u8; 64]`.
- Handoff states: `HANDOFF_NORMAL (0)`, `HANDOFF_FREEZE_REQ (1)`, `HANDOFF_FREEZE_ACK_ALL (2)`, `HANDOFF_B_ACTIVE (3)`.
- Note: `libs/exo_types/src/ssr_layout.rs` defines `SSR_LOG_AUDIT_SIZE = 16 * 1024` and `SSR_METRICS_SIZE = 16 * 1024` (whereas the older `ExoOS_Architecture_v7.md` listed 8 KiB each).
