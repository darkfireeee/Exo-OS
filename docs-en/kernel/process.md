# `process` — Process & Thread Management Subsystem

`kernel/src/process/` is **Layer 1.5** of the Exo-OS kernel. It manages PID/TID allocation, Process Control Blocks (`PCB`), per-process thread extensions (`ProcessThread`), lifecycle syscalls (`create`, `fork`, `exec`, `exit`, `wait`, `reap`), POSIX threads and TLS, POSIX signals, sessions/process groups, namespaces, and resource limits/cgroups.

---

## Architecture Rules

| Rule | Description |
|---|---|
| **Layer 1.5** | Depends on `memory/` (Layer 0) and `scheduler/` (Layer 1). Never imports `fs/` or `ipc/` directly (uses injected traits). |
| **PROC-01** | `exec()` loads executables exclusively via the abstract `ElfLoader` trait (`register_elf_loader`). |
| **PROC-02** | `PROCESS_WAKEUP_HANDLER` (`state/wakeup.rs`) implements `memory::DmaWakeupHandler`. |
| **PROC-03 / PROC-04** | POSIX signals live entirely in `process/signal/`. `signal_pending` is written by `process/signal/` and read by `scheduler/` (bit 8 of `TCB.sched_state`). |
| **PROC-05** | `ProcessThread` extension is kept within `<= 256` additional bytes. |
| **PROC-06** | Signal delivery occurs **only** on return to user space (`handle_pending_signals`). |
| **PROC-07** | Zombie reaping runs in a dedicated kernel thread (`lifecycle/reap.rs`). |
| **PROC-08** | `fork()` flushes the parent TLB before returning. |
| **PROC-09** | `namespace/` provides PID, mount, network, UTS, and user namespace isolation. |
| **PROC-10** | `dma_completion_result` lives in the scheduler TCB as `AtomicU8`. |

---

## Module Map (`kernel/src/process/`)

| Path | Role |
|---|---|
| `mod.rs` | Public façade, `ProcessInitParams`, `init()`, OOM hooks, `is_alive(pid)` |
| `auxv.rs` | ELF auxiliary vector (`auxv`) construction |
| `core/` | `pid.rs` (`Pid`, `Tid`, `PID_ALLOCATOR`, `TID_ALLOCATOR`), `pcb/` (`types.rs`, `pcb_impl.rs`, `file_table.rs`, `mod.rs`), `tcb.rs` (`ProcessThread`, `ThreadAddress`, `KSTACK_SIZE`), `registry.rs` (`PROCESS_REGISTRY`) |
| `lifecycle/` | `create.rs`, `fork.rs`, `exec.rs` (`ElfLoader`, `ExecError`, `load_elf_for_boot`), `exit.rs`, `wait.rs`, `reap.rs` (dedicated reaper kthread) |
| `thread/` | `creation.rs`, `join.rs`, `detach.rs`, `local_storage.rs` (TLS / `GS.base`), `pthread_compat.rs` |
| `signal/` | `default.rs` (`Signal`), `handler.rs`, `mask.rs`, `queue.rs`, `delivery.rs` (`send_signal_to_pid`, `handle_pending_signals`), `tcb.rs` |
| `state/` | `transitions.rs` (PCB state machine), `wakeup.rs` (`PROCESS_WAKEUP_HANDLER: DmaWakeupHandler`) |
| `group/` | `session.rs`, `pgrp.rs`, `job_control.rs` |
| `namespace/` | `pid_ns.rs`, `mount_ns.rs`, `net_ns.rs`, `uts_ns.rs`, `user_ns.rs` |
| `resource/` | `rlimit.rs`, `usage.rs`, `cgroup.rs` |

---

## Initialization Sequence (`process::init`)

```rust
pub struct ProcessInitParams {
    pub max_pids: usize,    // default: 32_768
    pub max_tids: usize,    // default: 131_072
    pub kstack_size: usize, // default: core::tcb::KSTACK_SIZE
}
pub unsafe fn init(params: &ProcessInitParams)
```

Called once from the BSP **after** `scheduler::init()` and before AP activation:

1. `core::pid::init(params.max_pids, params.max_tids)` — initialize PID/TID bitmap allocators.
2. `core::registry::init(params.max_pids)` — initialize `PROCESS_REGISTRY`.
3. `lifecycle::reap::init_reaper()` — start the dedicated zombie reaper kthread.
4. `register_with_oom()` — registers `oom_send_sigkill` and `oom_candidates` with `memory/` (scoring ignores PIDs `<= 1`, `Zombie`/`Dead`, and exiting processes; scores combine `brk_pages`, major/minor faults, thread count, and I/O bytes).
5. `state::wakeup::register_with_dma()` — installs `PROCESS_WAKEUP_HANDLER` as the DMA wakeup handler.
6. `resource::cgroup::init()` — idempotent cgroup initialization (root already prepared before run queues).

---

## Key Top-Level Re-exports & Helpers (`process/mod.rs`)

- **Core types & globals:** `ProcessControlBlock`, `ProcessFlags`, `ProcessState`, `Pid`, `Tid`, `PidAllocator`, `PID_ALLOCATOR`, `TID_ALLOCATOR`, `ProcessRegistry`, `PROCESS_REGISTRY`, `ProcessThread`, `ThreadAddress`
- **Exec:** `ElfLoader`, `ExecError`, `register_elf_loader`, `load_elf_for_boot`
- **Signals & DMA wakeup:** `handle_pending_signals`, `PROCESS_WAKEUP_HANDLER`, `register_with_dma`
- **Utilities:** `is_alive(pid: u32) -> bool` (checks `PROCESS_REGISTRY` presence; used by IRQ handler purge logic and watchdog)
