# `init_server` — PID 1 Stratum 1 Service Supervisor (Endpoint `1`)

> **Source of truth:** `servers/init_server/src/{lib,main,boot_info,boot_sequence,dependency,isolation,log,phx03,protocol,service,service_manager,service_table,sigchld_handler,supervisor,watchdog}.rs`, `kernel/src/exophoenix/handoff.rs`, `tools/check_service_order.py`, and `tools/check_phoenix_strata.py`.

`init_server` (`exo-init-server`, `#![no_std]`, zero heap allocation) is the root userspace process (PID 1) executing in hardware Ring 3 (DPL 3, logical Stratum 1) on canonical endpoint `1`. It owns:

1. **Boot validation & signal setup** (`boot_info.rs`, `sigchld_handler.rs`): validates kernel-provided `BootInfo` (magic, version, zero padding/reserved fields, CPU count, heap bounds, IPC broker `CapToken`), registers endpoint `1`, and installs `SIGCHLD`, `SIGTERM` (stop the machine) and `SIGINT` (restart it) handlers with `SA_RESTORER` and `sigsetsize = 8`.
2. **PHX-03 boot-time BLAKE3 binary sealing** (`phx03.rs`, `boot_sequence.rs`): reads each tracked Stratum 1 ELF64-LE binary from ExoFS **before first launch at boot**, verifies its ELF64 header (`\x7fELF`, class 64, little-endian, `>= 64` bytes), seals its 32-byte BLAKE3 digest in `Phx03Manifest` (8 slots: `ipc_router`, `memory_server`, `vfs_server`, `crypto_server`, `device_server`, `fb_server`, `init_server`, `exo_shield`), and enforces an exact match on every subsequent respawn (`start_service()` and `execute_cold_respawn_phoenix()`).
3. **Parallel wave boot & dependency DAG** (`service_table.rs`, `dependency.rs`, `boot_sequence.rs`): boots the 20 canonical services in dependency waves (with `exo_shield` strictly preceding `exosh`, CI-checked by `tools/check_service_order.py`).
4. **Supervision, exponential backoff & dead-PID cleanup** (`service.rs`, `supervisor.rs`, `watchdog.rs`, `main.rs`): unconditionally reaps zombies via `wait4(-1, WNOHANG)` each loop iteration, runs a 3-strike liveness watchdog (`InitWatchdog`), escalates rapid-crash restart backoff across `2 -> 4 -> 8 -> 16 -> 32` ticks (resetting to `1` after `SERVICE_STABLE_MS = 5_000` ms), performs graceful `SIGTERM` -> `SIGKILL` shutdown in `stop_service()` before re-spawning in `restart_service()`, and emits non-blocking zero-reply `IPC_MSG_UNREGISTER(dead_pid)` notifications to `ipc_router` (endpoint `2`).
5. **Authenticated control plane & ExoPhoenix recovery** (`protocol.rs`, `isolation.rs`, `main.rs`): enforces Zero-Trust confinement and per-opcode caller authorization, computes a real BLAKE3 isolation checkpoint tag (`INIT_MSG_PREPARE_ISOLATION`), executes destructive cold respawn (`INIT_MSG_COLD_RESPAWN_PHOENIX`), and sends all replies with bounded bit-1-safe timeouts (`ipc_send_timeout_flags(12)`).

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/init_server/src/lib.rs` | `#![no_std]` library crate exporting `boot_info`, `dependency`, `isolation`, `phx03`, `protocol`, `service`, `service_manager`, `service_table`, `supervisor`, and `watchdog` (directly tested in `tests/ring1-unit`). |
| `servers/init_server/src/main.rs` | `#![no_std] #![no_main]` PID 1 entry point (`_start`), compile-time `SERVICES == CANONICAL_SERVICES` parity check, supervision loop, graceful stop/restart, ExoPhoenix cold respawn, and control-plane dispatch. |
| `servers/init_server/src/phx03.rs` | Streaming ELF64-LE validator (`Phx03Stream`) and 8-slot `Phx03Manifest` BLAKE3 sealing/verification table. |
| `servers/init_server/src/boot_sequence.rs` | `vfork`+`execve` spawning, boot-time `PHX-03` sealing, early-exit-aware `wait_for_ipc_ready()`, `stop_pid_gracefully()` (`SIGTERM` -> `SIGKILL`), and `terminate_timed_out_pid()`. |
| `servers/init_server/src/service.rs` | Lock-free `Service` state machine separating backoff ceiling (`restart_delay_ticks`) from tick countdown (`restart_countdown`) via `tick_restart_ready()`. |
| `servers/init_server/src/service_table.rs` & `dependency.rs` | Canonical 20-service metadata table (`CANONICAL_SERVICES`), binary paths (including `INIT_SERVER_BIN = "/sbin/exo-init-server"`), required/optional dependencies, timeouts, and criticality flags. |
| `servers/init_server/src/supervisor.rs` & `service_manager.rs` | Dependency checks, PID-to-slot lookup (rejecting `pid == 0`), running bitmask, closed Stratum 1 whitelist (`is_strate1_service`), and Stratum 2 async relaunch scheduling. |
| `servers/init_server/src/isolation.rs` | Deterministic 32-byte BLAKE3 checkpoint tag over `(idx, name, pid, delay, ready/disabled/dead)` for `INIT_MSG_PREPARE_ISOLATION`. |
| `servers/init_server/src/watchdog.rs` | 3-strike liveness watchdog (`InitWatchdog::check_with()` / `check()`). |
| `servers/init_server/src/protocol.rs` | Control-plane opcodes (`0..=10`), 200-byte `InitRequest`, 64-byte `InitReply`, stale-payload-safe `recv_request()`, bounded bit-1-safe `send_reply()` / `send_reply_endpoint()`, `authorize_request()`, and checked little-endian payload decoders. |
| `servers/init_server/src/boot_info.rs` | `BootInfo` and `CapToken` structural validation (`PhoenixSafe::Stateless`). |
| `servers/init_server/src/sigchld_handler.rs` & `log.rs` | `rt_sigaction` installation (`SIGCHLD`, `SIGTERM`, `SIGINT`) with error logging, and quiet-aware serial/kernel logging. |

---

## 2. Control-Plane IPC Wire Protocol

Requests arrive in a 200-byte `InitRequest` (`[sender_pid: u32 LE, msg_type: u32 LE, payload: [u8; 192]]`) zeroed before every `SYS_IPC_RECV` and sliced to exact `payload_len`. Replies use the 64-byte `InitReply` (`[status: i64, data: [u8; 56]]`) sent via `ipc_send_timeout_flags(12)`.

| Opcode | Name | Request Payload | Authorized Callers | Reply (`status == 0`) |
| :---: | :--- | :--- | :--- | :--- |
| `0` | `INIT_MSG_HEARTBEAT` | Empty | Non-`SANDBOX_FULL` callers | `data[0..4]` PID, `data[4..8]` running count, `data[8..16]` running bitmask |
| `1` | `INIT_MSG_START` | `[0]` len, `[1..1+len]` service name | Kernel (`0`), PID `1`, `ExoShield` | `data[0..4]` spawned PID, `data[8..16]` running bitmask (`EACCES` on PHX-03 tamper) |
| `2` | `INIT_MSG_STOP` | `[0]` len, `[1..1+len]` service name | Kernel (`0`), PID `1`, `ExoShield` | Graceful `SIGTERM` (500 ms) -> `SIGKILL`, unregisters PID in `ipc_router`, replies running bitmask |
| `3` | `INIT_MSG_STATUS` | `[0]` len, `[1..1+len]` service name | Non-confined callers (`!SANDBOX_FULL && !NO_RING1_CRITICAL_IPC`) | `data[0..4]` index, `[4..8]` PID, `[8..12]` delay ticks, `[12]` running, `[13]` critical |
| `4` | `INIT_MSG_RESTART` | `[0]` len, `[1..1+len]` service name | Kernel (`0`), PID `1`, `ExoShield` | Waits for clean stop + cleanup before starting; replies new PID & bitmask |
| `5` | `INIT_MSG_CHILD_DIED` | `[0..4]` `pid: u32`, optional `[4..8]` status | Kernel (`0`), PID `1` | Marks service dead, notifies `ipc_router` unregister, replies PID & bitmask |
| `6` | `INIT_MSG_PREPARE_ISOLATION` | Empty | Kernel (`0`), PID `1`, `ExoShield` | `data[0..32]` BLAKE3 checkpoint tag, `[32..36]` count, `[36..44]` bitmask, `[44..48]` `ACK (7)` |
| `8` | `INIT_MSG_RELAUNCH_STRATE2` | Empty | Kernel (`0`), PID `1`, `ExoShield` | Clears backoff on enabled Stratum 2 services; replies scheduled count & bitmask |
| `9` | `INIT_MSG_COLD_RESPAWN_PHOENIX` | `[0..8]` `reply_ep: u64` (when `sender_pid == 0`) | Kernel (`0`), PID `1` | Kills Stratum 1/2 targets, parallel Waves R0/R1 + Wave R2 PHX-03 (`init_server`, `ipc_router`, `fb_server`), replies `[0..4]` respawned count, `[4..20]` PIDs, `[20..24]` `phx03_ok`; relaunches Stratum 2 after reply |
| `10` | `INIT_MSG_POWER_ACTION` | `[0]` action (`1` = Reboot, `2` = PowerOff) | Kernel (`0`), PID `1`, `ExoCompositor`, `Exosh` (non-confined) | Ends the servers, then invokes `SYS_REBOOT`; same path as `SIGTERM` and `SIGINT` |

---

## 3. Security & Reliability Invariants

1. **Zero-Trust Confinement**: For `sender_pid > 1`, `protocol::authorize_request()` rejects `EXO_RESTRICT_SANDBOX_FULL` on all opcodes and `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes with `EPERM`, overriding service class grants.
2. **True Boot-Time PHX-03 Sealing**: Stratum 1 binaries (including `/sbin/exo-init-server`) are hashed and sealed **before first spawn at boot**, so any later respawn or ExoPhoenix cold recovery catches on-disk tampering instead of sealing a post-crash binary.
3. **Genuine Exponential Backoff**: `Service` keeps `restart_delay_ticks` (ceiling `2 -> 4 -> 8 -> 16 -> 32`) separate from `restart_countdown`, so ticking down in the supervision loop never erases the backoff ceiling before the next rapid crash.
4. **Non-Deadlocking Replies & Zero-Reply Cleanup**: Control-plane replies use `ipc_send_timeout_flags(12)`. Dead-PID cleanup sent from PID 1 to `ipc_router` (`IPC_MSG_UNREGISTER`) uses a 4-byte payload (`nowait`) so `ipc_router` never posts a reply back into PID 1's endpoint `1`.
5. **Zombie-Free Reaping**: The main loop clears `SIGCHLD` and drains `wait4(-1, WNOHANG)` unconditionally each iteration; `wait_for_ipc_ready()` exits immediately on child death instead of waiting out the full readiness timeout.

---

## 4. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-init-server crate + all Stratum 1 unit suites)
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-init-server --target x86_64-exo-userspace.json \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# CI invariant gates
python3 tools/check_service_order.py
python3 tools/check_phoenix_strata.py
python3 tools/check_abi_sync.py
python3 tools/check_module_hygiene.py
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i init_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/init_server
```

Live QEMU compliance test `VAR-16` in `tests/exo-compliance/src/security_and_phoenix.rs` probes unauthorized `INIT_MSG_STOP (2)` and `INIT_MSG_POWER_ACTION (10)` against `init_server` (corrected from the stale unknown opcode `12`).
