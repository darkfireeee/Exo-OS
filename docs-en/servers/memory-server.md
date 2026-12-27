# `memory_server` — Stratum 1 Memory Control Plane (Endpoint `5`)

> **Source of truth:** `servers/memory_server/src/{lib,main,allocator,ipc_bridge,mmap_service,shm_server}.rs`, `kernel/src/syscall/table/ipc/remote_memory.rs`, `kernel/src/memory/virtual/mmap/{anon_shared,mprotect}.rs`, and `libs/exo-srv-rt/src/lib.rs`.

`memory_server` (`exo-memory-server`, `#![no_std]`, zero heap allocation) runs in hardware Ring 3 (DPL 3, logical Stratum 1) on canonical endpoint `5` (`SERVER_ENDPOINT_ID = 5`) and provides the GI-06 memory control plane for Exo-OS:

1. **Per-PID memory quotas** (`allocator.rs`): 64-slot `QuotaTable` with a bounded `DEFAULT_LIMIT_BYTES = 256 MiB` default per PID, tunable by `init_server` (`PID 1`), with automatic slot reclamation on release, default-reset, and dead-PID cleanup.
2. **Private anonymous regions & zero-copy SHM** (`mmap_service/`, `shm_server.rs`): 128-slot `MemoryService` (`MAX_REGIONS = 128`, `MAX_SHM_ATTACHMENTS = 8` per shared region) backed by kernel remote-memory syscalls (`SYS_EXO_MEM_MAP_PID`, `SYS_EXO_MEM_MUNMAP_PID`, `SYS_EXO_MEM_MPROTECT_PID`, `SYS_EXO_MEM_SHARE`), returning entropy-seeded opaque `u64` handles instead of physical addresses. The kernel lets it unmap, protect and share only the areas that it has made itself, never with `MAP_FIXED`, and never in `init`, `crypto_server`, `exo_shield` or `net_policy_server` (`remote_memory.rs`).
3. **Strict W^X, flag sanitization, and SHM consistency** (`mmap_service/`): rejects `PROT_EXEC` (`EPERM`), unknown protection bits (`EINVAL`), and `MAP_FIXED` / `MAP_SHARED` / `MAP_PRIVATE` smuggling (`EINVAL`), applies `mprotect` consistently across all live SHM attachments with rollback on failure, and cleans up attachments incrementally on unmap.
4. **Zero-Trust confinement & bounded replies** (`lib.rs`, `ipc_bridge.rs`): enforces `sender_pid != 0`, `EXO_RESTRICT_SANDBOX_FULL`, and `EXO_RESTRICT_NO_RING1_CRITICAL_IPC`; zeroes `MemoryRequest` before every `SYS_IPC_RECV` and dispatches on exact received `payload_len`; sends replies using `ipc_send_timeout_flags(12)` (`12 ms`, bit 1 clear) so stuck clients cannot deadlock the server.
5. **Dead-PID reclamation & telemetry** (`MEMORY_MSG_CLEANUP_PID = 10`, `MEMORY_MSG_STATS = 11`): allows `init_server` and kernel-attested `exo_shield` to reclaim private regions, detach SHM mappings, and free quota entries (including deferred reclamation once surviving SHM peers detach).

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/memory_server/src/lib.rs` | Public `#![no_std]` library crate exposing `dispatch_request_with()` / `dispatch_request()` and global confinement/auth checks (imported directly by `tests/ring1-unit`). |
| `servers/memory_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), endpoint `5` registration (exits with status `1` on failure so `init_server` respawns it), boot-time handle entropy seeding, and main IPC dispatch loop. |
| `servers/memory_server/src/ipc_bridge.rs` | Canonical wire opcodes (`0..=11`), 200-byte `MemoryRequest`, 64-byte `MemoryReply`, stale-payload-safe `recv_request()`, bit-1-safe bounded `send_reply()`, `seed_handle_entropy()` (`SYS_GETRANDOM` with `SYS_CLOCK_GETTIME` fallback), and checked little-endian payload decoders. |
| `servers/memory_server/src/allocator.rs` | Fixed 64-slot `QuotaTable` (`DEFAULT_LIMIT_BYTES = 256 MiB`), `reserve()`, `release()`, `set_limit()` (reclaims idle default-limit slots), `remove_pid()`, `snapshot()`, `active_entries()`, and `total_used_bytes()`. |
| `servers/memory_server/src/mmap_service/` | `MemoryOps` trait + `KernelMemoryOps`, `MemoryService`, `validate_prot()`, `validate_extra_flags()`, SplitMix64 entropy-seeded opaque handle generator, private & shared region lifecycle, multi-attachment `mprotect` with rollback, `handle_cleanup_pid_with()`, and `handle_stats()`. |
| `servers/memory_server/src/shm_server.rs` | SHM sub-service facade delegating `handle_create_with`, `handle_attach_with`, and `handle_destroy_with` to `MemoryService`. |

---

## 2. IPC Wire Protocol

Requests arrive inside the canonical 200-byte `MemoryRequest` (`[sender_pid: u32 LE, msg_type: u32 LE, payload: [u8; 192]]`) and are sliced strictly to the kernel-reported `payload_len`. Every reply uses the fixed 64-byte `MemoryReply` (`[status: i64, handle: u64, value0: u64, value1: u64, flags: u64, _pad: [u8; 24]]`).

| Opcode | Name | Request Payload Layout | Authorization & Reply (`status == 0`) |
| :---: | :--- | :--- | :--- |
| `0` | `MEMORY_MSG_HEARTBEAT` | Empty | Rejects `sender_pid == 0` (`EACCES`) and `SANDBOX_FULL` (`EPERM`). Reply: `handle = server_pid`, `value0 = 5` (`SERVER_ENDPOINT_ID`), `value1 = active_regions`, `flags = total_allocated_bytes`. |
| `1` | `MEMORY_MSG_ALLOC` | `[0..8]` `size: u64`, `[8..12]` `prot: u32`, `[12..16]` `flags: u32` | Maps private anonymous region into `sender_pid`. Enforces W^X (`PROT_EXEC -> EPERM`), valid `prot` (`PROT_READ \| PROT_WRITE \| PROT_PHOENIX_SAFE`), `flags & !MAP_ANONYMOUS == 0`, and per-PID quota. Reply: `handle`, `value0 = base_addr`, `value1 = aligned_len`, `flags = prot \| (0 << 16) \| (0 << 32)`. |
| `2` | `MEMORY_MSG_FREE` | `[0..8]` `handle: u64` | Allowed for `owner_pid` or `init_server` (`PID 1`). Non-init callers receive `EBUSY` if another peer remains attached to a shared region; `init_server` may force-free all attachments. Tolerates `ENOENT`/`ESRCH` on dead PIDs. Reply: `value1 = remaining_used_bytes`. |
| `3` | `MEMORY_MSG_PROTECT` | `[0..8]` `handle: u64`, `[8..12]` `prot: u32` | Allowed for `owner_pid` or `PID 1`. Enforces W^X. On `Shared` regions, updates every active attachment (never touching an already-detached owner's address) and rolls back on failure. Reply: updated region snapshot. |
| `4` | `MEMORY_MSG_QUERY` | `[0..8]` `handle: u64` | Allowed for `owner_pid`, `PID 1`, or an actively attached SHM peer (which receives its own `mapped_addr` in `value0`). |
| `5` | `MEMORY_MSG_SHM_CREATE` | `[0..8]` `size: u64`, `[8..12]` `prot: u32`, `[12..16]` `flags: u32`, optional `[16..20]` `allowed_pid: u32` | Maps `MAP_SHARED \| MAP_ANONYMOUS` region into `sender_pid` (`share_count = 1`), records `allowed_pid` ACL (`0` = owner/init only). Reply: region snapshot. |
| `6` | `MEMORY_MSG_SHM_ATTACH` | `[0..8]` `handle: u64`, optional `[8..16]` `hint_addr: u64` | Strict ACL: only `owner_pid`, `PID 1`, `allowed_pid`, or an already-attached PID may attach. Validates page alignment and overflow of `hint_addr`. Maps shared frames via `SYS_EXO_MEM_SHARE`. Reply: `value0 = caller_mapped_addr`. |
| `7` | `MEMORY_MSG_SHM_DESTROY` | `[0..8]` `handle: u64` | Detaches caller's active attachment; destroys the region and releases owner quota once `share_count` reaches `0` (and reclaims exited owner's custom quota slot if `owner_exited` is set). `PID 1` may force-destroy when unattached. |
| `8` | `MEMORY_MSG_QUOTA_SET` | `[0..4]` `target_pid: u32`, `[8..16]` `limit_bytes: u64` | `init_server` (`PID 1`) only (`EPERM` otherwise). Rejects `target_pid == 0` (`EINVAL`) and `limit_bytes < used_bytes` (`EBUSY`). Reclaims idle slots reset to `DEFAULT_LIMIT_BYTES`. Reply: `handle = pid`, `value0 = used_bytes`, `value1 = limit_bytes`. |
| `9` | `MEMORY_MSG_QUOTA_QUERY` | `[0..4]` `requested_pid: u32` (`0` = self) | Allowed for self or `PID 1` (`EPERM` otherwise). Reply: `handle = pid`, `value0 = used_bytes`, `value1 = limit_bytes`, `flags = peak_bytes`. |
| `10` | `MEMORY_MSG_CLEANUP_PID` | `[0..4]` `target_pid: u32` | Restricted to `PID 1` or kernel-attested `exo_shield`. Rejects `target_pid <= 2`, `self_pid`, or live `SVC_IPC_BROKER`. Frees all private regions, detaches SHM mappings (revoking `allowed_pid` and marking `owner_exited` if peers still hold a shared region), and frees the PID's quota slot once `used_bytes == 0`. Reply: `handle = target_pid`, `value0 = freed_regions`, `value1 = detached_shm`, `flags = freed_bytes`. |
| `11` | `MEMORY_MSG_STATS` | Empty | Restricted to `Init`, `ExoShield`, `Exosh`, and `ExoCompositor`. Reply: `handle = total_allocated_bytes`, `value0 = active \| (shared << 16) \| (tracked_pids << 32)`, `value1 = total_allocs`, `flags = (total_frees & 0xFFFF_FFFF) \| (denied_requests << 32)`. |

---

## 3. Security & Correctness Invariants

1. **Zero Stale Payload Bleed**: `ipc_bridge::recv_request()` resets `*request = MemoryRequest::zeroed()` before every `SYS_IPC_RECV` and returns the exact kernel-reported `payload_len`, preventing optional fields (`allowed_pid`, `hint_addr`) in shorter messages from reading bytes left behind by previous callers.
2. **Non-Deadlocking Replies**: `ipc_bridge::send_reply()` uses `exo_syscall_abi::ipc_send_timeout_flags(12)` (`12 ms`, bit 1 clear), preventing a stalled client from hanging `memory_server` while preserving `MemoryReply.status` against `IPC_FLAG_INJECT_SRC_PID`.
3. **W^X & Mapping Flag Integrity**: `validate_prot()` rejects `PROT_EXEC` with `EPERM` and unknown bits with `EINVAL`; `validate_extra_flags()` rejects `MAP_FIXED`, `MAP_SHARED`, `MAP_PRIVATE`, and unknown bits with `EINVAL`, ensuring callers cannot turn a private allocation into a pinned shared VMA.
4. **Zero-Trust Confinement**: `dispatch_request_with()` enforces `EXO_RESTRICT_SANDBOX_FULL` on all opcodes and `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes before invoking any allocator or kernel memory syscall.
5. **No Partial-Unmap or Dead-PID Leaks**: SHM unmap loops update `attachments` and `share_count` after each individual `munmap_pid` call; dead-PID unmap responses (`ENOENT`, `ESRCH`) do not leak region slots or quota entries.

---

## 4. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-memory-server crate with deterministic MemoryOps mock)
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-memory-server --target x86_64-exo-userspace.json \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# SAFETY contract audit & Semgrep rules
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i memory_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/memory_server
```
