# `ipc` — Inter-Process Communication Subsystem

`kernel/src/ipc/` is **Layer 2a** of the Exo-OS kernel. It provides synchronous and asynchronous channels, lock-free ring buffers, shared memory (SHM), capability-checked endpoints, message builders/routers, RPC, synchronization shims, and global IPC statistics.

---

## Architecture Rules & Lock Ordering

- **Layer 2a:** Permitted dependencies are `memory/` (Layer 0), `scheduler/` (Layer 1), and `security::access_control` (via `capability_bridge/`).
- **Forbidden imports:** Never imports `fs/` or `process/` directly (`IPC-ROOT-02`). Never duplicates a local futex table (`ipc/sync/futex.rs` delegates to `memory::utils::futex_table`).
- **Global lock order:** **Memory (1) → Scheduler (2) → Security (3) → IPC (4) → FS (5)**. Never acquire a `memory` or `scheduler` lock while holding an IPC lock.
- **Initialization guard (`IPC-ROOT-01`):** `ipc_init()` must be called once before any IPC operation.

---

## Module Map (`kernel/src/ipc/`)

| Path | Role |
|---|---|
| `mod.rs` | Public façade, `ipc_init()`, hook installers, `send_irq_notification()`, re-exports |
| `core/` | `types.rs` (`ChannelId`, `EndpointId`, `IpcError`, `MessageFlags`, `MessageType`, `ProcessId`), `constants.rs`, `transfer.rs`, `fastcall_asm.s` |
| `ring/` | `spsc.rs`, `slot.rs` |
| `channel/` | `raw.rs`: the mailboxes behind every message |
| `shared_memory/` | `page.rs` (`NO_COW + PINNED`), `pool.rs`, `descriptor.rs`, `mapping.rs`, `numa_aware.rs`, `memory_bridge.rs` |
| `endpoint/` | `registry.rs` |
| `sync/` | `sched_hooks.rs` |
| `message/` | `builder.rs` (`IpcMessage`, `IpcMessageBuilder`) |
| `rpc/` | `raw.rs` |
| `stats/` | `counters.rs` (`IPC_STATS`, `IpcStatsSnapshot`, `StatEvent`) |

---

## Key Constants (`ipc/core/constants.rs`)

| Constant | Value | Notes |
|---|---|---|
| `MAX_MSG_SIZE` | `240` bytes | Max inline payload in a ring slot (re-exported from `arch::constants`) |
| `MSG_HEADER_SIZE` | `16` bytes | `msg_id(8) + flags(4) + len(2) + pad(2)` |
| `RING_SLOT_SIZE` | `256` bytes | `MSG_HEADER_SIZE + MAX_MSG_SIZE` (4 cache lines) |
| `IPC_INLINE_MAX` | `200` bytes | Inline size reserved for protocols with extra headers |
| `ABI_IPC_ENVELOPE_SIZE` | `200` bytes | `ABI_IPC_HEADER_SIZE (8) + ABI_IPC_PAYLOAD_SIZE (192)` (asserted) |
| `ABI_IPC_CAP_TOKEN_SIZE` | `20` bytes | Trailing capability token inside the 200-byte ABI envelope (asserted) |
| `RING_SIZE` / `RING_MASK` | `16` / `15` | Standard fast-path SPSC/MPMC ring (power-of-two asserted) |
| `FUSION_RING_SIZE` | `256` | Batch ring size (threshold `16` msgs, max delay `2` ticks) |
| `SHM_POOL_PAGES` / `SHM_POOL_BYTES` | `256` / `1 MiB` | Pre-allocated SHM pool (`SHM_MAX_REGIONS = 1_024`, 4 KiB aligned) |
| `MAX_ENDPOINTS` | `8_192` | Re-exported from `arch::constants` |
| `MAX_ENDPOINT_NAME_LEN` | `64` bytes | ASCII endpoint name limit |
| `ENDPOINT_BACKLOG` | `32` | Pending incoming connection limit per endpoint |

> Messages larger than `MAX_MSG_SIZE` (`240` B) must use the zero-copy SHM path. On `recv_raw`, if the caller's buffer is smaller than the queued message, it returns `MessageTooLarge` without consuming or truncating the message.

---

## Initialization & Runtime Hooks (`ipc/mod.rs`)

### `ipc_init(shm_base_phys: u64, n_numa_nodes: u32)`

Idempotent via `IPC_INIT_STATE: AtomicU8` (`IPC_INIT_DONE`, `IPC_SCHED_HOOKS_DONE`, `IPC_VMM_HOOKS_DONE`). Called once at boot on core 0 with interrupts disabled:

1. `shared_memory::pool::init_shm_pool(shm_base_phys)` — initialize 4 KiB-aligned SHM page pool.
2. `shared_memory::numa_aware::numa_init(n_numa_nodes)` — initialize NUMA metadata (`1..=8`).
3. `stats::counters::IPC_STATS.reset_all()` — zero global counters.
4. `endpoint::registry::init_endpoint_registry()` — initialize static endpoint registry.
   - **4b:** `ring::spsc::init_spsc_rings()` — initialize static fast-path SPSC ring sequences.
5. `shared_memory::memory_bridge::register_with_memory()` — connect reverse SHM provider to `memory::virt`.
6. Mark `IPC_INIT_DONE`.

### Post-Boot Integration Hooks

- `ipc_install_scheduler_hooks(block_fn)` — connects `scheduler::block_current_thread` for blocking primitives (`futex_wait`, `sync_channel_send/recv`, `wait_queue`). Without it, IPC falls back to degraded spin-poll mode.
- `ipc_install_vmm_hooks(map_page_fn, unmap_page_fn)` — connects per-process page-table SHM mapping. Without it, `shm_map()` returns `MappingFailed` in production (simulated `virt=phys` exists only under feature `dev_no_vmm`).
- State queries: `ipc_initialized()`, `ipc_scheduler_hooks_ready()`, `ipc_vmm_hooks_ready()`.

### Who gets a mailbox

The table has 128 mailboxes for the whole machine, and each synchronous call needs one for its answer. Waiting opens one only for a server that `init` has announced; a process has at most `MAILBOXES_PER_PROCESS` (16) under its own number. A quarantined process can neither send nor receive.

## Local sockets (`syscall/fs_bridge/special/unix_socket/`)

The datagrams that wait are part of their socket and go with it: writing to a socket that has closed gives `ECONNREFUSED`. `sendto`/`write`/`sendmsg` and `recvfrom`/`read`/`recvmsg` use the same letters, with `msg_name`, `MSG_TRUNC`, `MSG_CTRUNC` and descriptors; a descriptor that the reader has no room for is closed. An `accept` that fails closes the connection, so the caller sees its end.

`SO_RCVTIMEO` and `SO_SNDTIMEO` end a wait with `EAGAIN` (also for `accept`). `SO_SNDBUF`/`SO_RCVBUF` bound the queue of a stream and are refused on a datagram socket; `SO_PASSCRED` is refused, as the credentials do not travel with the bytes (`SO_PEERCRED` gives those of the peer). A blocking `eventfd` read waits for the event.

A call to a server ends with `EINTR` five seconds after the caller has been killed, if the server has not answered. When a server ends, the owner of its fixed endpoint number is forgotten; the next one starts with an empty mailbox. A message other than a reply has at least the four bytes where the kernel writes the sender.

### Memory that waits

Bytes of pipes, streams and datagrams that nobody has read are counted by user (`special/waiting.rs`): 64 MiB each. A server runs under a user of its own, so a program of the person cannot use up its share. Over the share, writing waits or gives `EAGAIN`; an empty channel still passes one piece of at most 4 KiB.

### Questions that take long

`net_resolve` may wait 15 s for `net_policy_server`, and holds one of the 64 reply places meanwhile: 4 at a time for one program and 16 for all; the others wait their turn.

### Metrics (`exo_perf_read`)

Messages sent and received, sends that found a full mailbox (each attempt), calls to servers and those whose time ran out, and futex waits and wakes (from the futex table's own counters).

### IRQ Notification Helper

`send_irq_notification(endpoint: &IpcEndpoint, irq: u8, wave_gen: u64) -> Result<(), IpcError>` sends a bounded, non-blocking 9-byte payload (`[irq, wave_gen_le_bytes..]`) via `channel::raw::try_send_raw_nowait`.
