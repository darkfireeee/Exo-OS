# `input_server` — Stratum 1 Input Event Broker & Seat Focus Guardian (Endpoint `11`)

> **Source of truth:** `servers/input_server/src/{lib,main,protocol,queue,subscribers}.rs`, `libs/exo-wire/src/input.rs`, `kernel/src/security/ipc_policy.rs`, and `servers/ipc_router/src/exocordon.rs`.

`input_server` (`exo-input-server`, `#![no_std]`, zero heap allocation) runs in hardware Ring 3 (DPL 3, logical Stratum 1, `critical: true`) on canonical endpoint `11` (`INPUT_SERVER_ENDPOINT = 11`) and brokers keyboard and pointer events between logical Stratum 1 hardware drivers and authorized display/terminal consumers:

1. **Zero-Trust Confinement, Stale-Frame Scrubbing, and Reply Anti-Spoofing** (`protocol.rs`, `lib.rs`): zeroes `InputRequest` before every `SYS_IPC_RECV`, rejects frames shorter than `INPUT_REQ_MIN_HEADER_SIZE` (`8` bytes -> `EINVAL`), rejects `sender_pid == 0` (`EACCES`), validates `reply_endpoint` ownership (`0`, `sender_pid`, or `(sender_pid << 32) | chan` -> `EPERM` with zero reply on cross-PID spoofing), blocks `EXO_RESTRICT_SANDBOX_FULL` on **all** opcodes including heartbeat, blocks `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes, and immediately detaches any subscriber slots or keyboard focus owned by a quarantined PID.
2. **Service-Class-Based Routing & Per-PID Subscription Quota** (`subscribers.rs`): replaces spoofeable magic channel-ID filtering with kernel-attested `ServiceClass` capabilities (`SVC_TTY_SERVER` / `SVC_EXOSH` -> keyboard only; `SVC_FB_SERVER` -> mouse only; `SVC_EXO_COMPOSITOR` / `SVC_INIT_SERVER` -> keyboard + mouse). Caps each non-init PID at `MAX_SUBSCRIBERS_PER_PID = 2` (within `MAX_SUBSCRIBERS = 8`) so a single client cannot starve other seat services. Re-checks `peer_restrictions(owner_pid)` on every delivery and immediately evicts quarantined or dead (`ESRCH` / `ENOENT` / `EBADF`) subscribers while tolerating transient `EAGAIN` backpressure.
3. **Anti-Hijack Keyboard Seat Focus & Zero Backpressure Keystroke Leakage** (`subscribers.rs`, `lib.rs`): restricts `INPUT_MSG_GRAB_KBD` strictly to seat managers (`InitServer`, `ExoShield`, `FbServer`, `ExoCompositor` — explicitly blocking `Exosh` and `TtyServer`), requires non-zero `reply_endpoint` when acquiring focus (`EINVAL`), requires focus ownership or supervisor privilege to release focus (`EPERM`), and **never falls through to background subscribers or the shared `InputQueue`** when the focused holder experiences transient mailbox backpressure (`EAGAIN` -> accounts drop and returns `EAGAIN`).
4. **Producer ACL, Wire Event Validation, and Device-Filtered FIFO Queue** (`protocol.rs`, `queue.rs`, `lib.rs`): authorizes `INPUT_MSG_PUSH` only for `InitServer`, `Ps2Driver`, `UsbServer` (keyboard + mouse), and `FbServer` (keyboard paste only -> `EPERM` on mouse events), validates `device` (`1` or `2`), `state` (`0` or `1`), and `modifiers` (`0x00..=0x0F`), and provides `InputQueue::pop_matching()` (`128` slots) so keyboard-only and mouse-only consumers polling via `INPUT_MSG_POLL` never steal each other's queued events.
5. **Non-Deadlocking Replies & Clean Respawn** (`protocol.rs`, `main.rs`): replaces blocking `flags = 0` sends with bit-1-safe `ipc_send_timeout_flags(12)` for control replies and `ipc_send_timeout_flags(4)` for subscriber delivery, consolidates all state into one `InputService` struct (eliminating hidden global `UnsafeCell` aliasing), exits with code `127` on endpoint registration failure, and installs `ring1_panic_exit_handler!` so `init_server` respawns `input_server` on panic.

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/input_server/src/lib.rs` | Public `#![no_std]` library crate exposing `InputService`, `DispatchContext`, `DispatchOutcome`, `InputStatsSnapshot`, ACL helpers (`is_supervisor`, `is_input_producer_class`, `is_input_producer`, `is_kbd_focus_manager`), `dispatch_request_with()`, and `dispatch_request()` (imported directly by `tests/ring1-unit`). |
| `servers/input_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), endpoint `11` registration (`exit_failed` code `127`), single-threaded IPC event loop, bounded reply delivery, and `ring1_panic_exit_handler!`. |
| `servers/input_server/src/protocol.rs` | Endpoint ID (`11`), `INPUT_MSG_STATS = 0x126`, compile-time wire size assertions (`8 / 16 / 28 / 32` bytes), `VALID_MODIFIERS_MASK = 0x0F`, `validate_reply_endpoint()`, `validate_input_event()`, stale-payload-safe `recv_request()`, and bit-1-safe `send_input_reply()`. |
| `servers/input_server/src/queue.rs` | Bounded `128`-slot `InputQueue` with `dropped_events` accounting and FIFO-preserving `pop_matching(wants_keyboard, wants_mouse)`. |
| `servers/input_server/src/subscribers.rs` | `InputOps` trait + `KernelInputOps` backend, `subscriber_caps()` service-class filter, `8`-slot `SubscriberTable` (`MAX_SUBSCRIBERS_PER_PID = 2`), anti-hijack `set_kbd_focus()`, quarantine-aware `deliver_event()`, and `DeliverOutcome::FocusedBackpressure` isolation. |

---

## 2. Cross-Module Boundary (Code Truth)

| Peer / Layer | Direction & Exact Contract |
| :--- | :--- |
| **Producers (`ps2_driver`, `usb_server`, `fb_server`)** | Push `InputRequest { msg_type: INPUT_MSG_PUSH, reply_endpoint: 0, event }` to endpoint `11`. Ring 0 `kernel/src/syscall/table/ipc/channel.rs` stamps the authenticated `sender_pid` onto `[0..4]`. `ps2_driver` and `usb_server` push keyboard + mouse; `fb_server` pushes fallback keyboard paste events only. |
| **Subscribers (`exo_compositor`, `fb_server`, `tty_server`, `exosh`)** | Register a PID-owned stream endpoint (`(pid << 32) | chan`) and send `INPUT_MSG_ATTACH`. On success (`status == 0`), `input_server` suppresses the control reply (`reply_target = 0`) so no empty `InputReply` pollutes the event stream. `exo_compositor` uses `INPUT_MSG_GRAB_KBD` (`value = 1, reply_endpoint = stream_ep` to grab; `value = 0, reply_endpoint = 0` to release). |
| **IPC Policy (`ipc_policy.rs` / `exocordon.rs`)** | `InputServer` has 9 bidirectional edges: `InitServer`, `DeviceServer`, `Ps2Driver`, `UsbServer`, `TtyServer`, `FbServer`, `ExoShield`, `Exosh`, and `ExoCompositor`. All other classes are blocked in Ring 0 and rejected with `EPERM` inside `input_server`. |
| **Supervision (`init_server`, `exo_shield`)** | Declared `critical: true` in `CANONICAL_SERVICES` (`/sbin/exo-input-server`, depends on `ipc_router`, `device_server`). Supervisors may query `INPUT_MSG_STATS`, force-release keyboard focus (`INPUT_MSG_GRAB_KBD` with `value = 0`), or force-detach all slots of a target PID (`INPUT_MSG_DETACH` with `event._pad = target_pid.to_le_bytes()`). |

---

## 3. IPC Wire Protocol

Requests arrive in `exo_syscall_abi::InputRequest` (`[sender_pid: u32, msg_type: u32, reply_endpoint: u64, event: InputEventWire]`, `32` bytes `#[repr(C)]` with `InputEventWire` spanning bytes `16..28` before 4 bytes of alignment padding; `InputEventWire` is `12` bytes: `[device: u8, state: u8, code: u16, value: i16, ascii: u8, modifiers: u8, _pad: [u8; 4]]`). Replies use the `32`-byte `exo_syscall_abi::InputReply` (`[status: i64, event: InputEventWire, queue_depth: u32, _pad: [u8; 4]]`).

All opcodes first pass the global Zero-Trust gate in `dispatch_request_with()`:
- `sender_pid == 0` -> `EACCES` (no reply)
- `received_bytes < 8` -> `EINVAL` (no reply)
- `!validate_reply_endpoint(sender_pid, reply_endpoint)` -> `EPERM` (no reply)
- `EXO_RESTRICT_SANDBOX_FULL` -> `EPERM` (including heartbeat) + detaches all slots/focus of `sender_pid`
- `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` -> `EPERM` on all opcodes except `INPUT_MSG_HEARTBEAT` + detaches all slots/focus of `sender_pid`

| Opcode | Name | Min Size | Authorization & Semantics |
| :---: | :--- | :---: | :--- |
| `0x120` | `INPUT_MSG_PUSH` | `28 B` | Producers (`InitServer`, `Ps2Driver`, `UsbServer` for kbd+mouse; `FbServer` for keyboard only -> `EPERM`). Validates `device` (`1..=2`), `state` (`0..=1`), `modifiers` (`0..=0x0F`) -> `EINVAL`. Delivers to exclusive focus or class-matched subscribers; buffers in `InputQueue` only on `NoSubscribers` (`ENOBUFS` when full); returns `EAGAIN` without leaking on `FocusedBackpressure`. Fire-and-forget when `reply_endpoint == 0`. |
| `0x121` | `INPUT_MSG_POLL` | `8 B` | Authorized subscriber classes (`EPERM` otherwise). Pops oldest queued event matching caller's device class (`EAGAIN` when none). |
| `0x122` | `INPUT_MSG_HEARTBEAT` | `8 B` | Any unconfined peer (`SANDBOX_FULL` rejected). Reply: `status = 0`, `queue_depth`, `_pad = (active_subscribers \| (kbd_focus_active << 8)).to_le_bytes()`. |
| `0x123` | `INPUT_MSG_ATTACH` | `16 B` | Authorized subscriber classes (`EPERM` otherwise), requires `reply_endpoint != 0` (`EINVAL`), caps at `2` slots/PID (`ENOMEM`). Suppresses reply on success (`reply_target = 0`). |
| `0x124` | `INPUT_MSG_DETACH` | `16 B` | Authorized subscribers or supervisors (`InitServer`, `ExoShield`). Detaches owned `reply_endpoint` (or all caller slots if `reply_endpoint == 0`). Supervisors may detach any `target_pid > 1` encoded in `event._pad`. |
| `0x125` | `INPUT_MSG_GRAB_KBD` | `28 B` | Seat managers (`InitServer`, `ExoShield`, `FbServer`, `ExoCompositor`; `Exosh` & `TtyServer` rejected with `EPERM`). `event.value != 0` acquires exclusive keyboard focus (requires `reply_endpoint != 0` -> `EINVAL`). `event.value == 0` releases focus only for the current owner or a supervisor (`EPERM`). Suppresses reply on success. |
| `0x126` | `INPUT_MSG_STATS` | `8 B` | Supervisors (`InitServer`, `ExoShield`) only (`EPERM`). Reply: `status = active_subscribers \| (kbd_focus_active << 16) \| ((dropped_events & 0x7FFF_FFFF) << 32)`, `queue_depth`, `_pad = denied_requests.to_le_bytes()`. |

---

## 4. Security & Correctness Invariants

1. **Zero Focused-Keystroke Leakage**: When `kbd_focus_endpoint` is active and returns transient `EAGAIN`/`ETIMEDOUT`/`ENOBUFS`, keystrokes are never broadcast to background `tty_server`/`exosh` subscribers and never pushed into the shared `InputQueue`.
2. **Quarantine Enforced at Delivery Time**: Even if a process attached before being quarantined by `exo_shield`, `deliver_event()` checks `peer_restrictions(owner_pid)` before every send and immediately evicts confined subscribers and revokes their focus.
3. **Class-Bound Filtering**: Device delivery (`keyboard` vs `mouse`) is bound strictly to kernel-attested `ServiceClass`, never to caller-selected channel numbers.
4. **Anti-Starvation Quota**: Each non-init PID is capped at `2` subscriber slots, preventing a compromised client from filling all `8` slots and starving `fb_server` / `tty_server` / `exo_compositor`.
5. **Non-Deadlocking IPC**: All control replies (`12 ms`) and event deliveries (`4 ms`) use `ipc_send_timeout_flags()`, preventing any stalled consumer from freezing system-wide input.

---

## 5. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-input-server crate with deterministic InputOps mock)
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-input-server --target x86_64-exo-userspace.json --offline \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# SAFETY contract audit & Semgrep rules
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i input_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/input_server
```
