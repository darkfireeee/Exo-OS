# `scheduler` — Kernel Scheduler Subsystem

`kernel/src/scheduler/` is **Layer 1** of the Exo-OS kernel. It owns the `ThreadControlBlock` (TCB), per-CPU run queues, context switching (`switch_asm.s`), preemption/IRQ guards, lazy FPU state management, scheduling policies (fair share, real time), SMP load balancing, timers, and blocking synchronization primitives.

---

## Architecture Rules & Lock Ordering

- **Layer 1:** Depends only on `memory/` (Layer 0). Never imports `process/`, `ipc/`, or `fs/`.
- **Global lock order:** **Memory (1) → Scheduler (2) → Security (3) → IPC (4) → FS (5)**.
  *(Note: older docs listed `scheduler < memory`, which conflicts with the canonical global ordering documented in `memory/mod.rs` and `ipc/mod.rs`.)*
- **Preemption & IRQ safety:** Use RAII guards `PreemptGuard` and `IrqGuard` (`core/preempt.rs`).
- **Wait queues (`sync/wait_queue.rs`):** the place of a thread that waits is on its own kernel stack, and the thread takes it away itself, whatever has woken it (the event, a signal, the order to end). No table can be full, and nothing is left of a thread that is gone.
- **Signal visibility:** `signal_pending` is read-only from `scheduler/`; it is written by `process/signal/` as bit 8 of `TCB.sched_state`.
- **Clock source (`SCHED-INIT-01`):** `scheduler::timer::clock` delegates to `ktime_get_ns()` (initialized via `time::time_init()` before `scheduler::init()`).

---

## Module Map (`kernel/src/scheduler/`)

| Path | Role |
|---|---|
| `mod.rs` | Public façade, `init()`, `init_ap()`, top-level re-exports |
| `core/` | `task.rs` (`ThreadControlBlock`, `SchedPolicy`, `Priority`, `CpuId`, `ThreadId`, `ProcessId`, `TaskState`), `switch.rs` (the switch) with `switch/` (who runs now, who comes next, who waits), `preempt.rs`, `runqueue/`, `pick_next.rs`, `boot_idle.rs` |
| `asm/` | `switch_asm.s` (low-level register/MXCSR/CR3 context switch) |
| `fpu/` | `lazy.rs` (`CR0.TS` / `#NM`), `save_restore.rs` (`XSAVE`/`XRSTOR`), `state.rs` (`FpuState`) |
| `policies/` | `cfs.rs` (Completely Fair Scheduler), `realtime.rs` (`FIFO`/`RR`), `idle.rs` |
| `smp/` | `placement.rs` (which processor runs a program, and when it changes), `affinity.rs`, `topology.rs` |
| `sync/` | `wait_queue.rs`, `spinlock.rs`, `held.rs` |
| `timer/` | `clock.rs`, `tick.rs`, `hrtimer.rs`, `sleep.rs` (futex sleep hooks) |
| `stats/` | `per_cpu.rs` |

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
| `[40]` | `held_end` | End of its list of locks while it does not run (`sync/held.rs`), for the recovery after a fault |
| `[104]` | `landing` | Where to go back if its work is given up, while it does not run |
| `[112]` | `faults` | Faults of the kernel while it worked for this thread: how many in a row, and when |
| `[232]` | `fpu_state_ptr` | Read by ExoPhoenix |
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
- `SchedPolicy`: `Normal`, `Batch` and `Idle` share the processor by their weight (`ThreadControlBlock::weight`); `Fifo` and `RoundRobin` have a fixed priority. `SCHED_IDLE` has the weight 3 whatever its `nice`, which it keeps for later: it runs last, but it runs. `SCHED_DEADLINE` is refused (`EINVAL`): no call could give it a time to keep.
- **Who may change it.** `setpriority`, `sched_setscheduler`, `sched_setparam` and `sched_setaffinity` follow the rule of `kill` (`handlers/signal.rs::may_act_on`), then ask for the same user. A program that did not come with the system only changes those of its own command. A thread that waits in a queue leaves it before the change and comes back where it now belongs.
- **Time used.** `run_time_acc` is the time that a thread has had: `CLOCK_PROCESS_CPUTIME_ID`, `CLOCK_THREAD_CPUTIME_ID` and `times()` are made from it.

---

## Initialization Sequence (`scheduler::init`)

```rust
pub unsafe fn init(nr_cpus: usize)
```

`nr_cpus` is clamped to `1..=core::preempt::MAX_CPUS`. Must run on the BSP **after** `memory::init()` and `time::time_init()`, and before AP activation:

1. `core::preempt::init()` — per-CPU preemption counters.
2. `core::runqueue::init_percpu(nr_cpus)` — per-CPU run queues.
3. `fpu::save_restore::init()` — detect `XSAVE` state size.
4. `fpu::lazy::init()` — set `CR0.TS = 1` on BSP (lazy FPU).
5. `timer::clock::init(0)` — delegates to `ktime_get_ns()`.
6. `timer::hrtimer::init(nr_cpus)` — high-resolution timers, then `init_scheduler_timer(VEC_IRQ_TIMER)`.
7. `timer::sleep::init_futex_hooks()` — registers blocking futex hooks in `memory::utils::futex_table`.
8. `smp::topology_init(nr_cpus)` — how many processors there are.

Each AP then calls `unsafe fn init_ap(cpu_id: u32)`, which enables lazy FPU (`CR0.TS = 1`) and resets tick counters for that CPU.

---

## Key Top-Level Re-exports (`scheduler/mod.rs`)

- **Core scheduling:** `pick_next_task`, `run_queue`, `rq_init_percpu`, `context_switch`, `schedule_block`, `schedule_yield`, `block_current_thread`, `wake_enqueue`, `current_thread_raw`
- **Guards & timers:** `PreemptGuard`, `IrqGuard`, `monotonic_ns`, `own_tick`, `rest_of_tick`
- **Types:** `ThreadControlBlock`, `ThreadId`, `ProcessId`, `CpuId`, `SchedPolicy`, `TaskState`

---

## Several processors

Programs run on every processor. The kernel was written for a single one, and one lock keeps that code correct (`arch/x86_64/smp/kernel_lock.rs`). A processor takes it in one of two ways:

- **Alone.** Nobody else is in the kernel. This is how all the code runs that expects nothing to change until it sleeps.
- **Together** (`share`). Several processors are in the kernel, but never with one that wants to be alone. This is only for work that was read for it, piece by piece. Each piece only has to get on with the others of the list:
  - a new page, of zeros or of the file of a program, and the copy of a page after a `fork` (`arch/x86_64/together.rs`);
  - `mmap`, `munmap`, `mprotect` and `brk` of a program that has no other thread running (`syscall/together/memory.rs`);
  - `read`, `write`, `pread64` and `pwrite64` of files that are in the cache, of pipes and of local sockets, and `close` of a file that was only read (`files.rs`);
  - `open` to read, `stat`, `access` and their family, for folders and files that are in the cache (`names.rs`);
  - `fork` of a program that has no other thread running (`fork.rs`);
  - messages to and from servers (`messages.rs`), and the bytes of network sockets (`net.rs`).

One that is alone can also let the others in for a piece of its work (`with_others`): giving back what an ordinary program had when it ends, the former memory of an `execve`, and waiting for the disk. It is alone again afterwards.

What keeps this safe:

- Before it sleeps, such a piece of work goes on alone (`be_alone`), then looks again at what it was about to wait for. So a change of task or a TLB shootdown never happens together: `must_be_alone` stops the machine if it does.
- Whatever is out of the ordinary starts again alone: a wrong address, a file or a folder that is only on the disk, a file to be made or changed, a question to a person. Until then, nothing has changed: `fs_bridge::only_alone` is asked first.
- **A tick of the clock** counts the time of its own thread without the lock (`scheduler/timer/tick.rs`). It only takes it if a thread has to wake, move or give its place. A processor with nothing to do does not take it either, unless somebody waits (`runqueue::waiting`).
- Threads are woken one at a time (`scheduler/timer/sleep.rs`), and the place in an opened file is moved by one thread at a time.
- The lock belongs to the processor: a switch between two tasks keeps it. It is fair: processors enter in the order in which they came.
- It is taken by the entry stubs of interrupts and exceptions, from user mode or from `hlt`, and given back on the way out. Page faults, the clock and the requests to reschedule take it themselves, if they need it. The handlers of TLB shootdowns, of freeze requests of ExoPhoenix, of NMIs and of machine errors never take it.
- A processor that waits has its interrupts off, so it answers TLB shootdowns and freeze requests of ExoPhoenix from the waiting loop.

A system call takes the lock late, and gives it back early (`syscall/dispatch`). Its number and its rights are checked before: this only uses counters and locks of their own. The end of the call is noted after, unless a signal or another program waits. The calls that only look at their own program or at the clock never take it (`try_without_lock`): `getpid` and the like, `clock_gettime`, `getcpu`. They store their result at the address of the program itself (`arch/x86_64/user_store.rs`). If anything is wrong, they start again with the lock.

**Long calls make room.** A system call runs with interrupts off. One that works on hundreds of megabytes stops every 2 ms, between two pieces, and lets in the interrupts, the other processors, and the thread that has had less than it (`make_room`, `scheduler/core/switch/room.rs`): reads of `/dev/zero` and `/dev/urandom`, `munmap`, `madvise` and `brk` that give memory back, the end of a program and the old memory of an `execve`, large reads, the content of a file that `open` brings from the disk, and saves. Three rules:

- Only the code that asks for it is interrupted, never a function that others call for something else: what the caller has looked at may have changed. The copy of a file by `mmap` stays in one piece, since instructions must be the ones that were checked.
- It does nothing if the thread has a lock, except those that others wait for by sleeping (`TaskLock`).
- While a program gives its memory back, nobody is killed because memory is missing (`process/oom.rs::give_back`).

**The time of a thread** is counted at each tick and at each switch, and one count costs 50 ms at most. More is a processor that was stopped from outside: a virtual machine whose host sleeps. A thread that is still the one that has had the least goes on at the end of its turn.

A thread goes where it waits the least (`scheduler/smp/placement.rs`), and only changes while it does not run:

- a new one goes to the least busy processor, beside others of its program or not;
- as it wakes, it goes elsewhere if somebody else has its processor and another one does nothing;
- a processor with nothing left to do takes a program that waits for another one, and so does one with two tasks fewer, every 64 ms;
- a server goes to the processor of the program that asks it something, if nobody else waits there, and finishes before this program goes on.

Each processor counts the time from its own start, so the turn of a thread is converted when it moves. `sched_setaffinity` is obeyed: before it returns for the caller, and at once or at the next wake-up for another thread. Children and threads inherit it. The drivers and the threads of the kernel stay on the first processor.

A processor runs programs only if its `CR0.WP`, `CR4`, `EFER` and PAT are those of the first one (`smp/ready.rs`).

Not done: a change of task, `exec`, the last steps of the end of a program, making, renaming and removing files still work one processor at a time.
