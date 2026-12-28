# ExoPhoenix — Fault Tolerance & Resurrection

ExoPhoenix is how Exo-OS survives faults of its own kernel. The kernel keeps its state in a 64 KiB physical **Shared Status Region (SSR v7)**, freezes its other processors when it has to, checks its code and repairs it from an IOMMU-excluded **Golden RAM Mirror**, and restarts its servers in bounded time, in three recovery strata.

> **One kernel, not two.** The design has a **Kernel A** that works and a **Kernel B** that watches it and takes over, and these names are still those of the memory map and of the states below. Kernel B does not run: the code that was meant for it was never called, and was removed. What is described here is done by the kernel that runs, for itself. When it cannot go on (a second fault during a recovery, code that cannot be repaired), it stops and says why. A second kernel is the next step (`PHX-05` in [`CORRECTIONS-REGISTRE.md`](../../docs/CORRECTIONS-REGISTRE.md)).

> **Clarification:** ExoPhoenix is implemented in `kernel/src/exophoenix/` and `libs/exo-phoenix-ssr/`. The logical Stratum 1 (hardware DPL 3) `servers/exo_shield/` service is a separate component (see [ExoShield](./exoshield.md)).
>
> **Evidence & timing boundary:** All benchmarks below are **measured under QEMU/KVM** — bare-metal verification (`F10`) is **pending**. BLAKE3 integrity verification (`4.1 MiB` uncached) has a **bounded** cost (not `O(1)`). The TLA+ specification (`ExoPhoenixHandoff.tla`) models abstract handoff invariants and is **not** a formal proof of the Rust binary (see [`../../CLAIMS.md`](../../CLAIMS.md)).

---

## 1. Module Layout

```text
libs/exo-phoenix-ssr/src/
├── lib.rs              # Single source of truth for SSR v7 layout, PhoenixRecovery/PhoenixSafe
└── metrics.rs          # Aggregated push metrics types

kernel/src/exophoenix/
├── mod.rs              # PhoenixState (0..=10), PHOENIX_STATE atomic, take_slot_once() 256-bit bitmap
├── ssr.rs              # SSR mapping, layout checks, recovery metadata constants
├── stage0/             # APIC routing, hardware scan, CPU features, core isolation
├── interrupts.rs       # Lock-free IPI handlers (0xF1/0xF2/0xF3) and per-core ACKs
├── handoff/           # Release/Acquire handoff flag protocol & ACK collection
├── isolate.rs          # Core isolation and DMA quiescence
├── forge.rs            # Kernel A verification and reconstruction orchestration
├── golden_mirror.rs    # RO Golden RAM Mirror (<= 8 MiB) & CR0.WP=0 physical self-healing
├── stall_watch.rs      # NMI to a processor that is stuck in the kernel
├── recovery.rs         # Real Ring 0 fault: give up the work under way, and go on
├── task_kill.rs        # The end of a program that nothing else helps, and the reason of a halt
├── resurrection.rs     # Controlled-test recovery landing pads (#UD) & hardware #NMI (IST_NMI)
└── fault_inject/     # Gated by #[cfg(feature = "phoenix-fault-injection")] (excluded in pure builds)
```

### `PhoenixState` Machine (`kernel/src/exophoenix/mod.rs`)

| Value | State | Value | State |
|---:|---|---:|---|
| `0` | `BootStage0` | `6` | `Restore` |
| `1` | `Normal` | `7` | `Degraded` |
| `2` | `Threat` | `8` | `Emergency` |
| `3` | `IsolationSoft` | `9` | `NetworkDraining` |
| `4` | `IsolationHard` | `10` | `NetworkSerialized` |
| `5` | `Certif` | | |

---

## 2. Shared Status Region — SSR v7 (`libs/exo-phoenix-ssr/src/lib.rs`)

- **Physical base**: `0x0100_0000` (e820 reserved, inaccessible to logical Stratum 1 / DPL 3 without explicit mapping).
- **Size**: `0x1_0000` (64 KiB).
- **Version header**: `SSR_MAGIC = 0x4558_5048` (`"EXPH"`), `SSR_LAYOUT_MAJOR = 7`, `SSR_LAYOUT_MINOR = 0`, encoded as `[magic:32][major:16][minor:16]`. Boot validation (`is_compatible_magic_version`) rejects mismatched major versions or newer minor versions.
- **Core layout**: `SSR_MAX_CORES_LAYOUT = 256` (`CORR-02`).

> **Doc-vs-code corrections vs. Spec v6 & April 2026 audit:**
> - **256-core bitmap**: `take_slot_once(seen: &mut [u64; 4], slot: usize)` in `kernel/src/exophoenix/mod.rs` now uses a full 256-bit bitmap (`[u64; 4]`) bounded by `ssr::MAX_CORES` (256), superseding the old `slot >= 64` cap.
> - **Active heartbeat & crash zone**: `SSR_KERNEL_A_HEARTBEAT_OFFSET` (`0x0020`) and the crash/NMI diagnostic zone (`0x0480..0x04A8`) are actively used in the compiled library; `ExoPhoenix_Spec_v7.md` still listed these ranges as padding/reserved.
> - **Emergency handoff state**: `HANDOFF_EMERGENCY_CRASH = 4` exists in code in addition to states `0..=3`.

### Exact Memory Map (64 KiB)

| Offset | Size | Constant | Purpose |
|---|---|---|---|
| `+0x0000` | 8 B | `SSR_MAGIC_OFFSET` | `magic/version` (`EXPH`, v7.0) |
| `+0x0008` | 8 B | `SSR_HANDOFF_FLAG_OFFSET` | Atomic handoff state (`0=NORMAL`, `1=FREEZE_REQ`, `2=FREEZE_ACK_ALL`, `3=B_ACTIVE`, `4=EMERGENCY_CRASH`) |
| `+0x0010` | 8 B | `SSR_LIVENESS_NONCE_OFFSET` | Kernel B → A liveness nonce (mirrored by A at `KERNEL_LOAD_PHYS_ADDR + 0x0100`) |
| `+0x0018` | 8 B | `SSR_SEQLOCK_OFFSET` | Cross-kernel SSR seqlock |
| `+0x0020` | 8 B | `SSR_KERNEL_A_HEARTBEAT_OFFSET` | Monotonic Kernel A heartbeat (incremented every 20 ms) |
| `+0x0040` | 64 B | `SSR_CMD_B2A_OFFSET` | B → A command ring |
| `+0x0080` | 1 KiB | `SSR_FREEZE_ACK_OFFSET` | Per-core freeze ACKs (`AtomicU32[256]`, stride `4 B`; `FREEZE_ACK_DONE = 0xACED_0001`, `FREEZE_ACK_DEAD = 0xDEAD_0001`) |
| `+0x0480` | 8 B | `SSR_CRASH_CODE_OFFSET` | Ring 0 crash / panic code (no-alloc/no-lock) |
| `+0x0488` | 8 B | `SSR_CRASH_RIP_OFFSET` | Ring 0 fault `RIP` |
| `+0x0490` | 8 B | `SSR_CRASH_CR2_OFFSET` | Ring 0 fault `CR2` |
| `+0x0498` | 8 B | `SSR_CRASH_CPU_OFFSET` | Faulting Ring 0 CPU ID |
| `+0x04A0` | 8 B | `SSR_NMI_STRIKES_OFFSET` | Observed `ExoNmi` strike counter |
| `+0x4000` | 16 KiB | `SSR_PMC_OFFSET` | Per-core PMC snapshots (`[u8; 64][256]`, stride `64 B`) |
| `+0x8000` | 16 KiB | `SSR_LOG_AUDIT_OFFSET` | `ExoLedger` append-only audit log (P0 zone + ring buffer) |
| `+0xC000` | 16 KiB | `SSR_METRICS_OFFSET` | Aggregated push metrics (A → B) |

Compile-time assertions in both `libs/exo-phoenix-ssr/src/lib.rs` and `kernel/src/exophoenix/ssr.rs` guarantee non-overlapping bounds and alignment within 64 KiB.

---

## 3. Handoff Protocol & 3-Strata Recovery

```text
NORMAL (0)
  │  fault, #CP violation, NMI timeout, or forced switch
  ▼
FREEZE_REQ (1) / HANDOFF_EMERGENCY_CRASH (4)  [Release]
  │  Peer cores ACK via freeze_ack[slot] = 0xACED_0001
  │  Uncooperative AP times out after 100 ms → FREEZE_ACK_DEAD (0xDEAD_0001, DEGRADED=1) [CORR-33]
  ▼
FREEZE_ACK_ALL (2)
  │  The switch locks/flushes IOMMU domains, snapshots PMC/FPU
  │  Golden RAM Mirror runs full uncached BLAKE3 verification (+ physical heal if diverged)
  ▼
B_ACTIVE (3)  [Release]
  │  Stratum 1 cold respawn (R0 → R1 → R2) if COLD_RESPAWN mode
  ▼
NORMAL (0)  [Release]
  │  Post-restore crypto reseed (PHOENIX_WAKE_ENTROPY → crypto_server)
  └─ Stratum 2 transient services restarted asynchronously after 1 s SLA
```

### 3-Strata Recovery Contract (`PhoenixRecovery` / `PhoenixSafe`)

Defined in `libs/exo-phoenix-ssr/src/lib.rs`:
- **Stratum 0** — the kernel (verified and healed from Golden RAM Mirror).
- **Stratum 1 (`CriticalSync`)** — Closed list of 7 `#![no_std]` servers mirrored in RAM; blocks `PrepareIsolation` and `RESTORE_SEQUENCE` and counts toward the `≤ 1 s` SLA.
- **Stratum 2 (`TransientAsync`)** — **Mandatory default** for all new modules/services (`CORR-54`). Consumes 0 bytes in the Golden RAM Mirror, is excluded from `PrepareIsolation`, is killed on freeze, and is restarted in parallel by `init_server` after the Stratum 1 SLA completes.

Other `PhoenixRecovery` variants available to libraries: `Stateless`, `Transactional`, `RecreateAfterSwitch`, `SerializeBeforeSwitch`, and `InvalidateBeforeSwitch`.

---

## 4. Golden RAM Mirror & Physical Self-Healing (`golden_mirror.rs`)

To avoid synchronous ExoFS disk I/O and decryption on the switch hot path (under `cli`, zero heap allocation), `kernel/src/exophoenix/golden_mirror.rs` maintains a bounded read-only RAM mirror excluded from IOMMU DMA domains:

- **Budget**: `GOLDEN_MIRROR_MAX_BYTES = 8 MiB` (~2.69 MiB used in practice).
- **Contents**: full RO copy of Kernel A `.text` (~1.43 MiB), full `.rodata` (~106 KiB), and all **6 Stratum 1 `#![no_std]` ELF binaries**:
  1. `/sbin/exo-init-server`
  2. `/sbin/exo-memory-server`
  3. `/sbin/exo-vfs-server`
  4. `/sbin/exo-crypto-server`
  5. `/sbin/exo-device-server`
  6. `/sbin/exo-fb-server`
- **Sealed at boot**: `kernel_init()` seals the mirror right after the filesystem phase, before the first user process. Sealing at the first switch used to turn any earlier `.text` corruption into the trusted reference. The boot log prints `stage ok PHOENIX MIRROR` only when `.text`, `.rodata` and the 7 binaries are all sealed.
- **Uncached full BLAKE3 verification (`t1 → t2`)**: on **every** switch, recomputes BLAKE3 over the entire RO mirror **and** the entire live `.text` (`__text_start..__text_end`) and `.rodata` (`__rodata_start..__rodata_end`) sections:
  - Nominal cycle (`HEALED=0`): **`4,300,654` bytes (~4.10 MiB)**.
  - Self-healing cycle (`HEALED=1`): **`5,758,019` bytes (~5.49 MiB)** (includes full post-repair re-hash of `.text`).
- **Physical healing**: on any divergence, temporarily clears `CR0.WP` under `cli`, copies clean bytes from the RO mirror, restores `CR0.WP=1`, serializes ICache/TLB (`mfence` + `cpuid` + CR3 reload), re-hashes the section to prove restoration, and logs a `HEAL` entry in `ExoLedger`.
- **Integrity sentinel**: `exo_phoenix_integrity_sentinel()` returns `TEXT_SENTINEL_MAGIC` (`0x5048_4F45_4E49_5837`, `"PHOENIX7"`).

---

## 5. Exception Recovery, `#NMI` & Post-Restore Reseed

- **Ring 0 fault survival (`recovery.rs`)**: on `#DE`, `#OF`, `#BR`, `#UD`, `#NP`, `#SS`, `#GP`, `#PF`, `#MF`, `#AC`, `#XM`, `#DF` or a Rust `panic!`, the kernel gives up the piece of work that it was doing, and everything else goes on:

  | The kernel worked for | What happens |
  |---|---|
  | a system call that can be made twice without harm (`stat`, `fsync`, `munmap`...) or that was about to wait | the program makes it again, and never knows |
  | any other system call | it fails with `EIO` |
  | a system call whose result was there already | the program gets it |
  | an interrupt, or an exception | the processor goes back to what was interrupted |
  | a thread of the kernel, or a processor with nothing to do | it starts again from its beginning |
  | `execve`, or a program whose registers were not all stored yet | the program is ended: nothing says how it could go on |
  | a program that was ending | its parent is told, what it had left to give back is lost |

  A program that brings the kernel to a fault four times in a row, less than a second apart, is ended. PID 1 never is.
- **What makes this possible**
  - *Locks* (`scheduler/sync/held.rs`). Each thread has the list of its locks in its record, out of reach of a stack that overflows. A lock is written down before it is taken, and once taken it holds the address of its entry (`libs/exo-spin`, `SpinLock`): whether a thread has it can be told between any two instructions. The places in the lines of those who wait are in the same list.
  - *The way back* (`exceptions/landing.rs`). Each interrupt and each exception leaves a `Landing`: what the processor had when it came. The registers of a system call are always at the top of the stack, and say when they are complete.
  - *The queues of threads* are made again from the threads themselves (`runqueue/again.rs`), and a change of thread that was under way is undone (`switch::undo_switch`).
  - *The door of the kernel* (`kernel_lock::settle`). A processor writes down what it is about to do there, so that it can be finished for it.
- **Damaged code** is repaired from the golden mirror before anybody runs it again. A hash for each page tells which one is right, the code or its copy; if neither is, the kernel halts. The clock of the first processor also compares one page each millisecond: damage is found within a second, even if it never brings a fault.
- **The kernel halts**, and says why, if a second fault comes during the recovery, if a thread meets twelve of them in a row, if code cannot be repaired, and on `#CP`, `#TS`, `#DB`, `#VE` and `#MC`.
- **Limits**: a few pages of memory may be lost each time. Data that a lock protects, other than the queues of threads, are taken as they are: a fault in the middle of a change can leave them wrong.
- **Evidence**: `scripts/qemu/run_phoenix_pure_injection.py` (chosen faults) and `scripts/qemu/run_fault_campaign.py` (faults at random, the same on Linux), both on the image that is delivered (QEMU TCG only).
- **Controlled resurrection test (`resurrection.rs`)**: `recover_kernel_a()` and its landing pad exist only in `EXOPHOENIX_RESCUE_TEST=1` builds. The landing pad halts the CPU: it does not restart Kernel A.
- **A processor that is stuck (`stall_watch.rs`)**
  - *Interrupts off.* The others soon wait for it to leave the kernel. After 500 ms without a sign of life, the first of them sends it an NMI, which `cli` does not mask: it only shows that the processor runs, and was not stopped with its virtual machine. If it is still in the same piece of work after as long again, a second NMI returns into `stalled_entry()`, and this work is given up as above. While it waits for a disk, it has 10 s. Long system calls make room every 2 ms, so they never come close.
  - *Interrupts on.* Its own timer sees that the same task has been in the kernel for 3 s without any progress.
  - Limit: on a machine with a single processor, nobody notices the first case (the boot log says so).
- **Hardware `#NMI` (`IST_NMI`)**: `do_nmi()` executes on a dedicated TSS `IST_NMI` stack.
- **Fault injection isolation**: `fault_inject/` and runtime landing-pad arming helpers are strictly gated behind `#[cfg(feature = "phoenix-fault-injection")]` — never compiled into default, `make release`, or `EXO_PROFILE=pure` binaries.
- **Post-restore crypto reseed (`PHOENIX_WAKE_ENTROPY`)**: `servers/crypto_server/src/dispatch.rs` implements the `PHOENIX_WAKE_ENTROPY` handler, gated on Ring 0-minted `IPC_SEND | IPC_MANAGE` capabilities and `sender_pid == 0`. Ring 3 spoofing attempts are rejected with `CRYPTO_ERR_CAP` and audited in `ExoLedger`.

---

## 6. Qualification Suite & Benchmarks (`F0`–`F10`)

Empirical results from [`docs/EXOPHOENIX_BENCHMARK.md`](../../docs/EXOPHOENIX_BENCHMARK.md) (archived raw French log in `docs/archive/BENCHMARK-EXOPHOENIX-KVM.md`, 2-pass `--release` build, `opt-level=3`, `lto=true`, `codegen-units=1`, Ed25519-signed, `-smp 4`, full BLAKE3 hashing of `4,300,654` B per switch):

### Execution Tiers

| Tier | Environment | Status / Verdict |
|---|---|---|
| **Tier 0 (`F0`/`S0`)** | `EXO_PROFILE=pure make release` | **PASS** — `0` `phoenix_inject_*`, `0` `fault_inject`, `0` `out 0xf4`, `0` `libc.so` |
| **Tier 1 (`F1`–`F9`)** | QEMU TCG `-smp 4` + Intel VT-d (`caching-mode=on`) + `edu` | **PASS=9 FAIL=0** (71 cycles, `VTD_UNITS=1`, `hw_dmar_fault_trapped=1`) |
| **Tier 2 (`F1`–`F9`)** | QEMU KVM `-cpu host -smp 4` + VT-d (`intremap=on,device-iotlb=on`) + **`SMAP=1 + SMEP=1 + KPTI`** | **PASS=9 FAIL=0** (71 cycles, `VTD_UNITS=1`, `hw_dmar_fault_trapped=1`, `COLD_RESPAWN` `73.7–169.0 ms`) |
| **Tier 3 (`F10`)** | Bare-metal x86_64 UEFI + VT-d + NVMe | Pending — see [`docs/HARDWARE_COMPATIBILITY.md`](../../docs/HARDWARE_COMPATIBILITY.md) |

### Tier 2 KVM+VT-d Performance Highlights (`make qemu-phoenix-kvm`)

| Metric | Value | Notes |
|---|---|---|
| `SOFT_FORCE` `S0_FREEZE_US` | min `314 µs` / med **`438 µs`** / p95 `557 µs` | 4-core SMP freeze |
| `SOFT_FORCE` `S0_FORGE_US` | min `7.6 ms` / med **`10.0 ms`** / p95 `12.4 ms` | Uncached 4.10 MiB BLAKE3 (bounded cost, **not** `O(1)`) |
| `SOFT_FORCE` `S0_TOTAL_US` | min `8.2 ms` / med **`10.6 ms`** / p95 `13.3 ms` | Nominal switch, asked for by a command (`~10–12 ms` KVM) |
| `SOFT_FORCE` `S1_TOTAL_US` | min `8.6 ms` / med **`12.2 ms`** / p95 `34.1 ms` | Full logical Stratum 1 SLA (hardware DPL 3) |
| `COLD_RESPAWN` (`F3` / `F5` / `F9`) | **`169.0 ms`** / **`73.7 ms`** / **`86.8 ms`** | Post-fault resurrection (`74–169 ms` KVM); TCP loopback reconvergence `~354 ms` |
| `F1c` Physical `.text` self-heal | `10.5 ms` forge / `12.0 ms` total | `HEALED=1`, `5,758,019` B hashed |
| `F2b` `CORR-33` stalled AP timeout | `100.4 ms` | `DEGRADED=1` (`0xDEAD_0001`) |
| `F4` FPU/SSE2/XMM integrity | `111,709,022` SIMD checks | `corrupted_bits = 0` across 10 switches |
| `F7` Real hardware VT-d DMAR fault | `edu` (`sid=0x0010`) blocked | Victim killed (`SIGKILL`), RAM intact |
| `F9` 50-cycle endurance | `2,068 ms` total | `pid_delta = 0`, `ledger_verified = 112` |

### Bare-Metal Certification Checklist (`F10`, Pending Physical Hardware)

From [`docs/HARDWARE_COMPATIBILITY.md`](../../docs/HARDWARE_COMPATIBILITY.md) (`BM-01`–`BM-06`):
- **`BM-01`**: Real UEFI boot via `exo-boot`, Invariant TSC verified, `MAX_CORES_RUNTIME <= 256` from ACPI MADT.
- **`BM-02`**: Real ACPI DMAR / Intel VT-d (`unit_count() >= 1`), NVMe & NIC default-deny, real DMAR fault trapped and victim killed.
- **`BM-03`** (blocked, the kernel does not support CET yet): Real Intel CET `#CP` trap logged into immutable `ExoLedger` P0 zone.
- **`BM-04`**: Real `PCIe FLR` on physical NVMe/NIC (`0` `#MC`, `0` Completer Abort, no premature `DmaLease` free).
- **`BM-05`**: Non-cooperative `cli; pause` deadlock broken by physical `#NMI` on `IST_NMI`; `S0_US <= 50 ms` and `S1_TOTAL_US <= 1 s` measured on physical TSC.
- **`BM-06`**: 100 consecutive ExoPhoenix cycles + 24 h soak with `0` frame/PID/FD leaks and `exo audit --verify-chain` 100% intact.
