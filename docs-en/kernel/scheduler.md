# `scheduler` — Kernel Scheduler Subsystem

`kernel/src/scheduler/` is **Layer 1** of the Exo-OS kernel. It owns the `ThreadControlBlock` (TCB), per-CPU run queues, context switching (`switch_asm.s`), preemption/IRQ guards, lazy FPU state management, scheduling policies (CFS, RT, Deadline, Idle), SMP load balancing, timers, energy management (C-states/P-states), and blocking synchronization primitives.

---

## Architecture Rules & Lock Ordering

- **Layer 1:** Depends only on `memory/` (Layer 0). Never imports `process/`, `ipc/`, or `fs/`.
- **Global lock order:** **Memory (1) → Scheduler (2) → Security (3) → IPC (4) → FS (5)**.
  *(Note: older docs listed `scheduler < memory`, which conflicts with the canonical global ordering documented in `memory/mod.rs` and `ipc/mod.rs`.)*
- **Preemption & IRQ safety:** Use RAII guards `PreemptGuard` and `IrqGuard` (`core/preempt.rs`).
- **WaitQueue nodes:** Allocated from the `EmergencyPool` (Layer 0, pre-initialized before `scheduler::init()`).
- **Signal visibility:** `signal_pending` is read-only from `scheduler/`; it is written by `process/signal/` as bit 8 of `TCB.sched_state`.
- **Clock source (`SCHED-INIT-01`):** `SchedInitParams` no longer accepts `tsc_hz`; `scheduler::timer::clock` delegates to `ktime_get_ns()` (initialized via `time::time_init()` before `scheduler::init()`).

---

## Module Map (`kernel/src/scheduler/`)

| Path | Role |
|---|---|
| `mod.rs` | Public façade, `SchedInitParams`, `init()`, `init_ap()`, top-level re-exports |
| `core/` | `task.rs` (`ThreadControlBlock`, `SchedPolicy`, `Priority`, `CpuId`, `ThreadId`, `ProcessId`, `TaskState`), `switch.rs`, `preempt.rs`, `runqueue.rs`, `pick_next.rs`, `boot_idle.rs` |
| `asm/` | `switch_asm.s` (low-level register/MXCSR/CR3 context switch), `fast_path.s` (fast IRQ return) |
| `fpu/` | `lazy.rs` (`CR0.TS` / `#NM`), `save_restore.rs` (`XSAVE`/`XRSTOR`), `state.rs` (`FpuState`) |
| `policies/` | `cfs.rs` (Completely Fair Scheduler), `realtime.rs` (`FIFO`/`RR`), `deadline.rs` (EDF), `idle.rs` (idle loop) *(no `ai_guided.rs` exists in code)* |
| `smp/` | `placement.rs` (which processor runs a program), `affinity.rs`, `load_balance.rs`, `migration.rs`, `topology.rs` |
| `sync/` | `wait_queue.rs`, `mutex.rs`, `rwlock.rs`, `spinlock.rs`, `seqlock.rs`, `condvar.rs`, `barrier.rs`, `held.rs` |
| `timer/` | `clock.rs`, `tick.rs`, `hrtimer.rs`, `deadline_timer.rs`, `sleep.rs` (futex sleep hooks) |
| `energy/` | `c_states.rs`, `frequency.rs`, `power_profile.rs` |
| `stats/` | `per_cpu.rs`, `latency.rs` |

---

## `ThreadControlBlock` (256-Byte Canonical Layout)

Defined in `kernel/src/scheduler/core/task.rs` as `#[repr(C, align(64))]`, **exactly 256 bytes** (compile-time verified).

### Hardcoded / Critical Offsets

| Offset | Field | Access / Notes |
|---|---|---|
| `[8]` | `kstack_ptr` | Hardcoded in `asm/switch_asm.s` |
| `[24]` | `sched_state: AtomicU64` | ISR-safe compact bitfield (see below) |
| `[56]` | `cr3_phys` | Hardcoded in `asm/switch_asm.s` (KPTI switch) |
| `[92]` | `pid` | Direct `u32` process ID field |
| `[156]` | held kernel locks (`u32`) | `sync/held.rs`; read by ExoPhoenix before killing a faulting task |
| `[232]` | `fpu_state_ptr` | Read by ExoPhoenix / Kernel B |
| `[240]` | `rq_next` | Intrusive run-queue link (under run-queue spinlock) |
| `[248]` | `rq_prev` | Intrusive run-queue link (under run-queue spinlock) |

### `sched_state` (`AtomicU64`) Bit Layout

| Bits | Meaning |
|---|---|
| `[7:0]` | `TaskState` (`u8`) |
| `8` | `signal_pending` flag |
| `9` | `KTHREAD` flag |
| `10` | `FPU_LOADED` flag |
| `11` | `NEED_RESCHED` flag |
| `12` | `EXITING` flag |
| `13` | `IDLE` flag |
| `14` | `IN_RECLAIM` flag |
| `15` | `QUEUED` in a run queue |
| `[63:16]` | Reserved / extended scheduler flags |

### Priority & `SchedPolicy`

- `Priority(u8)`: `RT_MAX = 0`, `RT_MIN = 99`, `NORMAL_MAX = 100`, `NORMAL_DEFAULT = 120`, `NORMAL_MIN = 139`, `IDLE = 140`.
- `Priority::from_nice(-20..=+19)` maps to `100..=139` with Linux-compatible `cfs_weight()` table (`prio_to_weight[40]`).
- `SchedPolicy`: `Normal = 0`, `Batch = 1`, `Fifo = 2`, plus real-time/deadline/idle variants defined in `core/task.rs`.

---

## Initialization Sequence (`scheduler::init`)

```rust
pub struct SchedInitParams {
    pub nr_cpus: usize,
    pub nr_nodes: usize,
}
pub unsafe fn init(params: &SchedInitParams)
```

`nr_cpus` is clamped to `1..=core::preempt::MAX_CPUS` (`64`). Must run on the BSP **after** `memory::init()` and `time::time_init()`, and before AP activation:

1. `core::preempt::init()` — per-CPU preemption counters.
2. `core::runqueue::init_percpu(nr_cpus)` — per-CPU run queues.
3. `fpu::save_restore::init()` — detect `XSAVE` state size.
4. `fpu::lazy::init()` — set `CR0.TS = 1` on BSP (lazy FPU).
5. `timer::clock::init(0)` — delegates to `ktime_get_ns()`.
6. `timer::tick::init(nr_cpus)` — scheduler tick state (`HZ = 1000`).
7. `timer::hrtimer::init(nr_cpus)` — high-resolution timers.
8. `timer::deadline_timer::init(nr_cpus)` — EDF deadline timers.
   - **8b:** `arch::x86_64::apic::local_apic::init_scheduler_timer(VEC_IRQ_TIMER)`.
9. `sync::wait_queue::init()` — verifies `EmergencyPool` readiness.
   - **9b:** `timer::sleep::init_futex_hooks()` — registers blocking futex hooks in `memory::utils::futex_table`.
10. `energy::c_states::init(nr_cpus)` — C-state limits.
11. `smp::topology_init(nr_cpus, nr_nodes)` — CPU/NUMA topology.

Each AP then calls `unsafe fn init_ap(cpu_id: u32)`, which enables lazy FPU (`CR0.TS = 1`) and resets tick counters for that CPU.

---

## Key Top-Level Re-exports (`scheduler/mod.rs`)

- **Core scheduling:** `pick_next_task`, `run_queue`, `rq_init_percpu`, `context_switch`, `schedule_block`, `schedule_yield`, `block_current_thread`, `wake_enqueue`, `current_thread_raw`
- **Guards & timers:** `PreemptGuard`, `IrqGuard`, `monotonic_ns`, `scheduler_tick`
- **Types:** `ThreadControlBlock`, `ThreadId`, `ProcessId`, `CpuId`, `SchedPolicy`, `TaskState`

---

## Several processors

Programs run on every processor. Two rules keep code that was written for a single one correct:

- **One processor at a time in the kernel** (`arch/x86_64/smp/kernel_lock.rs`). The lock is taken by the entry stubs, from user mode or from `hlt`, and given back on the way out. It belongs to the processor: a switch between two tasks keeps it. It is fair. A processor that waits has its interrupts off, so it answers TLB shootdowns and freeze requests of ExoPhoenix from the waiting loop. The handlers of those requests, of NMIs and of machine errors never take it.
- **A process never leaves its processor** (`scheduler/smp/placement.rs`), chosen when it starts: the least busy one, and the first one for the servers. Two threads of the same process never run at the same time, so `munmap` or `exit_group` need nothing from the other processors.

`sched_getaffinity` gives the only processor of the process, so `available_parallelism()` is 1. `sched_setaffinity` refuses a mask without it.

A processor runs programs only if its `CR0.WP`, `CR4`, `EFER` and PAT are those of the first one (`smp/ready.rs`).

Not done: threads of one program on several processors, moving a running program, more than one processor in the kernel. `load_balance.rs` and `migration.rs` are not used.
