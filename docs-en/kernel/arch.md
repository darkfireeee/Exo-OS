# `arch` — Low-Level Architecture Subsystem

`kernel/src/arch/` is the cross-cutting hardware abstraction layer of the Exo-OS kernel. It exposes CPU primitives, descriptor tables, virtual-memory entrypoints, APIC/ACPI discovery, SMP bootstrap, syscall/exception entries, timekeeping, and speculative-execution mitigations.

> **Target status:** `x86_64` is the only supported boot architecture in v0.2.0. `arch/aarch64/` is a future-port placeholder only. Higher layers should consume `crate::arch::*` and the public façades of `crate::arch::x86_64`.

---

## Layering & Rules

- **Cross-cutting layer:** `arch/` may call into lower/peer kernel subsystems (such as `memory`, `scheduler`, `security`), and is called by `scheduler/`, `process/`, `memory/`, and `drivers/`.
- **No policy logic:** Scheduler state logic belongs in `scheduler/` (e.g., `scheduler/fpu/`); `arch/` only provides hardware primitives and ABI bridges (`sched_iface.rs`, `memory_iface.rs`).
- **Safety contracts:** Every `unsafe { ... }` block must be preceded by a `// SAFETY: ...` comment.
- **Signals & KPTI:** `arch/` orchestrates user-space signal delivery on return from `syscall.rs` and `exceptions/`, and performs low-level CR3 switching for KPTI.

---

## Module Map (`kernel/src/arch/`)

| Path | Role |
|---|---|
| `mod.rs` | Cross-cutting façade, `ArchInfo`, and re-exports (`CpuFeatures`, `CPU_FEATURES`, `read_tsc`, `halt_cpu`) |
| `constants.rs` | Audited architectural constants with compile-time `assert!` checks |
| `time.rs` | Architecture-independent TSC / timekeeping façade |
| `aarch64/mod.rs` | ARM64 placeholder (`halt_cpu`) |
| `x86_64/mod.rs` | x86_64 entry point, global constants, CR/IRQ/port-I/O/barrier primitives, `run_scheduler_idle()`, `pub use cpu_ops::*` |
| `x86_64/acpi/` | ACPI parsing: `parser.rs`, `madt.rs`, `hpet.rs`, `pm_timer.rs` |
| `x86_64/apic/` | Interrupt controllers & IPIs: `local_apic.rs`, `io_apic.rs`, `x2apic.rs`, `ipi.rs` |
| `x86_64/boot/` | BSP & AP boot: `early_init.rs`, `memory_map.rs`, `multiboot2.rs`, `multiboot2_trampoline.rs`, `uefi.rs`, `trampoline_asm.rs` |
| `x86_64/cpu/` | CPU internals: `features.rs`, `fpu.rs`, `msr.rs`, `topology.rs`, `tsc.rs` |
| `x86_64/cpu_ops.rs` | Additional low-level CPU operations (re-exported by `x86_64/mod.rs`) |
| `x86_64/exceptions/` | Exception & fault handling directory: `cpu_faults.rs`, `frame.rs`, `irq.rs`, `page_fault.rs`, `stubs.rs`, `mod.rs` |
| `x86_64/gdt.rs` | Global Descriptor Table (GDT) setup |
| `x86_64/idt.rs` | Interrupt Descriptor Table (IDT) setup |
| `x86_64/tss.rs` | Task State Segment (TSS) and IST stacks |
| `x86_64/irq/` | Legacy PIC & IRQ management: `pic.rs`, `routing.rs`, `types.rs`, `watchdog.rs` |
| `x86_64/paging.rs` | TLB flush and page fault counters |
| `x86_64/boot/high_half.rs` | Gives the kernel its random place and its page tables |
| `x86_64/syscall.rs` | `SYSCALL`/`SYSRET` MSR setup and entry |
| `x86_64/ipc_asm.rs` | Low-level x86_64 IPC assembly stubs |
| `x86_64/memory_iface.rs` | Bridge between `arch/` and `memory/` |
| `x86_64/sched_iface.rs` | C-ABI FFI bridge between `arch/` and `scheduler/` |
| `x86_64/smp/` | Multi-core bring-up & per-CPU data: `init.rs`, `percpu.rs`, `hotplug.rs`, `kernel_lock.rs` (one processor at a time works on what the kernel shares), `ready.rs` (which processors may run programs) |
| `x86_64/spectre/` | Mitigations: `kpti.rs`, `ibrs.rs`, `retpoline.rs`, `ssbd.rs` |
| `x86_64/time/` | Full timekeeping subsystem: `ktime.rs`, `calibration/` (`chain.rs`, `cpuid_nominal.rs`, `validation.rs`, `window.rs`), `drift/` (`periodic.rs`, `pll.rs`), `percpu/` (`sync.rs`), `sources/` (`hpet.rs`, `pit.rs`, `pm_timer.rs`, `tsc.rs`) |
| `x86_64/virt/` | Hypervisor detection & paravirt: `detect.rs`, `paravirt.rs`, `stolen_time.rs` |
| `x86_64/power.rs` | Power-management helpers |
| `x86_64/boot_display.rs`, `framebuffer_early.rs`, `vga_early.rs`, `terminal.rs` | Early boot display, framebuffer, VGA, and terminal output |

---

## Key Types & Constants

### `ArchInfo` (`arch/mod.rs`)

```rust
pub struct ArchInfo {
    pub cpu_count: u32,
    pub has_apic: bool,
    pub has_x2apic: bool,
    pub has_acpi: bool,
    pub page_size: usize,
}
```

### Core Constants (`arch/x86_64/mod.rs` & `arch/constants.rs`)

| Constant | Value | Notes |
|---|---|---|
| `PAGE_SIZE` | `4096` | Standard 4 KiB page |
| `KERNEL_BASE` | `memory::core::layout::PHYS_MAP_BASE` | Re-exported from `arch::constants` (canonical high half, `>= 0xFFFF_8000_0000_0000`) |
| `MAX_PHYS_ADDR` | `(1 << 48) - 1` | 48-bit physical address limit |
| `PAGE_TABLE_LEVELS` | `4` | PML4 → PDPT → PD → PT |
| `PHYSMAP_INITIAL_COVERAGE` | `1 << 30` (1 GiB) | Initial boot direct-physmap coverage |
| `SSR_PHYS_BASE` / `SSR_PHYS_SIZE` | `0x0100_0000` / `0x1_0000` | ExoPhoenix Shared State Region window |
| `MAX_CORES_LAYOUT` / `MAX_CORES_RUNTIME` | `256` / `64` | Core mask layout vs. current runtime boot profile |
| `MAX_MSG_SIZE` / `IPC_INLINE_MAX` | `240` / `200` | Kernel IPC ring slot payload limits |
| `MAX_PROCESSES` / `MAX_ENDPOINTS` | `32_768` / `8_192` | Process and endpoint registry limits |
| `USER_ELF_BASE_MIN` | `0x0040_0000` | Minimum fixed ELF Ring 3 load address |
| `KAIROS_WINDOW_NS` | `1_000_000_000` | ExoKairos accounting window (1 s) |
| `KAIROS_THROTTLE_PCT` / `KAIROS_KILL_PCT` | `100` / `200` | Throttle at 1× window, kill at 2× window |

### Public Primitives (`arch/x86_64/mod.rs`)

- **Init state:** `arch_initialized() -> bool`, `arch_info() -> ArchInfo`, `halt_cpu() -> !`, `run_scheduler_idle() -> !`
- **Barriers & delays:** `memory_barrier()` (`mfence`), `load_fence()` (`lfence`), `store_fence()` (`sfence`), `spin_delay_cycles(cycles)`, `io_delay()` (port `0x80`), `arch_cpu_relax()` (`pause`, C ABI)
- **Control & TLB:** `invlpg(virt_addr)`, `read_cr2()`, `read_cr3()`, `unsafe write_cr3(val)`, `read_cr4()`, `unsafe write_cr4(val)`
- **Interrupts:** `read_rflags()`, `unsafe enable_interrupts()`, `disable_interrupts()`, `irq_save() -> u64`, `irq_restore(flags)` (no-ops under host `#[cfg(all(test, not(target_os = "none")))]`)
- **Port I/O:** `unsafe { inb, outb, inw, outw, inl, outl }`

---

## Boot Sequence (`arch_boot_init`)

Defined in `kernel/src/arch/x86_64/boot/early_init.rs`:

```rust
pub unsafe fn arch_boot_init(mb2_magic: u32, mb2_info: u64, rsdp_phys: u64) -> BootInfo
```

**Entry preconditions:** Ring 0, 64-bit long mode, the kernel at its final place (`boot/high_half.rs`), the first GiB also at address 0 until `leave_low_addresses()`, temporary bootloader GDT, interrupts disabled (`IF = 0`), BSP boot stack (`_exo_boot_stack_top`, 64 KiB in `.boot_stack`) loaded in `RSP`.

**`BootInfo`** carries `rsdp_phys`, Multiboot2/UEFI memory-map descriptors, `total_memory_kb`, `cpu_count`, `lapic_base` (default `0xFEE0_0000`), and early framebuffer metadata (`BootFramebufferFormat::{Rgbx, Bgrx, Unknown, None}`).

**High-level sequence:**
1. Disable interrupts and detect CPU features (`CpuFeatures`).
2. Load BSP per-CPU GDT, IDT, and TSS + IST stacks.
3. Initialize per-CPU state / `GS` base and TSC.
4. Detect hypervisor / paravirtualization.
5. Parse ACPI (`RSDP` → `MADT` → `HPET` / PM timer).
6. Initialize APIC / x2APIC / IOAPIC and FPU/SSE/AVX.
7. Apply Spectre/Meltdown mitigations (`KPTI`, `IBRS`, retpoline, `SSBD`).
8. Boot Application Processors (SMP) and return `BootInfo` to `kernel_main()`.

---

## SMP Boot Trampoline (`boot/trampoline_asm.rs`)

Linked into `.trampoline` and copied by the BSP to physical address **`0x6000`** (`TRAMPOLINE_PHYS`, SIPI page 6). Transitions each AP from 16-bit real mode → 32-bit protected mode → 64-bit long mode, loads its dedicated stack, and invokes `ap_entry(cpu_id, lapic_id, stack_top)`.

### Verified Memory Layout (relative to `0x6000`)

| Offset | Physical | Contents |
|---|---|---|
| `0x0000` | `0x6000` | 16-bit entry (`cli; cld; zero segs; jmp 0x6080`) |
| `0x0010` | `0x6010` | `u32` handshake (`AP_ALIVE_MAGIC`) |
| `0x0018` | `0x6018` | `u64` `stack_top` (per-AP kernel stack) |
| `0x0020` | `0x6020` | `u64` `pml4_phys` (BSP CR3, < 4 GiB) |
| `0x0028` | `0x6028` | `u32` `cpu_id` |
| `0x002C` | `0x602C` | `u32` `lapic_id` |
| `0x0030` | `0x6030` | `u64` `ap_entry_addr` |
| `0x0060` | `0x6060` | Temporary GDTR |
| `0x0080` | `0x6080` | 16-bit `lgdt [0x6060]`, set `CR0.PE`, far jump to `0x08:0x60A0` |
| `0x00A0` | `0x60A0` | 32-bit protected mode: load `0x10` data segs, set `CR4.{PAE,OSFXSR,OSXMMEXCPT}`, load `CR3`, set `EFER.{LME,NXE}`, set `CR0.{PG,PE}`, far jump to `0x18:0x6100` |
| `0x0100` | `0x6100` | 64-bit long mode: load `rsp`, `edi = cpu_id`, `esi = lapic_id`, `rdx = stack_top`, align `rsp` to 16 bytes, `call [0x6030]` (`hlt` loop fallback) |

**Constraints:** Must remain below 1 MiB, identity-mapped during AP bring-up, with zero dynamic allocations or scheduler dependencies.
