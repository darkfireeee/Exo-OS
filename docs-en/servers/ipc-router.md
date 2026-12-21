# `ipc_router` — Stratum 1 Directory & Authenticated Routing Server (Endpoint `2`, Nominal Boot PID `2`)

> **Source of truth:** `servers/ipc_router/src/{lib,main,registry,exocordon,security_gate,router,load_balancer}.rs`, `libs/exo-srv-rt/src/lib.rs`, `servers/syscall_abi/src/lib.rs`, `kernel/src/security/ipc_policy.rs`, and `kernel/src/syscall/table/ipc/channel.rs`.

`ipc_router` (`exo-ipc-router`, `#![no_std]`, zero heap allocation) is the first Stratum 1 system server launched by `init_server` (PID 1). It executes in hardware Ring 3 (DPL 3, logical Stratum 1) on canonical endpoint `2` and provides:

1. **Kernel-verified service naming registry** (`registry.rs`): collision-safe FNV-64a + exact-name (`<= 32` bytes) mapping with owning-PID tracking.
2. **ExoCordon policy mirror** (`exocordon.rs`): exact 118-edge directed authorization graph mirroring `kernel/src/security/ipc_policy.rs::POLICY` (CI-enforced by `tools/check_ipc_policy_mirror.py`), strictly separating sender PID classification from destination endpoint classification.
3. **Active IPC security gate** (`security_gate.rs`): enforces inline payload size (`IPC-04`), kernel Zero-Trust confinement (`EXO_RESTRICT_SANDBOX_FULL`, `EXO_RESTRICT_NO_RING1_CRITICAL_IPC`), ExoCordon DAG + per-edge quotas, active soft quarantine (`SOFT_QUARANTINE_THRESHOLD = 10`), and non-blocking `EVENT_REPORT` forwarding to `exo_shield` (endpoint `10`).
4. **Routing engine** (`router.rs`): 128-slot priority/metric routing table initialized with the 19 canonical Stratum 1 endpoints, anti-spoofing `sender_pid` stamping, heartbeat liveness tracking, and support for `Direct`, `Forwarded`, `Broadcast`, and `LoadBalanced` policies.
5. **Load balancer & circuit breakers** (`load_balancer.rs`): 32 service pools (up to 16 instances per pool) with `RoundRobin`, `LeastLoaded`, `WeightedRandom`, and `PriorityBased` selection, 64 per-instance circuit breakers (`Closed` / `Open` / `HalfOpen`) with idle-slot eviction, and monotonic stale-instance sweeping.

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/ipc_router/src/lib.rs` | Public crate facade, wire opcodes (`IPC_MSG_REGISTER`..`IPC_MSG_QUARANTINE_RELEASE`), `RouterStatsWire` (80 bytes), and monotonic nanosecond clock (`monotonic_ns()` via `SYS_CLOCK_GETTIME(CLOCK_MONOTONIC)` on `target_os = "none"`). |
| `servers/ipc_router/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), endpoint `2` registration, 5 s timed `SYS_IPC_RECV` loop, opcode dispatch, periodic dead-route/stale-instance sweeps on `ETIMEDOUT`, and crash-respawn stale owner cleanup. |
| `servers/ipc_router/src/registry.rs` | Fixed 64-slot `Registry` storing FNV-64a hash, exact raw name (`MAX_NAME_LEN = 32`), endpoint ID, and owner PID, with `register_with_owner()`, `unregister()`, `unregister_by_pid()`, `owner_of_endpoint()`, and `endpoints_of_pid()`. |
| `servers/ipc_router/src/exocordon.rs` | `ServiceId` (`1..=18`), 118-edge `AUTHORIZED_GRAPH`, dynamic `DYNAMIC_PIDS` and `ENDPOINT_CLASSES`/`ENDPOINT_OWNERS` tables (64 slots each), monotonic 1 s quota refills, `service_id_of(pid)` vs `service_id_of_endpoint(endpoint)`. |
| `servers/ipc_router/src/security_gate.rs` | `check_route()` / `check_message()`, per-PID saturating violation counters (`MAX_TRACKED_PIDS = 64`), active quarantine (`DenyQuarantined`), confinement checks (`DenyConfined`), `quarantine_release()`, `clear_pid_stats()`, and `audit_log_violation()`. |
| `servers/ipc_router/src/router.rs` | 128-slot `ROUTE_TABLE`, `add_route()` (in-place reactivation of `Dead` entries), `remove_route()` (handles both `Active` and `Dead`), `resolve_route()`, `stamp_routed_payload()`, `forward_already_authorized_with()`, `record_heartbeat_at()`, `check_dead_routes_at()`, and `router_stats_summary()`. |
| `servers/ipc_router/src/load_balancer.rs` | 32 `ServicePool`s (`MAX_INSTANCES = 16`), 64 `CircuitBreaker`s, `(pid, endpoint)` instance targets, SplitMix64 PRNG for `WeightedRandom`, `select_instance_target_at()`, `check_circuit_at()`, `record_failure_at()`, `record_success()`, `sweep_stale_instances_at()`, and `unregister_pid_from_all_pools()`. |

---

## 2. Canonical Endpoint Map vs. `ServiceId`

Endpoint IDs and `ServiceId` discriminants are **distinct namespaces**. `exocordon::service_id_of(pid)` resolves a **sender PID** (using kernel-attested `exo_syscall_abi::peer_service_class(pid)` on `target_os = "none"`), whereas `exocordon::service_id_of_endpoint(endpoint)` resolves a **destination endpoint ID** (checking dynamic `ENDPOINT_CLASSES` first, then the 19 canonical endpoints):

| Canonical Endpoint | Service | `ServiceId` | Critical (`is_critical()`) | Source of Truth |
| :---: | :--- | :--- | :---: | :--- |
| `1` | `init_server` | `Init` (`1`) | Yes | `servers/init_server/src/protocol.rs` |
| `2` | `ipc_router` | `IpcBroker` (`2`) | No | `servers/ipc_router/src/main.rs` |
| `3` | `vfs_server` | `Vfs` (`4`) | No | `servers/vfs_server/src/main.rs` |
| `4` | `crypto_server` | `Crypto` (`5`) | Yes | `libs/exo-wire/src/ipc.rs` (`CRYPTO_SERVER_ENDPOINT`) |
| `5` | `memory_server` | `Memory` (`3`) | Yes | `servers/memory_server/src/ipc_bridge.rs` |
| `6` | `device_server` | `Device` (`6`) | Yes | `servers/device_server/src/protocol.rs` |
| `7` | `network_server` | `Network` (`7`) | No | `libs/exo-wire/src/ipc.rs` (`NETWORK_SERVER_ENDPOINT`) |
| `8` | `scheduler_server` | `Scheduler` (`8`) | No | `servers/scheduler_server/src/protocol.rs` |
| `10` | `exo_shield` | `ExoShield` (`10`) | Yes | `servers/exo_shield/src/server/protocol.rs` |
| `11` | `input_server` | `Input` (`11`) | No | `libs/exo-wire/src/ipc.rs` (`INPUT_SERVER_ENDPOINT`) |
| `12` | `tty_server` | `Tty` (`12`) | No | `libs/exo-wire/src/ipc.rs` (`TTY_SERVER_ENDPOINT`) |
| `13` | `virtio_drivers` | `VirtioDrivers` (`9`) | No | `libs/exo-wire/src/ipc.rs` (`VIRTIO_DRIVERS_ENDPOINT`) |
| `14` | `virtio_net_driver` | `VirtioDrivers` (`9`) | No | `libs/exo-wire/src/ipc.rs` (`VIRTIO_NET_ENDPOINT`) |
| `15` | `loopback_driver` | `VirtioDrivers` (`9`) | No | `libs/exo-wire/src/ipc.rs` (`LOOPBACK_DRIVER_ENDPOINT`) |
| `16` | `audio_server` | `Audio` (`16`) | No | `libs/exo-wire/src/ipc.rs` (`AUDIO_SERVER_ENDPOINT`) |
| `17` | `ps2_driver` | `Ps2` (`15`) | No | `libs/exo-wire/src/ipc.rs` (`PS2_DRIVER_IRQ_CHANNEL`) |
| `18` | `usb_server` | `Usb` (`17`) | No | `libs/exo-wire/src/ipc.rs` (`USB_SERVER_ENDPOINT`) |
| `20` | `fb_server` | `Fb` (`13`) | No | `libs/exo-wire/src/ipc.rs` (`FB_SERVER_ENDPOINT`) |
| `21` | `e1000_driver` | `VirtioDrivers` (`9`) | No | `libs/exo-wire/src/ipc.rs` (`E1000_DRIVER_ENDPOINT`) |

`ServiceId::ExoCompositor` (`18`) and `ServiceId::Exosh` (`14`) use dynamic / PID-encoded endpoints registered at runtime rather than fixed low endpoint IDs. `ServiceId::VirtioDrivers` is marked `is_multi_instance() == true`, allowing multiple concurrent driver PIDs (`virtio_drivers`, `virtio_net_driver`, `loopback_driver`, `e1000_driver`) to coexist while singleton services reject concurrent hijacking.

---

## 3. IPC Wire Protocol

Every request is delivered inside the canonical 200-byte `IpcMessage` (`8`-byte header `[sender_pid: u32 LE, msg_type: u32 LE]` + `192`-byte inline payload). All multi-byte fields are little-endian.

| Opcode | Name | Request Payload Layout | Authorization & Reply |
| :---: | :--- | :--- | :--- |
| `0` | `IPC_MSG_REGISTER` | `[0..4]` `endpoint: u32`, `[4]` `name_len: u8` (`1..=32`), `[5..5+name_len]` `name` | Rejects protected PIDs (`sender_pid <= 2 \|\| sender_pid == runtime_pid()`) and confined callers (`SANDBOX_FULL \| NO_RING1_CRITICAL_IPC`). Verifies `SYS_IPC_LOOKUP(name) == endpoint` **and** kernel-attested `peer_service_class(sender_pid) == service_id_for_name(name)`. Reaps stale dead owners on respawn; rejects live hijack attempts. No reply. |
| `1` | `IPC_MSG_ROUTE` | `[0..4]` `dest_endpoint: u32`, `[4..]` `inner_payload` (`4..=188` bytes) | Runs `security_gate::check_route(...)`. On deny, records violation and emits non-blocking `EVENT_REPORT` to `exo_shield` (ep `10`). On allow, stamps `sender_pid` into `inner_payload[0..4]` and forwards via `router::forward_already_authorized(...)`. No reply from router. |
| `2` | `IPC_MSG_HEARTBEAT` | Optional `[0..8]` `reply_endpoint: u64` (defaults to `sender_pid`) | Validates `reply_endpoint` belongs to `sender_pid` (blocks reflector attacks). Updates heartbeats in `router` (for all endpoints owned by `sender_pid`) and `load_balancer`. Replies 4 bytes `[router_pid: u32 LE]`. Compatible with `exosh bench ipc`. |
| `3` | `IPC_MSG_LOOKUP` | `[0..8]` `reply_endpoint: u64`, `[8]` `name_len: u8`, `[9..9+name_len]` `name` | Validates `reply_endpoint`. Blocks all lookups under `SANDBOX_FULL` (`EPERM`) and critical service lookups under `NO_RING1_CRITICAL_IPC` (`EPERM`). Resolves local `Registry` with `SYS_IPC_LOOKUP` fallback. Replies 8 bytes `[status: i32 LE, endpoint: u32 LE]`. |
| `4` | `IPC_MSG_UNREGISTER` | `[0..4]` `target_pid: u32`, optional `[4..12]` `reply_endpoint: u64` | Allowed only for `init_server` (`PID 1`), kernel-attested `exo_shield`, or self (`sender_pid == target_pid`). Rejects `target_pid <= 2 \|\| target_pid == runtime_pid()`. Purges `Registry`, `exocordon`, `security_gate`, `load_balancer`, and dynamic routes. Optional 4-byte `[status: i32 LE]` reply. |
| `5` | `IPC_MSG_STATS` | `[0..8]` `reply_endpoint: u64` | Allowed for non-sandboxed `Init`, `ExoShield`, `Exosh`, and `ExoCompositor`. Replies 80-byte `RouterStatsWire` (`total_allowed`, `total_denied`, `audit_sent`, `audit_dropped`, `total_routed`, `total_dropped`, `total_bytes`, `soft_quarantine_count`, `registered_services`, `active_routes`, `dead_routes`, `ipc_recv_timeouts`, `_reserved`). |
| `6` | `IPC_MSG_QUARANTINE_RELEASE` | `[0..4]` `target_pid: u32`, optional `[4..12]` `reply_endpoint: u64` | Strictly restricted to `init_server` (`PID 1`) or kernel-attested `exo_shield`. Resets `target_pid` violations and decrements `soft_quarantine_count`. Optional 4-byte `[status: i32 LE]` reply (`0` or `ENOENT`/`EPERM`). |

---

## 4. Security Invariants

1. **Bit-1-Safe Timeout Encoding (`ipc_send_timeout_flags`)**:
   In `kernel/src/syscall/table/ipc/channel.rs`, `SYS_IPC_SEND` interprets bit 0 as `IPC_RECV_TIMEOUT_FLAG` (`0x0001`), bit 1 as `IPC_FLAG_INJECT_SRC_PID` (`0x0002`), and the remaining bits as `timeout_ms`. All router forwards and replies use `exo_syscall_abi::ipc_send_timeout_flags(12)` (`0x000D`, bit 1 = `0`), ensuring the kernel preserves the broker-stamped `sender_pid` at `payload[0..4]` (for `IPC_MSG_ROUTE`) and never overwrites the first 4 bytes of replies.
2. **Exact Zero-Trust Restriction Bit Alignment (`exo-srv-rt`)**:
   `EXO_RESTRICT_SANDBOX_FULL = 1 << 5`, `EXO_RESTRICT_NO_PROCESS_CREATE = 1 << 7`, and `EXO_RESTRICT_NO_RING1_CRITICAL_IPC = 1 << 10` match `kernel/src/security/zero_trust/context.rs`. Confined processes cannot launder forbidden IPC or critical service lookups through `ipc_router`.
3. **Active Soft Quarantine**:
   `security_gate::check_route()` actively checks `is_quarantined(src_pid)` before evaluating the DAG. Once a PID reaches `SOFT_QUARANTINE_THRESHOLD` (`10`) violations, even normally authorized paths return `SecurityVerdict::DenyQuarantined` until released via `IPC_MSG_QUARANTINE_RELEASE` by `init_server` or `exo_shield`.
4. **Anti-Spoofing Payload Stamping**:
   `router::stamp_routed_payload()` rejects `sender_pid == 0` and payloads `< 4` bytes, unconditionally overwriting `dst_buf[0..4]` with the kernel-authenticated `sender_pid` before forwarding.
5. **Broadcast Per-Target Filtering**:
   `RoutePolicy::Broadcast` evaluates `exocordon::service_id_of_endpoint(dest)` and `exocordon::check_ipc_classes(src_class, dst_class)` independently for every active target route, preventing unauthorized cross-domain broadcast leakage.
6. **Non-Blocking Authenticated Audit Telemetry**:
   `security_gate::audit_log_violation()` resolves `exo_shield`'s live PID dynamically via `endpoint_owner_pid(10)`, maintains a single cached `ExoCapTokenWire` refreshed every `500 ms` (revoking the previous token via `exo_cap_revoke` so `SERVICE_CAP_META` never leaks slots), and sends `EVENT_REPORT` to `exo_shield` (ep `10`) with `IPC_FLAG_TIMEOUT` (`nowait`, 0 ms timeout) so the router hot path cannot deadlock while recording `audit_sent` and `audit_dropped` counters exposed via `IPC_MSG_STATS`.

---

## 5. Verification

All commands below run in WSL from the repository root:

```bash
# Host unit tests (real exo-ipc-router, exo-srv-rt, and Stratum 1 server crates)
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check --manifest-path libs/Cargo.toml -p exo-srv-rt
cargo check -p exo-ipc-router --target x86_64-exo-userspace.json \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# CI invariant gates
python3 tools/check_ipc_policy_mirror.py
python3 tools/audit_constants.py --fail-on-warn
python3 tools/check_abi_sync.py
python3 tools/check_module_hygiene.py
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i ipc_router
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/ipc_router
```

Live QEMU adversarial verification for `ipc_router` sender-spoofing defense is implemented in `tests/exo-compliance/src/security_and_phoenix.rs` (`VAR-01`: `test_var01_ipc_router_sender_spoof_denied`), sending a valid 200-byte `IPC_MSG_ROUTE = 1` envelope targeting `crypto_server` (endpoint `4`) with a forged `sender_pid = 1` and verifying rejection without accepting malformed-envelope errors (`EINVAL`/`EMSGSIZE`) as false positives.
