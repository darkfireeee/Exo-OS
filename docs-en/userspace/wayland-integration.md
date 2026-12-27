# Pure-Rust Wayland Integration (`wayland-rs`)

With native Rust `std` (`target_os = "exo"`), blocking `epoll`/`poll`, `SYS_MEMFD_CREATE`, shared physical page `mmap(MAP_SHARED)`, and `AF_UNIX` sockets with `SCM_RIGHTS` FD passing in place, Exo-OS builds and runs the pure-Rust `wayland-rs` workspace directly in userspace.

---

## 1. Architecture

```text
+--------------------------------------------------+
|          Wayland Clients & Servers               |
|  (wayland-client, wayland-server, exosh, apps)   |
+--------------------------------------------------+
                         │
                         ▼
+--------------------------------------------------+
|                wayland-backend                   |
|        (RS backend, pure-Rust wire protocol)     |
+--------------------------------------------------+
                         │
                         ▼
+--------------------------------------------------+
|                  exo-rustix                      |
|   (rustix compatibility patch for target_os=exo) |
+--------------------------------------------------+
                         │
                         ▼
+--------------------------------------------------+
|               Rust library/std                   |
|         (std::os::unix, std::os::exo::unix)      |
+--------------------------------------------------+
                         │
                         ▼
+--------------------------------------------------+
|              Exo-OS Kernel (Ring 0)              |
| - epoll (SYS_EPOLL_CREATE1, _CTL, _WAIT)         |
| - AF_UNIX (SYS_SOCKETPAIR, BIND, CONNECT, ACCEPT)|
| - SCM_RIGHTS FD transfer (SYS_SENDMSG, RECVMSG)  |
| - Shared memory (SYS_MEMFD_CREATE, MAP_SHARED)   |
+--------------------------------------------------+
```

---

## 2. Workspace Crates (`libs/wayland-rs/`)

`libs/wayland-rs/` is its own Cargo workspace (excluded from both the root `Cargo.toml` and `libs/Cargo.toml`). Verified workspace members from `libs/wayland-rs/Cargo.toml`:

| Crate | Role |
| :--- | :--- |
| `exo-rustix` | Dedicated `rustix` compatibility layer for `target_os = "exo"` (socket polling, `SCM_RIGHTS`, `memfd`) |
| `wayland-backend` | Wire protocol and event loop abstractions |
| `wayland-client` | Type-safe Wayland client library |
| `wayland-cursor` | Cursor theme parser and buffer loader |
| `wayland-egl` | EGL integration crate |
| `wayland-protocols` | Standard Wayland protocols (XDG shell, etc.) |
| `wayland-protocols-experimental` | Experimental Wayland protocol definitions |
| `wayland-protocols-misc` | Miscellaneous Wayland protocol definitions |
| `wayland-protocols-plasma` | KDE Plasma Wayland protocol definitions |
| `wayland-protocols-wlr` | wlroots Wayland protocol definitions |
| `wayland-scanner` | XML protocol code generator |
| `wayland-server` | Wayland compositor/server library |
| `wayland-sys` | C library FFI bindings crate (part of upstream workspace) |
| `wayland-tests` | Upstream protocol/integration test suite |

> **Doc-vs-code correction:** `docs/archive/wayland_rs_integration.md` listed only 7 crates (`wayland-backend`, `wayland-client`, `wayland-server`, `wayland-protocols`, `wayland-cursor`, `wayland-scanner`, `exo-rustix`). The actual workspace in `libs/wayland-rs/Cargo.toml` contains all **14 members** listed above.

Note that `servers/exosh/Cargo.toml` depends directly on `wayland-backend`, `wayland-client`, `wayland-server`, and `wayland-protocols` (with `features = ["client", "server"]`).

---

## 3. Kernel Support (Ring 0)

1. **`epoll` & `poll` Subsystem** (`kernel/src/syscall/fs_bridge/poll.rs`):
   - Supports `EPOLL_CTL_ADD`, `EPOLL_CTL_MOD`, and `EPOLL_CTL_DEL`.
   - Readiness polling for `EPOLLIN`, `EPOLLOUT`, `EPOLLERR`, `EPOLLHUP`, and `POLLHUP` with blocking timeouts (`timeout_ms > 0` or `-1`) and peer-close detection.

2. **Unix Domain Sockets & `SCM_RIGHTS`** (`kernel/src/syscall/fs_bridge/special/unix_socket/`):
   - `AF_UNIX` stream socket pairs and named filesystem sockets (such as `/run/user/wayland-0`).
   - Spinlock-protected byte and ancillary FD queues (`UnixSocketPairState`) with reference-counted endpoint tracking (`a_refs`/`b_refs`), EOF/`EPIPE` on peer close, and cleanup on `close`, `fork`, and `exit`.
   - Ancillary message serialization/parsing for `SOL_SOCKET = 1` / `SCM_RIGHTS = 1`, transferring both ExoFS object FDs and special FDs across process boundaries.

3. **Zero-Copy Shared Memory Pools (`wl_shm`)** (`kernel/src/syscall/table/memory.rs`, `kernel/src/syscall/fs_bridge/file_ops/`):
   - `SYS_MEMFD_CREATE` (`319`) creates anonymous ExoFS-backed memory files under `/tmp/.memfd_*`.
   - `SYS_MMAP` (`9`) with `MAP_SHARED` maps physical frames from the shared `EXOFS_SHARED_MAPPING_TABLE` (retaining frame references across `munmap` and `fork`) for zero-copy pixel buffers between Wayland clients and the compositor.

---

## 4. Verification

- **Cross-compilation:** Compiles cleanly against `x86_64-unknown-exo.json`.
- **Live Roundtrip (`exosh` → `exo wayland`):** Exercises OS multi-threading (`std::thread::spawn` + `PT_TLS` + `SYS_FUTEX`) and a full client–compositor roundtrip (`SYS_MEMFD_CREATE` + `mmap(MAP_SHARED)` + `wl_shm.create_pool` via `SCM_RIGHTS` + `wl_shm_pool.create_buffer` + `wl_surface.attach`/`damage`/`commit` + `xdg_wm_base`/`xdg_surface`/`xdg_toplevel` configure/ack_configure), verifying that an ARGB8888 pixel (`0xFF336699`) written by the client is read back by the compositor from its received shared-memory FD.
- **Compositor Integration:** `servers/exo_compositor` listens on `/run/user/wayland-0` via `epoll` and serves up to `MAX_WAYLAND_CLIENTS = 8` concurrent clients.
