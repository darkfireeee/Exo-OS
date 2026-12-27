# `process` — Process & Thread Management Subsystem

`kernel/src/process/` is **Layer 1.5** of the Exo-OS kernel. It manages PID/TID allocation, Process Control Blocks (`PCB`), per-process thread extensions (`ProcessThread`), lifecycle syscalls (`create`, `fork`, `exec`, `exit`, `wait`, `reap`), POSIX threads and TLS, POSIX signals, sessions and process groups.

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
| **PROC-10** | `dma_completion_result` lives in the scheduler TCB as `AtomicU8`. |

---

## Module Map (`kernel/src/process/`)

| Path | Role |
|---|---|
| `mod.rs` | Public façade, `ProcessInitParams`, `init()`, OOM hooks, `is_alive(pid)` |
| `auxv.rs` | ELF auxiliary vector (`auxv`) construction |
| `core/` | `pid.rs` (`Pid`, `Tid`, `PID_ALLOCATOR`, `TID_ALLOCATOR`), `pcb/` (`types.rs`, `pcb_impl.rs`, `file_table.rs`, `mod.rs`), `tcb.rs` (`ProcessThread`, `ThreadAddress`, `KSTACK_SIZE`), `registry.rs` (`PROCESS_REGISTRY`) |
| `lifecycle/` | `create.rs`, `fork.rs`, `exec.rs` (`ElfLoader`, `ExecError`, `load_elf_for_boot`), `exit.rs`, `wait.rs`, `reap.rs` (dedicated reaper kthread) |
| `thread/` | `creation.rs`. A program joins its threads by itself, with the word that `CLONE_CHILD_CLEARTID` clears |
| `signal/` | `default.rs` (`Signal`), `handler.rs`, `mask.rs`, `queue.rs`, `delivery.rs` (`send_signal_to_pid`, `handle_pending_signals`), `tcb.rs` |
| `state/` | `wakeup.rs` (`PROCESS_WAKEUP_HANDLER: DmaWakeupHandler`) |

---

## Initialization Sequence (`process::init`)

```rust
pub struct ProcessInitParams {
    pub max_pids: usize,    // default: 32_768
    pub max_tids: usize,    // default: 131_072
}
pub unsafe fn init(params: &ProcessInitParams)
```

Called once from the BSP **after** `scheduler::init()` and before AP activation:

1. `core::pid::init(params.max_pids, params.max_tids)` — initialize PID/TID bitmap allocators.
2. `core::registry::init(params.max_pids)` — initialize `PROCESS_REGISTRY`.
3. `lifecycle::reap::init_reaper()` — start the dedicated zombie reaper kthread.
4. `state::wakeup::register_with_dma()` — installs `PROCESS_WAKEUP_HANDLER` as the DMA wakeup handler.

---

## Signals

- **One queue for each thread (`signal/queue.rs`)**, with who has sent each signal and why. Signals 1 to 31 wait once each, the others in their order, 64 in all: one more is refused (`EAGAIN`). `SIGKILL` and `SIGSTOP` come before all the others: a program that sends itself signals without end is ended all the same.
- A signal for a process goes to one of its threads that does not block it. `sigwait`, `signalfd` and `sigpending` look at all the threads.
- `SIG_DFL` is the default action of *this* signal (`SIGCHLD` does nothing, `SIGTSTP` stops). An ignored signal that waits already is forgotten.
- A call that a signal has cut begins again if no handler runs, or when one that has `SA_RESTART` comes back (`dispatch/signals.rs::may_begin_again` says which calls).
- `execve` keeps the signals that wait: one of them may be the order to end.
- A fault gives its address to the handler (`si_addr`). If the program blocks or ignores the signal, it ends, and its parent is told the true reason.

## The end of threads and processes

- `end_the_other_threads` tells each thread to end as soon as it leaves what it does, for an `execve`, an `exit_group` or a deadly signal. Only the last two end the process.
- A dead process gives its memory back at once, and the stacks of its threads as soon as no processor uses them. Until its parent has asked, only its number, its status and its time are left.
- A parent that ignores `SIGCHLD` or has `SA_NOCLDWAIT` has nobody to wait for. A child that has asked for it (`PR_SET_PDEATHSIG`) is told that its parent has ended.
- `waitid` waits for what it is asked (`WEXITED`, `WSTOPPED`, `WCONTINUED`), and only looks with `WNOWAIT`.

## How many (`oom.rs::may_create_thread`)

A user who has 256 threads or more stops first: 512 numbers and a quarter of the memory are left to those who have few, 128 numbers to the services. A fork bomb of one user does not keep another one from starting a program.

---

## Key Top-Level Re-exports & Helpers (`process/mod.rs`)

- **Core types & globals:** `ProcessControlBlock`, `ProcessFlags`, `ProcessState`, `Pid`, `Tid`, `PidAllocator`, `PID_ALLOCATOR`, `TID_ALLOCATOR`, `ProcessRegistry`, `PROCESS_REGISTRY`, `ProcessThread`, `ThreadAddress`
- **Exec:** `ElfLoader`, `ExecError`, `register_elf_loader`, `load_elf_for_boot`
- **Signals & DMA wakeup:** `handle_pending_signals`, `PROCESS_WAKEUP_HANDLER`, `register_with_dma`
- **Utilities:** `is_alive(pid: u32) -> bool` (checks `PROCESS_REGISTRY` presence; used by IRQ handler purge logic and watchdog)
