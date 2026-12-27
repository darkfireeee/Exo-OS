# Kernel Types & ABI

Exo-OS separates shared contracts across four `#![no_std]` crates so that Ring 0 (`kernel/`), logical Stratum 1 (`drivers/`, `servers/`, executing in hardware DPL 3), and Stratum 2 / Ring 3 (`libs/`, `userspace/`, `library/std/`) share a single source of truth without circular dependencies.

---

## Contract Crate Stack

| Crate | Path | Dependencies | Role |
| :--- | :--- | :--- | :--- |
| `exo_types` | `libs/exo_types/` | `subtle` (no `blake3` / `chacha20poly1305`) | Fundamental kernel types: addresses, capabilities, `IpcMessage`, `ObjectId`, `FixedString`, `FixedVec`, `PollFd`, `EpollEventAbi`, `IoVec`, `SsrHeader`. |
| `exo-abi` | `libs/exo-abi/` | None (leaf crate) | Syscall numbers (`0..=551`), `errno` constants, `CapObjectType`, POSIX constants, and `syscall_arch` inline stubs. |
| `exo-wire` | `libs/exo-wire/` | `exo-abi` | Canonical `#[repr(C)]` IPC wire protocol layouts (`audio`, `crypto`, `display`, `input`, `ipc`, `net`, `netgrant`, `storage`, `tty`). |
| `exo-srv-rt` | `libs/exo-srv-rt/` | `exo-abi`, `exo-wire` | Shared logical Stratum 1 (DPL 3) `#![no_std]` micro-runtime (`_exo_ring1_entry`, `boot_log`, `register_endpoint`, `lookup_endpoint`, `recv_ipc_timeout`, `send_reply`, `peer_service_class`, `peer_restrictions`, panic handler macros). |
| `syscall_abi` | `servers/syscall_abi/` | Facade over `exo-abi`, `exo-wire`, `exo-srv-rt` | Backward-compatible re-export facade preserving `cap_abi`, `display_abi`, and `netgrant_abi` namespaces. |

> [!NOTE]
> `exo-srv-rt` is specifically for logical Stratum 1 (hardware DPL 3) `#![no_std]` servers and drivers. Stratum 2 / Ring 3 userspace applications using `std` rely on `libs/exo-rt/` (which provides `GenericTcb` TLS, 0-syscall `SignalTcb`, and `std` substrate hooks).

---

## Shared Fundamental Types (`libs/exo_types/`)

### Memory Addresses (`libs/exo_types/src/addr.rs`)

All three address types are `#[repr(transparent)]` newtypes with no implicit conversion from `PhysAddr` to `IoVirtAddr`:

| Type | Underlying | Meaning & Safety Rule |
| :--- | :---: | :--- |
| `PhysAddr(pub u64)` | `u64` | CPU-visible DRAM physical address. **Never** write into a device DMA register. Helpers: `offset()`, `align_up()`, `is_aligned()`. |
| `IoVirtAddr(pub u64)` | `u64` | Device-visible I/O virtual address translated by the IOMMU. **Only** address allowed in DMA registers; obtained only via `SYS_DMA_ALLOC` or `SYS_DMA_MAP`. `from_raw()` is `pub(crate)`. |
| `VirtAddr(pub usize)` | `usize` | Process virtual address (DPL 3 / userspace). `is_userspace()` checks `<= 0x0000_7FFF_FFFF_FFFF`. |

### Capabilities (`libs/exo_types/src/cap.rs`)

- **`Rights(pub u32)`**: Bitmask flags — `READ (0x01)`, `WRITE (0x02)`, `EXEC (0x04)`, `INSPECT (0x08)`, `GRANT (0x10)`, `ALL (0x1F)`, `NONE (0x00)`.
- **`CapabilityType` (`#[repr(u16)]`)**: Pure discriminant enum (no data-carrying variants, per `CORR-05`; parameters such as PCI BDF are encoded in `CapToken.object_id[0..3]`):
  - `IpcBroker = 1`, `MemoryServer = 2`, `DriverPci = 3`, `SysDeviceAdmin = 4`, `ExoFsAccess = 5`, `CryptoServer = 6`, `ExoPhoenix = 7`, `VfsServer = 8`, `SchedulerServer = 9`.
- **`verify_cap_token()`**: Uses `subtle::ConstantTimeEq` for constant-time comparison (`CORR-52`).

### IPC Envelope (`libs/exo_types/src/ipc_msg.rs`)

`IpcMessage` is a **locked 200-byte** `#[repr(C)]` envelope verified by compile-time assertions:

```text
Offset  Size    Field        Notes
[0]       4 B   sender_pid   Populated by the kernel (unforgeable from Ring 3)
[4]       4 B   msg_type     Protocol discriminant (per-server protocol)
[8]     192 B   payload      Inline data; final 20 B ([180..200]) reserved for ExoCapTokenWire
Total:  200 B
```

Key constants:
- `IPC_HEADER_SIZE = 8`
- `IPC_INLINE_PAYLOAD_SIZE = 192`
- `IPC_CAP_TOKEN_SIZE = 20`
- `IPC_ENVELOPE_SIZE = 200`
- `IPC_CAP_TOKEN_PAYLOAD_OFFSET = 172`
- `IPC_CAP_TOKEN_OFFSET = 180`

Data larger than 192 bytes is passed via shared memory handles allocated through `memory_server`.

### Other Modules in `libs/exo_types/`
- `constants.rs` (`EXOFS_PAGE_SIZE`, `ZERO_BLOB_ID_4K`)
- `epoll.rs` (`EpollEventAbi`)
- `error.rs` (`ExoError`)
- `fixed_string.rs` (`FixedString`, `PathBuf`, `ServiceName`)
- `fixed_vec.rs` (`FixedVec`)
- `ids.rs` (`Bdf`, `EndpointId`, `Pid`, `Tid`)
- `iovec.rs` (`IoVec`)
- `object_id.rs` (`ObjectId`)
- `pollfd.rs` (`PollFd`)
- `ssr_layout.rs` (`SsrHeader`, `SSR_BASE_PHYS`, `SSR_SIZE`, `SSR_MAGIC`, `SSR_MAX_CORES_LAYOUT`)

---

## System Call Number Space (`libs/exo-abi/src/numbers.rs`)

Total dispatch table size: **`SYSCALL_TABLE_SIZE = 552`** (numbers `0..=551`).

| Range | Category | Key Syscalls |
| :--- | :--- | :--- |
| `0..=299` | Linux x86_64 compatible I/O, FS, memory, signals, sockets, processes, epoll, timers | `SYS_READ (0)`, `SYS_WRITE (1)`, `SYS_OPEN (2)`, `SYS_MMAP (9)`, `SYS_RT_SIGACTION (13)`, `SYS_RT_SIGPROCMASK (14)`, `SYS_FUTEX (202)`, `SYS_EPOLL_WAIT (232)`, `SYS_OPENAT (257)`, `SYS_PIPE2 (293)` |
| `300..=399` | Native Exo-OS syscalls (IPC, memory sharing, caps, pledge, telemetry, BPF) | `SYS_EXO_IPC_SEND (300)` .. `SYS_EXO_IPC_LOOKUP (306)`, `SYS_EXO_MEM_COPY_* (307..=308)`, `SYS_EXO_MEM_SHARE (310)` .. `SYS_EXO_MEM_MPROTECT_PID (314)` (`311` is not served), `SYS_EXO_CAP_* (320..=323)`, `SYS_EXO_PLEDGE (324)`, `SYS_EXO_SHIELD_DRAIN (325)`, `SYS_EXO_DEBUG_* (340..=341)`, `SYS_EXO_PERF_* (342..=344)`, `SYS_EXO_LOG (350)`, `SYS_EXO_PROCESS_LIST (351)`, `SYS_EXO_PHOENIX_STATE_* (352..=353)`, `SYS_EXO_BPF (360)` |
| Linux `> 300` | Preserved Linux compatibility IDs | `SYS_GETCPU (309)`, `SYS_RENAMEAT2 (316)`, `SYS_GETRANDOM (318)`, `SYS_MEMFD_CREATE (319)`, `SYS_COPY_FILE_RANGE (326)`, `SYS_PREADV2 (327)`, `SYS_PWRITEV2 (328)`, `SYS_STATX (332)`, `SYS_OPENAT2 (437)`, `SYS_EPOLL_PWAIT2 (441)` |
| `500..=524` | Native ExoFS, framebuffer & ExoPhoenix | `SYS_EXOFS_PATH_RESOLVE (500)` .. `SYS_EXOFS_READDIR (520)`, `SYS_FRAMEBUFFER_INFO (521)`, `SYS_PHOENIX_FORCE (523)` (aliases: `SYS_EXO_PHOENIX_FORCE`, `SYS_EXO_RESURRECT`), `SYS_EXOPHOENIX_TEST (524)` |
| `530..=549` | GI-03 Hardware driver syscalls | See [Driver Framework](driver-framework.md#driver-syscalls-530549) |
| `550` | Network policy (phase 4) | `SYS_NET_RESOLVE (550)`: name resolution through the Arbiter, see [netpolicy](../networking/netpolicy.md) |
| `551` | Network | `SYS_NET_READY (551)`: `network_server` wakes the programs that wait for a socket |

Fast-path syscalls (`FAST_PATH_SYSCALLS`): `getpid`, `gettid`, `getuid`, `geteuid`, `getgid`, `getegid`, `getppid`, `clock_gettime`, `gettimeofday`, `getcpu`, `sched_yield`.

### Retired ExoFS Syscalls
Numbers `510` (`SYS_EXOFS_SNAPSHOT_LIST`), `515` (`SYS_EXOFS_QUOTA_QUERY`), `516` (`SYS_EXOFS_EXPORT_OBJECT`), and `517` (`SYS_EXOFS_IMPORT_OBJECT`) are retired: they return `ENOSYS` and must not be reused.
