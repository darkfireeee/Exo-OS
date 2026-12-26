# `memory` — Kernel Memory Subsystem

`kernel/src/memory/` is **Layer 0** of the Exo-OS kernel. It owns physical frame allocation, virtual address spaces, the global kernel heap, DMA/IOMMU, swap, copy-on-write (CoW), huge pages, hardware memory protections, integrity checks, NUMA policy, and shared memory utilities (the singleton `FutexTable`, OOM killer, and shrinkers).

> **Keyword note:** The `kernel/src/memory/virtual/` directory is exported publicly as `crate::memory::virt` via `#[path = "virtual/mod.rs"]` because `virtual` is a reserved Rust keyword.

---

## Architecture Rules & Lock Ordering

| Rule | Description |
|---|---|
| **Layer 0** | `memory/` never imports `scheduler/`, `process/`, `ipc/`, or `fs/`. Upward notifications use injected traits (e.g., `DmaWakeupHandler`) or function pointers (e.g., OOM candidate provider/killer). |
| **Lock order** | **Memory (1) → Scheduler (2) → Security (3) → IPC (4) → FS (5)**. Never acquire a lower-numbered lock while holding a higher-numbered one. |
| **EMERGENCY-01** | `EmergencyPool` (`EMERGENCY_POOL_SIZE = 256` pre-allocated frames/WaitNodes) is initialized **first**, before any allocator. |
| **FUTEX-01** | `FUTEX_TABLE` is a single global singleton indexed by physical address (`FUTEX_HASH_BUCKETS = 4096`, SipHash-keyed per rule `MEM-FUTEX`). |
| **MEM-04** | `free_pages()` must never be called before a full TLB shootdown completes. |
| **NO-ALLOC ISR** | No heap allocation (`Box`/`Vec`) inside ISRs or critical fault handlers. |
| **UNSAFE** | Every `unsafe { ... }` block must be preceded by a `// SAFETY: ...` comment. |

---

## Module Map (`kernel/src/memory/`)

| Path | Public Module | Role |
|---|---|---|
| `mod.rs` | `memory` | Public façade, top-level re-exports, and `unsafe fn init(phys_start, phys_end, regions)` |
| `arch_iface.rs` | `arch_iface` | Bridge between `memory/` and `arch/` |
| `core/` | `core` | `address.rs`, `constants.rs`, `layout.rs`, `types.rs` (zero external dependencies) |
| `physical/` | `physical` | Buddy allocator (`allocator/buddy/`), bitmap/SLAB/SLUB/NUMA-aware allocators, zones (`dma`, `dma32`, `normal`, `high`, `movable`), frames (`descriptor`, `emergency_pool`, `pool`, `reclaim`, `ref_count`), NUMA (`node`, `distance`, `policy`, `migration`), `stats.rs` |
| `virtual/` | `virt` | `address_space/` (`kernel`, `user`, `mapper`, `tlb`, `fork_impl`), `page_table/` (`builder`, `walker`, `x86_64`, `kpti_split`), `vma/` (`descriptor`, `tree`, `operations`, `cow`), `fault/` (`handler`, `demand_paging`, `cow`, `swap_in`), `mmap/` (`anon_shared`, `ipc_shm`, `mprotect`, `mremap_brk`, `munmap_shootdown`, `helpers`, `tests`) |
| `heap/` | `heap` | Global allocator (`#[global_allocator]`): `allocator/` (`global`, `hybrid`, `size_classes`), `large/` (`page`, `vmalloc`), `thread_local/` (`cache`, `drain`, `magazine`) |
| `dma/` | `dma` | `core/` (`descriptor`, `error`, `mapping`, `types`, `wakeup_iface`), `channels/` (`affinity`, `channel`, `manager`, `priority`), `completion/` (`handler`, `polling`, `wakeup`), `engines/` (`ahci_dma`, `idxd`, `ioat`, `nvme_dma`, `virtio_dma`), `iommu/` (`amd_iommu`, `arm_smmu`, `intel_vtd`, `domain`, `page_table`), `ops/` (`cyclic`, `interleaved`, `memcpy`, `memset`, `scatter_gather`), `stats/` |
| `swap/` | `swap` | `backend.rs`, `cluster.rs`, `compress.rs`, `policy.rs` (`SwapDevice`, `SwapPte`, `SwapSlot`, `is_critical`, `should_swap`) |
| `cow/` | `cow` | Lock-free CoW tracker (`tracker.rs`, `breaker.rs`, `COW_TRACKER`) |
| `huge_pages/` | `huge_pages` | 2 MiB THP & HugeTLB (`thp.rs`, `hugetlbfs.rs`, `split.rs`) |
| `protection/` | `protection` | Hardware protections & user-copy helpers: `nx.rs`, `smep.rs`, `smap.rs`, `pku.rs`, `umip.rs` (`copy_from_user`, `copy_to_user`, `zero_user`, `nx_page_flags`) |
| `integrity/` | `integrity` | `canary.rs`, `guard_pages.rs`, `sanitizer.rs` (KASAN-lite: `kasan_on_alloc`, `kasan_on_free`, `kasan_check_access`) |
| `numa.rs` | `numa` | Single-file façade re-exporting `physical/numa/` (`NUMA_NODES`, `NumaPolicy`, `closest_node`, `numa_distance`) |
| `utils/` | `utils` | `futex_table.rs`, `futex/` (`bucket_table`, `syscall_ops`, `wait_wake`, `tests`), `shrinker.rs` |

---

## Verified 48-bit x86_64 Virtual Memory Layout (`core/layout.rs`)

All boundaries are verified at compile time with `const _: () = assert!(...)`.

| Region | Start | End (exclusive) | Size |
|---|---|---|---|
| **User space** | `0x0000_0000_0001_0000` (`USER_START`) | `0x0000_8000_0000_0000` (`USER_END`) | 128 TiB − 64 KiB |
| *User `mmap` base* | `0x0000_0001_0000_0000` | — | 4 GiB |
| *User stack* | `USER_STACK_TOP - 8 MiB` | `0x0000_7FFF_FFFF_0000` (`USER_STACK_TOP`) | 8 MiB default (8 pages eager bootstrap) |
| **Non-canonical hole** | `0x0000_8000_0000_0000` | `0xFFFF_7FFF_FFFF_FFFF` | — |
| **Physmap** (`PHYS_MAP_BASE`) | `0xFFFF_8000_0000_0000` | `0xFFFF_C000_0000_0000` | 64 TiB (`1 GiB` initial boot coverage) |
| **vmalloc** (`VMALLOC_BASE`) | `0xFFFF_C000_0000_0000` | `0xFFFF_E000_0000_0000` | 32 TiB |
| **Modules** (`MODULES_BASE`) | `0xFFFF_E000_0000_0000` | `0xFFFF_E800_0000_0000` | 8 TiB |
| **Fixmap** (`FIXMAP_BASE`) | `0xFFFF_E800_0000_0000` | `0xFFFF_F000_0000_0000` | 1 TiB (26 reserved slots, allocated top-down) |
| **Kernel heap** (`KERNEL_HEAP_START`) | `0xFFFF_F000_0000_0000` | `0xFFFF_F100_0000_0000` | 1 TiB |
| **IPC ring map** (`IPC_RING_MAP_BASE`) | `0xFFFF_F100_0000_0000` | `0xFFFF_F200_0000_0000` | 256 GiB |
| **DMA map** (`DMA_MAP_BASE`) | `0xFFFF_F200_0000_0000` | `0xFFFF_F300_0000_0000` | 256 GiB |
| **Kernel image** (`KERNEL_REGION_START`) | `0xFFFF_FF80_0000_0000` | end | 512 GiB: the image is at a random multiple of 2 MiB in it (loaded and linked at phys `0x0010_0000`, 128 MiB max) |

**Reserved fixmap slots:** `0` LAPIC, `2..3` ACPI, `4` HPET, `5` temporary page-table mapping, `6..13` Intel VT-d DRHD units, `14` QEMU `edu` MMIO, `15..16` NIC under test, `18..25` I/O APICs.

**Where the kernel runs.** `arch/x86_64/boot/high_half.rs` moves the kernel before anything else: it draws a place, makes the page tables that the kernel keeps, and adds the same amount (the *slide*) to each pointer of `.relr.dyn`. Memory does not move, so a physical address in the image is `kernel_virt_to_phys(address)`. The code and the constants are read-only, and nothing else can be executed. Once every processor has started, `leave_low_addresses()` gives the whole low half to programs: a physical address used as a pointer faults.

**What a program has of the kernel (KPTI).** While a program runs, its thread has a table of its own (`page_table/kpti_split.rs`): the memory of the program, the last page of its kernel stack, and the *entry area* that all threads share: `.text.entry`, the IDT, and for each processor its GDT, TSS, per-CPU data and the last page of its interrupt stacks. Code that runs with this table must be in the section `.text.entry`: the kernel refuses to start otherwise.

---

## Key Constants (`core/constants.rs`)

| Constant | Value | Notes |
|---|---|---|
| `PAGE_SIZE` / `HUGE_PAGE_SIZE` / `GIGA_PAGE_SIZE` | `4 KiB` / `2 MiB` / `1 GiB` | Shifts: `12` / `21` / `30` |
| `CACHE_LINE_SIZE` | `64` bytes | Shift: `6` |
| `BUDDY_MAX_ORDER` / `BUDDY_ORDER_COUNT` | `12` / `13` | Max block: `4096` pages = `16 MiB` |
| `SLAB_NR_SIZE_CLASSES` | `16` | Object sizes `8 B` .. `2048 B` |
| `PER_CPU_POOL_SIZE` | `128` frames | Free pages that a CPU keeps at hand; taken and given back by blocks of `32` |
| `EMERGENCY_POOL_SIZE` | `256` | Pre-allocated WaitNodes/frames (asserted `>= 256`) |
| `MAX_CPUS` / `MAX_NUMA_NODES` | `256` / `8` | — |
| `ZONE_DMA_END` / `ZONE_DMA32_END` | `16 MiB` / `4 GiB` | `ZONE_NORMAL_START == ZONE_DMA32_END` |
| `DMA_RING_SIZE` / `DMA_MAX_TRANSFER_SIZE` | `512` / `4 MiB` | Power-of-two asserted |
| `IPC_RING_SIZE` | `4096` | Power-of-two asserted |
| `HEAP_TLS_CACHE_SIZE` / `HEAP_MAGAZINE_SIZE` | `64` / `128` | Drain count = `32` |
| `FUTEX_HASH_BUCKETS` | `4096` | Power-of-two asserted, SipHash-keyed |
| `STACK_CANARY_INITIAL` | `0xDEAD_BEEF_CAFE_BABE` | Replaced at boot via `RDRAND`/`RDSEED` |

---

## Initialization Sequence (`memory::init`)

```rust
pub unsafe fn init(phys_start: PhysAddr, phys_end: PhysAddr, regions: &[(u64, u64)])
```

1. **Phase 1 — Physical:** done by `arch/x86_64/boot/memory_map.rs::init_from_regions`: it takes room for the table of pages (8 bytes per page) and for the bitmaps at the end of the highest free range, maps the memory, then gives the free ranges to two zones, below and above 4 GiB. Programs start with the memory above; the memory of drivers (`SYS_DMA_ALLOC`) always comes from below, because many devices cannot write above.
2. **Phase 2 — Virtual (external):** `arch/` calls `virt::address_space::kernel::KERNEL_AS.init(pml4_phys)` after the boot PML4 is ready, then registers the swap-in provider via `virt::fault::swap_in::register_backend_swap_provider()`.
3. **Phase 3 — Heap:** `#[global_allocator]` (`KernelAllocator`) is statically linked; delegates allocations up to `2 KiB` to SLUB, up to `4 KiB` to one physical page, and larger ones to `vmalloc` (at most `4096` live blocks, `16 MiB` each).
4. **Phase 4 — DMA:** `dma::init()`.
5. **Phase 5 — Protection:** `protection::init()` (NX / SMEP / SMAP / PKU).
6. **Phase 6 — Integrity:** `integrity::init()` (canary / guard pages / KASAN-lite).
7. **Phase 7 — Utils:** `utils::init()` (futex table, shrinkers). When user memory runs out, `process/oom.rs` kills the program that holds the most; 1/64 of the memory (8 to 64 MiB) is kept for the kernel.
8. **Phase 8 — NUMA:** `numa::init()`.

---

## Key Top-Level Re-exports (`memory/mod.rs`)

- **Core:** `PhysAddr`, `VirtAddr`, `Frame`, `Page`, `FrameRange`, `PageRange`, `PhysRange`, `PageFlags`, `AllocFlags`, `ZoneType`, `AllocError`, `phys_to_virt`, `virt_to_phys_physmap`
- **Physical & Huge Pages:** `alloc_page`, `alloc_pages`, `alloc_zeroed_page`, `free_page`, `free_pages`, `alloc_huge_page`, `free_huge_page`, `split_huge_page`, `try_promote_to_huge`
- **Heap:** `heap_alloc`, `heap_free`, `drain_on_context_switch`, `drain_on_memory_pressure`
- **User Copy / Protection:** `copy_from_user`, `copy_to_user`, `zero_user`, `nx_page_flags`
- **Integrity:** `cpu_canary`, `thread_canary`, `verify_thread_canary`, `kasan_on_alloc`, `kasan_on_free`, `kasan_check_access`
- **Utilities:** `FUTEX_TABLE`, `futex_wait`, `futex_wake`, `futex_wake_n`, `futex_cancel`, `oom_kill`, `register_oom_candidate_provider`, `register_oom_kill_sender`, `register_shrinker`, `run_shrinkers`, `DmaWakeupHandler`, `COW_TRACKER`, `NUMA_NODES`, `NumaPolicy`
