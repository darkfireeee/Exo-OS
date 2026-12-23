# Exo-OS End-to-End Boot Sequence

This document traces the complete Exo-OS boot sequence from firmware power-on through `exo-boot`, Ring 0 kernel initialization, userspace dynamic loading, and PID 1 (`init_server`) logical Stratum 1 (hardware DPL 3) / Stratum 2 service startup.

> **Doc vs. Code Note**: Where older French documents (`docs/archive/exo-boot/BOOT_SEQUENCE.md`, `docs/archive/Vision v0.2.0/BOOT_SEQUENCE_STRATA.md`) differ from the current Rust implementation, this reference follows the actual code and calls out the difference inline.

---

## High-Level Overview

```text
Stage 1 : exo-boot (UEFI or BIOS)     → BootInfo v2 + initial page tables → _start_uefi
Stage 2 : Kernel trampoline (ASM)     → _start / _start_uefi → _start64   → kernel_main
Stage 3 : Kernel Ring 0 (Rust)        → arch_boot_init + kernel_init      → boot_userspace
Stage 4 : Userspace handoff           → /lib/ld-exo.so + /sbin/exo-init-server (PID 1)
Stage 5 : init_server dependency waves → 20 canonical services (exo_shield → exosh)
```

---

## Part 1 — Bootloader (`exo-boot`)

### 1.1 UEFI Path (`exo-boot/src/main.rs::efi_main`)

1. **Initialize `uefi-services`**: Global UEFI pool allocator, minimal ConOut logger, and panic handler (`uefi_services::init`).
2. **Load configuration**: `config::load_config_uefi()` reads `\EFI\exo-os\exo-boot.cfg` (flat `key=value` format); falls back to `BootConfig::default_config()` if missing or invalid.
3. **Initialize GOP framebuffer**: `uefi::protocols::graphics::init_gop()` + `display::init_display_from_gop()`. Falls back to `Framebuffer::absent()` if no GOP is available.
4. **GPT discovery (non-fatal)**: `disk::gpt::scan_boot_disk()` scans whole physical disks via `EFI_BLOCK_IO_PROTOCOL` using the shared `exo-partition` crate to locate `ESP`, `ExoFS ROOT`, and `ExoFS DATA` by type GUID.
5. **NVRAM registration (non-fatal)**: `uefi::nvram::register_boot_entry()` writes `Boot0001` (`"ExoOS v0.2.0 — Strata"`, `\EFI\EXOOS\BOOTX64.EFI`) and prepends it to `BootOrder` if missing.
6. **Collect UEFI memory map**: `memory::map::collect_uefi_memory_map()` captures raw descriptors for `BootInfo`.
7. **Load & verify kernel (RULE BOOT-02)**:
   - Loads `cfg.kernel_path` (default `/EFI/exo-os/kernel.elf`) from the ESP.
   - Queries UEFI Secure Boot state (`SecureBoot == 1 && SetupMode == 0`).
   - Runs `kernel_loader::verify::enforce_or_panic()` (`exo-verity` Ed25519 + SHA-512 `verify_strict`). **Tampered images always panic**, even in dev mode.
8. **Collect entropy (RULE BOOT-05)**: `uefi::protocols::rng::collect_entropy(boot_services, 64)` collects 64 bytes before KASLR.
9. **Allocate, load & relocate kernel (RULE BOOT-07)**:
   - Parses ELF64 headers (`ElfKernel::parse`).
   - If `cfg.kaslr_enabled && elf.is_pie`, attempts `AllocateType::Address(kaslr_phys)` in `[4 MiB, 2 GiB]` (2 MiB-aligned); otherwise falls back to `AllocateType::AnyPages`.
   - Calls `kernel_loader::load_kernel()` which re-checks `refuse_if_tampered()`, loads `PT_LOAD` segments, patches PIE relocations (`R_X86_64_RELATIVE`, local `R_X86_64_64`), and resolves the `_start_uefi` symbol offset.
10. **Pre-allocate page table pool**: `memory::paging::allocate_page_table_pool()` allocates 32 contiguous 4 KiB pages (`128 KiB`) of `LOADER_DATA` *before* `ExitBootServices`.
11. **Build `BootInfo` v2 (RULE BOOT-03)**:
    - Converts UEFI memory map into `MemoryRegion` entries (max 256).
    - Finds ACPI RSDP via EFI Configuration Tables (`find_acpi_rsdp_uefi`).
    - Populates framebuffer info, entropy, kernel layout, `boot_flags`, GPT-discovered ExoFS ROOT/DATA LBAs & sector counts, and records `RDTSC` (`boot_tsc`).
12. **`ExitBootServices` (RULE BOOT-06 — point of no return)**:
    - Calls `system_table.exit_boot_services(MemoryType::LOADER_DATA)`.
    - Calls `uefi::exit::mark_boot_services_exited()` (`BOOT_SERVICES_ACTIVE = false`).
13. **Build initial page tables**: `memory::paging::setup_kernel_page_tables(page_table_pool)` runs *after* `ExitBootServices` using the pre-allocated pool (maps identity `0–4 GiB` and higher-half `PML4[511]` at `0xFFFF_FFFF_8000_0000` with 2 MiB huge pages).
14. **TLB flush & fence**: Reloads `CR3` and executes `mfence`.
15. **Handoff**: `kernel_loader::handoff::handoff_to_kernel()` loads `pml4_phys` into `CR3`, executes `cli`, sets `EAX = 0x4F4F_5845` (`EXOBOOT_MAGIC_U32`), `RBX = &BootInfo`, `EDX = 0`, and jumps to `_start_uefi`.

### 1.2 Legacy BIOS Path (`exo-boot/src/main.rs::exoboot_main_bios`)

1. `bios/mbr.asm` (512 B at `0x7C00`) loads `stage2.asm`.
2. `bios/stage2.asm` enables A20, switches real → protected → long mode, loads the kernel into shadow memory at `0x0020_0000` (2 MiB, max 64 MiB), collects E820 entries, and calls `exoboot_main_bios(e820_buffer_addr, e820_entry_count)`.
3. Verifies kernel signature via `enforce_or_panic(kernel_data, cfg.secure_boot_required, false)` (fallback locates the 256-byte footer right after the ELF64 image end).
4. Collects CPU entropy (`bios::collect_entropy_bios()`), loads kernel at `0x100_000`, builds page tables in the fixed 32 KiB pool at `0x0007_0000`, scans BIOS ACPI RSDP (`0xE0000–0xFFFFF`), and validates the GPT/MBR layout via `exo-partition`.
5. Calls `handoff_to_kernel()` with the same register contract (`EAX`, `RBX`, `EDX`, `jmp _start_uefi`).

---

## Part 2 — Kernel Entry & Ring 0 Initialization

### 2.1 Boot Trampoline (`kernel/src/arch/x86_64/boot/`)

- **Primary path (`exo-boot`)**: `handoff_to_kernel()` jumps to `_start_uefi` (in `multiboot2_trampoline.rs`).
- **Deprecated compatibility path**: Multiboot2 (`multiboot2.rs`, gated by the default `multiboot2_compat` feature) is kept for QEMU/dev compatibility and marked deprecated pending full UEFI-only transition.
- Both paths converge on `_start64`, which sets up the 64 KiB BSP boot stack (`_exo_boot_stack_top`) and calls:

```rust
pub unsafe extern "C" fn kernel_main(mb2_magic: u32, mb2_info: u64, rsdp_phys: u64) -> !
```

Port `0xE9` emits single-byte progress markers throughout boot (`K`, `A`, `P`/`p`, `V`/`v`, `W`/`w`, `2`, `3`, `4`, `D`, `C`, `c`, `5`, `6`, `F`, `a`, `P`, `7`, `8`, `S`, `9`, `R`, `T`, `E`, `@`, `I`, `U`, `\nOK\n`).

### 2.2 Phase 1 — Architecture (`kernel::arch_boot_init`)

Implemented in `kernel/src/arch/x86_64/boot/early_init.rs` (called from `kernel/src/main.rs`):

1. Detect CPU features & hypervisor.
2. Initialize BSP GDT, IDT, TSS + IST stacks, and per-CPU/GS state.
3. Initialize TSC, FPU/SSE/AVX, and Spectre/Meltdown mitigations.
4. Parse bootloader memory map (`init_memory_subsystem_exoboot` / `init_memory_subsystem_uefi` / deprecated `init_memory_subsystem_multiboot2`).
5. Initialize ACPI (RSDP → MADT, HPET, FADT) and APIC.
6. Boot APs (SMP).
7. Return `BootInfo` to `kernel_main()`, which then attaches the early framebuffer (`boot_display::attach_framebuffer`) and prints `ARCH` OK.

### 2.3 Phases 2–8 — Layered Kernel Initialization (`kernel/src/boot_seq.rs::kernel_init`)

| Phase | Subsystems Initialized | Key Invariants / Notes |
|-------|------------------------|------------------------|
| **2a** | `memory::physical::frame::emergency_pool::init()` | **Must run first** (RULE `EMERGENCY-01`) |
| **2b** | `memory::heap::allocator::hybrid::init()`, `memory::cow::init()`, `init_lapic_fixmap_post_memory()` | Prints `MEMORY` OK |
| **2c** | `arch::x86_64::time::time_init()` | HPET + TSC calibration + ktime seqlock; prints `TIME` OK |
| **2d** | `drivers::init()` | IOMMU queues + kernel notifications; prints `DRIVERS` OK |
| **2e** | `security::exoseal::exoseal_boot_phase0()` | Pre-scheduler ExoSeal/ExoCage (`CORR-82` / `S-03`); prints `EXOSEAL0` OK |
| **2f** | `process::resource::cgroup::init()` | Root cgroup **before** scheduler runqueues (`CORR-77`) |
| **3 / 3b / 3c** | `scheduler::init()`, `init_percpu()`, `publish_current_boot_idle()`, `bind_boot_idle_threads()`, `register_addr_space_cloner(&KERNEL_AS_CLONER)` | BSP + AP idle threads bound; prints `SCHEDULER` OK |
| **4** | `process::init()` | Runs with IRQs saved/restored; prints `PROCESS` OK |
| **5 / 5b** | `security::security_init()`, `init_futex_seed()`, `start_integrity_monitor()`, `exophoenix::stage0::stage0_init_all_steps(true)` | Security initialized **before** IPC; Stage 0 IOMMU blocking domain; prints `SECURITY` and `STAGE0` OK |
| **6** | `ipc::ring::spsc::init_spsc_rings()`, allocate 1 MiB SHM pool (`order = 8`), `ipc::ipc_init()`, install scheduler & VMM SHM hooks | Prints `IPC` OK |
| **7** | `fs::exofs::exofs_init()`, `exophoenix::forge::seed_kernel_a_image_blob()`, register `EXO_ELF_LOADER` & `FileFaultProvider`, `fs_bridge_init()`, `net_bridge_preinit()` | Prints `FS` OK |
| **8** | `exophoenix::golden_mirror::init_golden_mirror()` | Seals the ExoPhoenix reference copy **before** any user process; prints `PHOENIX MIRROR` OK only if complete |

> **Doc vs. Code Note**: `BOOT_SEQUENCE_STRATA.md` described 9 kernel phases where `ipc_broker` (PID 2) and `vfs_server` (PID 3) were started inside Ring 0 phases 8–9. In the actual code, `kernel_init()` initializes phases 2–8 in-kernel, then `userspace_boot::boot_userspace()` starts **only PID 1** (`/sbin/exo-init-server`), which spawns all other services in userspace.

---

## Part 3 — Userspace Handoff & Dynamic Loader (`loader/`)

After `kernel_init()` completes, `kernel_main()` calls `kernel::userspace_boot::boot_userspace()`:

- Loads `/sbin/exo-init-server` from the root ExoFS disk.
- `/lib/ld-exo.so` (`loader/src/`: `entry.rs`, `elf/`, `dynamic_linker/`, `security/`, `alloc_mmap.rs`, `syscall.rs`) handles dynamic linking, relocation application, TLS setup, and security/capability checks before transferring control to PID 1.
- On the BSP, `kernel_main()` finishes by entering `kernel::arch::x86_64::run_scheduler_idle()` (or triggering the self-destruct test when compiled with `--cfg exophoenix_resurrection_test`).

---

## Part 4 — PID 1 (`init_server`) Service Waves

`servers/init_server/src/boot_sequence.rs::boot_services()` does **not** use a hardcoded sleep/wave table. Instead, it runs a **dependency-driven wave scheduler** over the `20` canonical services defined in `servers/init_server/src/service_table.rs::CANONICAL_SERVICES`:

- Each iteration launches every non-dead, unstarted service whose `requires` (excluding `requires_optional`) are all ready via `vfork` + `setpgid(0, 0)` + `execve(bin_path, NULL, NULL)`.
- A service is marked ready when `kill(pid, 0) == 0` **and** its IPC endpoint is registered (`SYS_IPC_LOOKUP > 0`).
- Wave polling runs every `5 ms`, with per-service readiness timeouts and a `5_000 ms` late-ready grace period before `SIGKILL` + `wait4`. Global graph stall timeout is `300_000 ms`.
- If a non-critical service exits/dies, it satisfies downstream waiters that depend on it.
- `PHX-03` (`verify_binary_integrity`) validates the ELF64 header and computes/seals a BLAKE3 digest on first observation for Stratum 1 binaries (`ipc_router`, `memory_server`, `vfs_server`, `crypto_server`, `device_server`, `fb_server`, `init_server`, `exo_shield`).

### Effective Dependency Waves (from `service_table.rs`)

> **Doc vs. Code Note**: `BOOT_SEQUENCE_STRATA.md` listed 18 services with older names (`ipc_broker`, `ahci_server`, `nvme_server`, `fat_server`). The actual `CANONICAL_SERVICES` table contains **20** services (`SERVICE_COUNT = 20`) and includes `fb_server`, `ps2_driver`, `e1000_driver`, `virtio_net_driver`, `loopback_driver`, and `exo_compositor`. Note also that `STRATA-SEC-01` is enforced: `exosh` explicitly depends on `exo_shield`.

| Wave | Service | Binary | Critical | Timeout | Required Dependencies | Optional Dependencies |
|------|---------|--------|----------|---------|-----------------------|-----------------------|
| **0** | `ipc_router` | `/sbin/exo-ipc-router` | Yes | 15 s | *(none)* | — |
| **1** | `memory_server` | `/sbin/exo-memory-server` | Yes | 15 s | `ipc_router` | — |
| **1** | `loopback_driver` | `/sbin/exo-loopback-driver` | No | 15 s | `ipc_router` | — |
| **2** | `vfs_server` | `/sbin/exo-vfs-server` | Yes | 30 s | `ipc_router`, `memory_server` | — |
| **2** | `device_server` | `/sbin/exo-device-server` | Yes | 20 s | `ipc_router`, `memory_server` | — |
| **2** | `scheduler_server` | `/sbin/exo-scheduler-server` | No | 20 s | `ipc_router`, `memory_server` | — |
| **3** | `crypto_server` | `/sbin/exo-crypto-server` | Yes | 90 s | `ipc_router`, `vfs_server` | — |
| **3** | `input_server` | `/sbin/exo-input-server` | Yes | 20 s | `ipc_router`, `device_server` | — |
| **3** | `fb_server` | `/sbin/exo-fb-server` | Yes | 20 s | `ipc_router`, `device_server` | — |
| **3** | `virtio_drivers` | `/sbin/exo-virtio-drivers` | No | 20 s | `ipc_router`, `device_server` | — |
| **3** | `e1000_driver` | `/sbin/exo-e1000-driver` | No | 20 s | `ipc_router`, `device_server` | — |
| **3** | `virtio_net_driver` | `/sbin/exo-virtio-net-driver` | No | 20 s | `ipc_router`, `device_server` | — |
| **3** | `audio_server` | `/sbin/exo-audio-server` | No | 20 s | `ipc_router`, `device_server` | — |
| **3** | `usb_server` | `/sbin/exo-usb-server` | No | 20 s | `ipc_router`, `device_server` | — |
| **3** | `network_server` | `/sbin/exo-network-server` | No | 60 s | `ipc_router`, `vfs_server`, `device_server` | `e1000_driver`, `virtio_net_driver`, `loopback_driver` |
| **4** | `tty_server` | `/sbin/exo-tty-server` | Yes | 30 s | `ipc_router`, `input_server`, `fb_server`, `vfs_server` | — |
| **4** | `exo_compositor` | `/sbin/exo-compositor` | No | 30 s | `ipc_router`, `fb_server`, `vfs_server` | — |
| **4b** | `ps2_driver` | `/sbin/exo-ps2-input` | Yes | 20 s | `ipc_router`, `device_server`, `input_server`, `tty_server` | — |
| **5** | `exo_shield` | `/sbin/exo-shield` | Yes | 90 s | `ipc_router`, `memory_server`, `vfs_server`, `crypto_server`, `device_server`, `input_server`, `fb_server`, `tty_server`, `ps2_driver` | `virtio_drivers`, `network_server`, `scheduler_server` |
| **6** | `exosh` | `/bin/exosh` | No | 30 s | `ipc_router`, `tty_server`, `ps2_driver`, `vfs_server`, `exo_shield` | — |

*(Console quiet mode is enabled automatically once `tty_server` or `exosh` becomes ready so boot logs do not corrupt the interactive console.)*

---

## Key Sequencing Invariants

1. **Tamper rejection before loading** (`BOOT-02`): `exo-verity` runs before ELF segment loading in both UEFI and BIOS paths; tampered images always panic.
2. **Entropy before KASLR** (`BOOT-05` / `BOOT-07`): 64 bytes of entropy are collected prior to computing the randomized kernel base.
3. **No Boot Services after `ExitBootServices`** (`BOOT-06`): Page table pool is allocated before exit; tables are built after exit.
4. **`EmergencyPool` first** (`EMERGENCY-01`): Initialized before heap/SLUB allocators.
5. **`cgroup::init()` before runqueues** (`CORR-77`): Executed in Phase 2f before Phase 3 scheduler initialization.
6. **Security before IPC**: Phase 5 completes before Phase 6 IPC ring/SHM setup.
7. **`exo_shield` before `exosh`** (`STRATA-SEC-01`): `exosh` cannot start until `exo_shield` has registered its IPC endpoint (Wave 5 → Wave 6).
