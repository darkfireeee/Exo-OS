# `scheduler_server` — Stratum 1 Scheduling Policy & RT Admission Server (Endpoint `8`)

> **Source of truth:** `servers/scheduler_server/src/{lib,main,protocol,policy_advisor,realtime_admit,thread_table,stats_collector}.rs`, `kernel/src/syscall/handlers/sched.rs`, `kernel/src/scheduler/core/task.rs`, `kernel/src/security/ipc_policy.rs`, and `servers/init_server/src/{service_table,main}.rs`.

`scheduler_server` (`exo-scheduler-server`, `#![no_std]`, zero heap allocation) runs in hardware Ring 3 (DPL 3, logical Stratum 1, ExoPhoenix Stratum 2 `TransientAsync`, `critical: false`) on canonical endpoint `8` (`SERVER_ENDPOINT_ID = 8`) and mediates scheduling classes, `nice` priorities, bounded real-time utilization budgets, CPU affinity masks, and per-thread telemetry in lockstep with Ring 0 scheduling syscalls:

1. **Zero-Trust Confinement, Stale-Payload Scrubbing & Bounded Replies** (`protocol.rs`, `lib.rs`, `main.rs`): zeroes `SchedulerRequest` before every `SYS_IPC_RECV`, slices incoming payloads to kernel-reported bytes (`rc - IPC_HEADER_SIZE`), uses checked integer decoding (`checked_add`), rejects `sender_pid == 0` (`EACCES`), blocks `EXO_RESTRICT_SANDBOX_FULL` on **all** opcodes including `SCHED_MSG_HEARTBEAT`, blocks `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes, replaces blocking `send_reply` with bit-1-safe `ipc_send_timeout_flags(12)`, exits with code `127` if endpoint registration fails, and installs `ring1_panic_exit_handler!` so `init_server` respawns `scheduler_server` on panic.
2. **Cross-PID Anti-Hijack & Privilege Alignment with Ring 0** (`lib.rs`, `thread_table.rs`): because `scheduler_server` runs with root credentials (`euid == 0`), Ring 0 `sys_setpriority` / `sys_sched_setscheduler` / `sys_sched_setaffinity` treat it as privileged (`caller_priv == true`). `scheduler_server` enforces strict caller-side isolation before any Ring 0 syscall:
   - Non-supervisors may ONLY register or manage `tid == 0 || tid == sender_pid` (`EPERM` on any foreign `tid`, preventing cross-PID priority/affinity DoS against `init_server`, `ipc_router`, or peer processes).
   - Non-RT-privileged callers cannot set negative `nice < 0` or raise priority (`profile.nice < existing.nice`), matching Ring 0 `sys_setpriority` (`EPERM`).
   - Core control-plane PIDs (`pid <= 2`, `self_pid`, or `SVC_INIT_SERVER | SVC_IPC_BROKER | SVC_SCHEDULER_SERVER | SVC_EXO_SHIELD`) are protected from tampering by non-init peers (`EPERM`).
   - Rejects invalid `raw_class` (`EINVAL`, no silent fallback to `Cfs`) and rejects `affinity_mask == 0` on `SCHED_MSG_SET_AFFINITY` (`EINVAL`, matching Ring 0 `sys_sched_setaffinity`).
   - Synchronizes `SCHED_MSG_THREAD_REGISTER` with Ring 0 (`apply_policy` + `apply_priority` + optional `apply_affinity`) and routes `SCHED_MSG_SET_PRIORITY` on `Realtime` threads to `apply_policy` (`SCHED_RR` `1..=98`) while rejecting nice updates on `Deadline` (`EINVAL`). A `Deadline` thread runs as `SCHED_RR` 99, before every `Realtime` one (`1..=98`): its time is what the admission control has accepted.
3. **Real-Time Admission Hardening & Anti-Bypass** (`realtime_admit.rs`, `lib.rs`): enforces the `950_000 ppm` (95%) global cap across `MAX_RT_THREADS = 32` using ceiling division (`.div_ceil(period_us).max(1)`) so tiny budgets cannot truncate to `0 ppm`; forbids direct unbudgeted RT creation via `SCHED_MSG_THREAD_REGISTER`; blocks RT admission/policy grants to confined targets (`EXO_RESTRICT_SANDBOX_FULL | EXO_RESTRICT_NO_RING1_CRITICAL_IPC`, matching `device_server` and Ring 0 `sys_pci_claim`); restores any previously valid `RtSnapshot` if `SCHED_MSG_SET_POLICY` fails in Ring 0; and requires `SCHED_MSG_REALTIME_RELEASE` / `SCHED_MSG_THREAD_UNREGISTER` to demote active RT threads back to `Cfs` in Ring 0 before freeing utilization.
4. **Full Thread Lifecycle & Supervisor Observability** (`thread_table.rs`, `stats_collector.rs`, `lib.rs`): caps non-supervisor registrations at `MAX_THREADS_PER_PID = 8` (global `MAX_THREADS = 128`), adds `SCHED_MSG_THREAD_UNREGISTER (9)` to reclaim `ThreadTable`, `RealtimeAdmission`, and `StatsCollector` slots (allowing supervisors `InitServer` / `ExoShield` to clean up dead `ESRCH` processes without leaking slots or RT budget), and adds supervisor-only `SCHED_MSG_STATS (10)`.

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/scheduler_server/src/lib.rs` | Public `#![no_std]` library crate exposing `SchedulerOps`, `KernelSchedulerOps`, `SchedParam`, `posix_policy_and_param()`, `SchedulerStatsSnapshot`, `SchedulerService`, ACL helpers (`is_init_authority`, `is_supervisor`, `is_protected_pid`, `is_target_confined`, `is_rt_privileged`), and `dispatch_request_with()` (imported directly by `tests/ring1-unit`). |
| `servers/scheduler_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), endpoint `8` registration (`exit_failed` code `127`), single-threaded `UnsafeCell` service owner, IPC dispatch loop, and `ring1_panic_exit_handler!`. |
| `servers/scheduler_server/src/protocol.rs` | Canonical constants (`SERVER_ENDPOINT_ID = 8`, opcodes `0..=10`, `IPC_RECV_TIMEOUT_MS = 5_000`, `IPC_REPLY_TIMEOUT_MS = 12`), compile-time layout assertions (`SchedulerRequest = 200 B`, `SchedulerReply = 64 B`), `current_pid()`, stale-scrubbing `recv_request()`, bit-1-safe `send_reply()`, and checked payload readers. |
| `servers/scheduler_server/src/policy_advisor.rs` | `SchedulingClass` (`Cfs = 0`, `Batch = 1`, `Idle = 2`, `Realtime = 3`, `Deadline = 4`), `NICE_MIN = -20`, `NICE_MAX = 19`, deterministic weight and latency-quantum advisor. |
| `servers/scheduler_server/src/realtime_admit.rs` | Bounded RT admission (`MAX_RT_THREADS = 32`, `UTILIZATION_LIMIT_PPM = 950_000`) with ceiling-division accounting and `restore()` rollback support. |
| `servers/scheduler_server/src/thread_table.rs` | Fixed-capacity thread registry (`MAX_THREADS = 128`, `MAX_THREADS_PER_PID = 8`), `can_register()` pre-check, `RegisterParams`, `unregister()`, and strict non-zero affinity updates. |
| `servers/scheduler_server/src/stats_collector.rs` | Per-thread telemetry (`MAX_STATS = 128`) tracking yields, policy/priority/affinity update counts, last kernel error, and `remove()` reclamation. |

---

## 2. Cross-Module Boundary (Code Truth)

| Peer / Layer | Direction & Exact Contract |
| :--- | :--- |
| **Ring 0 Scheduler Syscalls (`kernel/src/syscall/handlers/sched.rs`)** | Invokes `SYS_SETPRIORITY (PRIO_PROCESS = 0)`, `SYS_SCHED_SETSCHEDULER` (`0=OTHER, 2=RR [1..=99], 3=BATCH, 5=IDLE, 6=DEADLINE`), and `SYS_SCHED_SETAFFINITY (cpusetsize = 8)`. |
| **IPC Policy (`ipc_policy.rs` / `exocordon.rs`)** | `SchedulerServer` (`ServiceClass::SchedulerServer = 7`, endpoint `8`) has 2 direct bidirectional ExoCordon edges: `InitServer <-> SchedulerServer` and `ExoShield <-> SchedulerServer`. Direct `Exosh <-> SchedulerServer` IPC is blocked by Ring 0 (`FIX-03`). |
| **Supervision & ExoPhoenix (`init_server`, `exo_shield`)** | Registered in `service_table.rs` (`requires: ["ipc_router", "memory_server"]`, `critical: false`, optional dep of `exo_shield`). Excluded from Stratum 1 `PrepareIsolation` (`subscription.rs`) and respawned asynchronously in `STRATE2_RESPAWN` (`init_server/src/main.rs`). |
| **Compliance (`tests/exo-compliance`)** | `VAR-16` probes unauthorized Ring 3 control IPC on `scheduler_server` (`msg_type = 2`), expecting rejection (`status < 0`). |

---

## 3. IPC Wire Protocol

Requests use the `200`-byte `SchedulerRequest` envelope (`[sender_pid: u32, msg_type: u32, payload: [u8; 192]]`); replies use the `64`-byte `SchedulerReply` (`[status: i64, handle: u64, value0: u64, value1: u64, flags: u32, _pad: [u8; 28]]`).

Global Zero-Trust gate (applied before opcode dispatch):
- `sender_pid == 0` -> `EACCES`
- `EXO_RESTRICT_SANDBOX_FULL` -> `EPERM` (including `SCHED_MSG_HEARTBEAT`)
- `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` -> `EPERM` on all opcodes except `SCHED_MSG_HEARTBEAT`

| Opcode | Name | Payload Layout (LE) | Authorization & Semantics |
| :---: | :--- | :--- | :--- |
| `0` | `SCHED_MSG_HEARTBEAT` | `0 B` | Any non-sandboxed caller. Reply: `handle = self_pid`, `value0 = 8`, `value1 = active_threads`, `flags = total_utilization_ppm`. |
| `1` | `SCHED_MSG_THREAD_REGISTER` | `tid:u32, nice:i32, class:u32, _pad:u32, affinity:u64, flags:u32` (`28 B`) | Self (`tid == 0 \|\| tid == sender_pid`) or supervisor (non-init supervisor blocked on protected PIDs). Rejects invalid `class` (`EINVAL`), direct `Realtime`/`Deadline` (`EPERM`/`EINVAL`), and unprivileged priority escalation (`EPERM`). Applies policy/priority/(optional affinity) in Ring 0 before committing state. |
| `2` | `SCHED_MSG_SET_PRIORITY` | `tid:u32, nice:i32, latency_hint:u32` (`12 B`) | Owner or supervisor. Blocks unprivileged `nice < 0` or `nice < existing.nice` (`EPERM`). Routes `Cfs`/`Batch`/`Idle` to `SYS_SETPRIORITY`, `Realtime` to `SYS_SCHED_SETSCHEDULER` (RT-privileged only), and rejects `Deadline` (`EINVAL`). |
| `3` | `SCHED_MSG_SET_POLICY` | `tid:u32, class:u32, nice:i32, runtime_us:u32, period_us:u32, flags:u32` (`24 B`) | Owner or supervisor. `Realtime`/`Deadline` require `is_rt_privileged`, an unconfined target (`!is_target_confined`), and a valid `RealtimeAdmission` budget (`<= 950_000 ppm`). Restores prior `RtSnapshot` (or prior Ring 0 policy) on syscall error. |
| `4` | `SCHED_MSG_SET_AFFINITY` | `tid:u32, _pad:u32, affinity_mask:u64` (`16 B`) | Owner or supervisor. Rejects `affinity_mask == 0` (`EINVAL`). Calls `SYS_SCHED_SETAFFINITY` before updating state. |
| `5` | `SCHED_MSG_YIELD` | `tid:u32` (`4 B`) | Owner only (`EPERM`). Increments `yield_count` in `StatsCollector`. |
| `6` | `SCHED_MSG_GET_STAT` | `tid:u32` (`4 B`) | Owner or supervisor (`InitServer`, `ExoShield`). Returns packed PID/TID, yields/weight, RT budget or affinity/error, and update counters. |
| `7` | `SCHED_MSG_REALTIME_ADMIT` | `tid:u32, runtime_us:u32, period_us:u32` (`12 B`) | Owner or supervisor with `is_rt_privileged` on an unconfined target (`!is_target_confined`). Admits/updates ceiling-rounded RT utilization budget (`EBUSY` if `> 950_000 ppm`, `ENOSPC` if `> 32` RT threads). |
| `8` | `SCHED_MSG_REALTIME_RELEASE` | `tid:u32` (`4 B`) | Owner or supervisor. Demotes active `Realtime`/`Deadline` threads back to `Cfs` in Ring 0 before freeing utilization (supervisors tolerate `ESRCH`/`ENOENT` for dead threads). |
| `9` | `SCHED_MSG_THREAD_UNREGISTER` | `tid:u32` (`4 B`) | Owner or supervisor. Demotes active RT threads to `Cfs` (supervisors tolerate `ESRCH`/`ENOENT`), releases RT budget, and frees `ThreadTable` and `StatsCollector` slots. |
| `10` | `SCHED_MSG_STATS` | `0 B` | Supervisors (`InitServer`, `ExoShield`) only (`EPERM`). Reply: `handle = active_threads`, `value0 = (rt_threads << 32) \| total_utilization_ppm`, `value1 = stats_entries`, `flags = denied_requests`. |

---

## 4. Security & Correctness Invariants

1. **No Cross-PID Root Confused Deputy**: Non-supervisors can never register or mutate a foreign `tid`, and non-init supervisors cannot mutate protected control-plane services (`pid <= 2`, `self_pid`, `InitServer`, `IpcBroker`, `SchedulerServer`, `ExoShield`).
2. **No Nice / RT Privilege Escalation**: Unprivileged callers cannot request negative `nice`, raise priority above their current `nice`, or enter `Realtime`/`Deadline`.
3. **No RT Utilization Cap Bypass**: Ceiling division eliminates `0 ppm` rounding, `THREAD_REGISTER` blocks unbudgeted RT creation, `REALTIME_RELEASE`/`THREAD_UNREGISTER` demote active RT threads in Ring 0 before releasing budget, and Ring 0 failures restore the previous `RtSnapshot`.
4. **Zero Resource Leaks**: Per-PID quota (`MAX_THREADS_PER_PID = 8`) prevents single-process table exhaustion, and `SCHED_MSG_THREAD_UNREGISTER` frees `ThreadTable`, `RealtimeAdmission`, and `StatsCollector` slots atomically.
5. **Non-Deadlocking, Respawn-Safe Runtime**: All replies use bit-1-safe bounded timeouts (`12 ms`), registration failure exits with code `127`, and panics invoke `ring1_panic_exit_handler!`.

---

## 5. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-scheduler-server crate with deterministic SchedulerOps mock)
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-scheduler-server --target x86_64-exo-userspace.json --offline \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# SAFETY contract audit & Semgrep rules
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i scheduler_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/scheduler_server
```
