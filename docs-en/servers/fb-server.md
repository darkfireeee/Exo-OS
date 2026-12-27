# `fb_server` — Stratum 1 Framebuffer MMIO Guardian & Emergency Display Server (Endpoint `20`)

> **Source of truth:** `servers/fb_server/src/{lib,main,protocol,framebuffer,surface_table,vt_console,cursor,desktop}.rs`, `kernel/src/syscall/table/drivers`, `kernel/src/syscall/table/ipc/remote_memory.rs`, and `kernel/src/security/ipc_policy.rs`.

`fb_server` (`exo-fb-server`, `#![no_std]`, zero heap allocation) runs in hardware Ring 3 (DPL 3, logical Stratum 1, `critical: true`, ExoPhoenix Wave R1) on canonical endpoint `20` (`FB_SERVER_ENDPOINT = 20`) and serves as the sole framebuffer MMIO guardian and emergency display server:

1. **Zero-Trust Confinement, Stale-Payload Scrubbing, and Reply Anti-Spoofing** (`protocol.rs`, `lib.rs`): zeroes `FbRequest` before every `SYS_IPC_RECV` / `SYS_EXO_IPC_RECV_NB`, rejects frames shorter than `FB_REQ_HEADER_SIZE` (`32` bytes -> `EINVAL`), rejects `sender_pid == 0` (`EACCES`), validates that `reply_endpoint` belongs to `sender_pid` (`0`, `sender_pid`, or `(sender_pid << 32) | chan` -> `EPERM` on cross-PID spoofing), blocks `EXO_RESTRICT_SANDBOX_FULL` on **all** opcodes including heartbeat, blocks `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes, clamps inline payload lengths against `received_bytes - 32`, and sends all replies with bit-1-safe `ipc_send_timeout_flags(12)` (`12 ms`).
2. **Bounded `SurfaceGrant` Lifecycle & Zero-Leak Unmapping** (`surface_table/`): manages an 8-slot `SurfaceTable` (slot 0 reserved for the immutable system console `surface_id = 1`, `owner_pid = 0`; slots `1..=7` for dynamic surfaces). Enforces `validate_surface_dimensions()` (`1..=4096` per axis, checked `stride = width * 4`, 4 KiB-aligned `size_bytes <= 32 MiB`), rejects undefined high flag bits, enforces per-PID quota (`MAX_SURFACES_PER_CLIENT = 4` for non-compositor clients), rolls back `SYS_MMAP` if `SYS_EXO_MEM_MAP_PID` fails, and releases **both** local (`SYS_MUNMAP`) and remote (`SYS_EXO_MEM_MUNMAP_PID`) mappings on root compositor respawn, `DISPLAY_OP_DESTROY_SURFACE`, local UI window close, and dead-client reclamation (`ESRCH`/`ENOENT` during damage commit).
3. **Bounds-Checked Shadow Scanout & Honest Error Propagation** (`framebuffer.rs`, `surface_table/`, `vt_console.rs`, `cursor.rs`): `Framebuffer::is_present()` enforces 24-bit or 32-bit pixel depth (`bpp` in `{24, 32}`), `stride_pixels >= width`, and checked `height * stride_pixels * bpp <= size_bytes <= usize::MAX`. `flush_rect()` clamps byte ranges to `size_bytes` and copies trailing `< 8`-byte remainders. `commit_surface_damage_with()` verifies `dmg_y + dmg_h <= fb.height && band_end <= fb.size_bytes` before taking the `direct_shadow_copy` fast path, propagates `copy_from_pid` failures (never blitting stale memory on `EFAULT`), and keeps `surfaces[0].owner_pid == 0` immutable across `DISPLAY_OP_WAYLAND_WIRE`.
4. **Aligned Ring 0 `SYS_FRAMEBUFFER_INFO` Gate** (`kernel/src/syscall/table/drivers`): `is_framebuffer_info_authorized()` blocks confined callers (`SANDBOX_FULL | NO_RING1_CRITICAL_IPC -> EPERM`) and restricts pre-registration init-root child access strictly to `fb_server` / `fb-server` / `exo-fb-server` / `exo_fb_server` binary names so sibling root children cannot hijack `FB_INFO_AUTHORIZED_PID` before endpoint `20` is registered.
5. **Single-Owner Service State & Clean ExoPhoenix Respawn** (`lib.rs`, `main.rs`): consolidates `SurfaceTable`, `Console`, and `DesktopState` inside one `FbService` struct (eliminating hidden cross-module global `UnsafeCell` aliasing), sizes the batched synchronous commit ACK queue to `BATCH_DRAIN_MAX + 1 = 65` entries (zero dropped replies), exits with code `127` on endpoint registration failure, and installs `ring1_panic_exit_handler!` so `init_server` respawns `fb_server` instead of spinning forever on panic.

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/fb_server/src/lib.rs` | Public `#![no_std]` library crate exposing `FbService`, `DispatchContext`, `FbStatsSnapshot`, ACL helpers (`is_root_compositor_caller`, `is_surface_client_caller`, `is_display_info_peer`), `dispatch_request_with()`, and `dispatch_request()` (imported directly by `tests/ring1-unit`). |
| `servers/fb_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), boot framebuffer mapping (`SYS_FRAMEBUFFER_INFO` + `SYS_MMIO_MAP` + RAM shadow `SYS_MMAP`), endpoint `20` registration, `input_server` mouse stream attachment, batched IPC drain (`BATCH_DRAIN_MAX = 64`), atomic shadow-cursor scanout, and `ring1_panic_exit_handler!`. |
| `servers/fb_server/src/protocol.rs` | Canonical endpoint ID (`20`), extra opcodes (`FB_MSG_HEARTBEAT = 0`, `FB_MSG_STATS = 0x144`), surface limits (`4096x4096`, `32 MiB`, `4` surfaces/client), `FB_REQ_HEADER_SIZE = 32` compile-time assertion, `validate_reply_endpoint()`, stale-payload-safe `recv_request()` / `recv_request_nb()`, and bit-1-safe `send_fb_reply()`. |
| `servers/fb_server/src/framebuffer.rs` | `Framebuffer` geometry validation (`is_present()`), 24/32-bit shadow/MMIO pixel helpers, bounds-checked `flush_rows()` / `flush_rect()` (`rep movsq` burst + byte tail), and VirtIO-GPU 1.2 hardware presence probe (`probe_virtio_gpu_status()`, endpoint `13`). |
| `servers/fb_server/src/surface_table/` | `SurfaceOps` trait + `KernelSurfaceOps` syscall backend, `validate_surface_dimensions()`, 8-slot `SurfaceTable`, paired local+remote `unmap_surface_slot()`, Z-ordered window compositing, `direct_shadow_copy` root scanout, and fallback pointer hit-testing. |
| `servers/fb_server/src/vt_console.rs` | Emergency VT100 terminal console (`Console`), ANSI SGR/cursor parser, damage rectangle coalescing, and text selection/clipboard extraction without global static aliasing. |
| `servers/fb_server/src/cursor.rs` | 12x18 software pointer sprite (`MouseState`), shadow-only cursor save/restore/draw (eliminating MMIO flicker), and bounded clipboard storage. |
| `servers/fb_server/src/desktop/` | Stratum 1 fallback desktop shell (rendered only when Stratum 2 `exo_compositor` does not own an active root surface), bottom dock, kickoff launcher, and RTC/telemetry overlays. |

---

## 2. Ring 0 / Stratum 1 / Stratum 2 Boundary (Code Truth)

| Boundary | Exact Implementation in Code |
| :--- | :--- |
| **Framebuffer Info (`SYS_FRAMEBUFFER_INFO`)** | `kernel/src/syscall/table/drivers::sys_framebuffer_info` enforces `is_framebuffer_info_authorized()`: requires `caller_pid != 0`, rejects confined callers (`SANDBOX_FULL \| NO_RING1_CRITICAL_IPC -> EPERM`), allows `ServiceClass::FbServer` and `ServiceClass::InitServer`, and during pre-registration startup allows only a direct root child of `init_server` whose PCB binary name starts with `fb_server`, `fb-server`, `exo-fb-server`, or `exo_fb_server`. Ownership is latched atomically in `FB_INFO_AUTHORIZED_PID` (reclaimable only if the previous owner is `Zombie`/`Dead`/exiting) and also registers the physical framebuffer claim for `SYS_MMIO_MAP`. |
| **Remote Surface Grants (`SYS_EXO_MEM_MAP_PID`, `MUNMAP_PID`, `COPY_FROM_PID`)** | `kernel/src/syscall/table/ipc/remote_memory.rs` gives each server only what it uses: `fb_server` may map new surfaces (never with `MAP_FIXED`), unmap what it has mapped, and read only the surfaces that it has granted. Nobody reaches the memory of `init`, `crypto_server`, `exo_shield` or `net_policy_server`. `fb_server` maps a matching anonymous RW surface grant into the client PID (`shm_handle`) plus a local backing buffer (`virt_addr`) and copies damaged bands on `DISPLAY_OP_COMMIT_DAMAGE`. |
| **Stratum 2 Wayland Compositor (`servers/exo_compositor`)** | All Wayland wire parsing, `/run/user/wayland-0` `AF_UNIX` socket I/O, `SCM_RIGHTS` FD passing, and client `wl_shm` pools live exclusively in Stratum 2 (`exo_compositor`, zero MMIO). `exo_compositor` obtains a single fullscreen borderless root surface (`DISPLAY_SURFACE_FLAG_ROOT_DESKTOP`) from `fb_server`, renders into it, and issues `DISPLAY_OP_COMMIT_DAMAGE` and `DISPLAY_OP_MOVE_WINDOW` (cursor position updates). |
| **VirtIO-GPU Hardware Probe (`virtio_drivers`, Endpoint `13`)** | On the first `DISPLAY_OP_GET_INFO`, `framebuffer::probe_virtio_gpu_status()` queries endpoint `13` (`VIRTIO_MSG_STATUS`) and sets bit 31 of `FbReply._pad` if VirtIO-GPU 1.2 hardware is active. `ENABLE_VIRTIO_GPU_IPC_NOTIFY` is currently `false`; active display scanout flushes shadow RAM directly to the linear framebuffer MMIO aperture. |

---

## 3. IPC Wire Protocol

Requests arrive in `exo_syscall_abi::FbRequest` (`[sender_pid: u32, msg_type: u32, reply_endpoint: u64, a: u64, b: u64, data: [u8; 208]]`, 32-byte fixed header + up to 208 inline bytes = 240 bytes total). Replies use the 16-byte `exo_syscall_abi::FbReply` (`[status: i64, len: u32, _pad: u32]`).

All opcodes first pass the global Zero-Trust gate in `dispatch_request_with()`:
- `sender_pid == 0` -> `EACCES`
- `!validate_reply_endpoint(sender_pid, req.reply_endpoint)` -> `EPERM`
- `EXO_RESTRICT_SANDBOX_FULL` -> `EPERM` (including heartbeat)
- `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` -> `EPERM` on all opcodes except `FB_MSG_HEARTBEAT`

| Opcode | Name | Request Fields | Authorization & Reply (`status >= 0`) |
| :---: | :--- | :--- | :--- |
| `0` | `FB_MSG_HEARTBEAT` | None | Any unconfined peer (`SANDBOX_FULL` rejected). Reply: `status = 0`, `len = active_surfaces`, `_pad = fb_present \| (root_compositor_active << 1) \| (gpu_hw_active << 2)`. |
| `0x140` | `FB_MSG_WRITE` | `a = byte_len`, `data[..n]` | Console classes (`InitServer`, `TtyServer`, `FbServer`, `Exosh`, `ExoCompositor`). Clamps `n = req.a.min(received_bytes - 32)`. Writes to VT100 when no root compositor is active. Reply: `status = 0`, `len = n`. |
| `0x141` | `FB_MSG_CLEAR` | None | Console classes. Clears emergency VT100 console when no root compositor is active. Reply: `status = 0`. |
| `0x142` | `FB_MSG_SCROLL` | `a = lines` | Console classes. Scrolls emergency VT100 console by `a as u32` lines when no root compositor is active. Reply: `status = 0`. |
| `0x143` | `FB_MSG_SET_CURSOR` | `a = col`, `b = row \| (visible << 63)` | Console classes. Updates VT100 cursor position and visibility when no root compositor is active. Reply: `status = 0`. |
| `0x144` | `FB_MSG_STATS` | None | Supervisors & compositor (`PID 1`, `InitServer`, `ExoShield`, `ExoCompositor`). Reply: `status = active_surfaces \| (root << 16) \| (fb_present << 17) \| (gpu << 18) \| (wire_msgs << 32)`, `len = denied_requests`, `_pad = total_allocated_kib`. |
| `0x5001` | `DISPLAY_OP_GET_INFO` | None | Inbound `ipc_policy.rs` peers (`InitServer`, `ExoShield`, `TtyServer`, `FbServer`, `Exosh`, `ExoCompositor`, `DeviceServer`, `InputServer`, `VirtioDriver`). Returns `ENODEV` if framebuffer is absent; otherwise `status = (width << 32) \| height`, `len = bpp`, `_pad = (format & 0x7FFF_FFFF) \| (gpu_hw_active << 31)`. |
| `0x5002` | `DISPLAY_OP_CREATE_SURFACE` | `a = width \| [ROOT_DESKTOP (bit 63)]`, `b = height` | Rejects undefined high bits (`EINVAL`), invalid dimensions (`1..=4096`, `EINVAL`), or `> 32 MiB` (`ENOMEM`). Root desktop flag requires `InitServer` or `ExoCompositor` (`EPERM`); normal surfaces require `InitServer`, `ExoCompositor`, `Exosh`, `TtyServer`, or `ExoShield` and obey `MAX_SURFACES_PER_CLIENT = 4`. Reply: `status = shm_handle (or virt_addr)`, `len = surface_id`, `_pad = stride_bytes`. |
| `0x5003` | `DISPLAY_OP_DESTROY_SURFACE` | `a = surface_id` | Rejects `surface_id <= 1` (`EINVAL`) and non-owners (`EPERM`; `PID 1` and `ExoShield` may destroy any dynamic surface). Unmaps both local and remote backing memory. Reply: `status = 0` (or `ENOENT`). |
| `0x5004` / `0x5005` | `DISPLAY_OP_COMMIT_DAMAGE` / `DISPLAY_OP_FLIP` | `a = (surface_id << 32) \| (y << 16) \| x` (or legacy `a = surface_id`), `b = (h << 16) \| w` | Surface owner or supervisor (console classes for `surface_id = 1`). Copies damaged band from client address space (reclaiming slot + unmapping on `ESRCH`/`ENOENT`, propagating `EFAULT`), updates shadow buffer, and queues synchronous ACK sent **after** MMIO flush. Reply: `status = 0`. |
| `0x5006` | `DISPLAY_OP_MOVE_WINDOW` | `a = x`, `b = y` | `InitServer` or `ExoCompositor` only (`EPERM`). Validates `a <= u32::MAX && b <= u32::MAX` (`EINVAL`). Updates hardware/shadow cursor coordinates when root compositor is active. Reply: `status = 0`. |
| `0x5007` | `DISPLAY_OP_SET_BRIGHTNESS` | Any | Not implemented on generic linear/VirtIO framebuffer; honestly returns `ENOSYS`. |
| `0x5010` | `DISPLAY_OP_WAYLAND_WIRE` | `a` (or `b`) `= byte_len`, `data[..n]` | Console classes (`EPERM` otherwise). Compatibility boot registration for `exosh`; increments `wire_messages_processed` without modifying `surfaces[0].owner_pid`. Reply: `status = 1` (if `n >= 8`, else `0`), `len = n`. |

---

## 4. Security & Correctness Invariants

1. **No Cross-PID Reply Mailbox Injection**: `validate_reply_endpoint()` rejects any non-zero `reply_endpoint` that does not match `sender_pid` or `(sender_pid << 32) | chan`, preventing forged replies to `init_server` (endpoint `1`) or other services.
2. **Zero Surface Memory Leaks**: Every path that replaces, destroys, rolls back, or reclaims a dynamic surface invokes paired `munmap_local` and `munmap_remote`, preventing 8-16 MiB virtual/physical memory leaks on `exo_compositor` respawns or client crashes.
3. **Immutable System Console Ownership**: Slot `0` (`surface_id = 1`, `owner_pid = 0`) cannot be destroyed (`EINVAL`) and cannot have its `owner_pid` overwritten via `DISPLAY_OP_WAYLAND_WIRE`.
4. **Strict Scanout Bounds**: Both `Framebuffer::is_present()`, `flush_rect()`, `blit_root_compositor_rect()`, and `direct_shadow_copy` verify row/byte bounds against `size_bytes` and `fb.height` before any raw pointer or `copy_from_pid` write.
5. **Non-Deadlocking Batched ACKs**: Synchronous `COMMIT_DAMAGE` replies are queued in a `BATCH_DRAIN_MAX + 1` (`65`-slot) array and flushed after shadow-to-MMIO scanout using `ipc_send_timeout_flags(12)`.

---

## 5. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-fb-server crate with deterministic SurfaceOps mock)
cargo test -p exo-ring1-unit

# Kernel GI-03 & SYS_FRAMEBUFFER_INFO alignment unit tests
cargo test -p exo-os-kernel --lib gi03_alignment_tests --target x86_64-unknown-linux-gnu -Z panic-abort-tests

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-fb-server --target x86_64-exo-userspace.json --offline \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# SAFETY contract audit & Semgrep rules
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i fb_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/fb_server kernel/src/syscall/table/drivers
```
