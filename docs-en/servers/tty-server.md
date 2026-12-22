# `tty_server` — Stratum 1 TTY Line Discipline & Foreground Session Server (Endpoint `12`)

> **Source of truth:** `servers/tty_server/src/{lib,main,protocol}.rs`, `drivers/tty/src/line_disc.rs`, `libs/exo-wire/src/tty.rs`, `kernel/src/syscall/fs_bridge/special/tty_bridge.rs`, `kernel/src/ipc/rpc/raw.rs`, and `kernel/src/security/ipc_policy.rs`.

`tty_server` (`exo-tty-server`, `#![no_std]`, zero heap allocation) runs in hardware Ring 3 (DPL 3, logical Stratum 1, `critical: true`) on canonical endpoint `12` (`TTY_SERVER_ENDPOINT = 12`) and implements the `/dev/pts/0` terminal line discipline, foreground session tracking, keyboard stream consumption from `input_server`, and console output forwarding to `fb_server`:

1. **Eliminated Re-Entrant `&mut` Aliasing UB & Single-Owner Service State** (`lib.rs`, `main.rs`): replaces nested global `tty_mut()` calls (`handle_input -> complete_pending_read -> take_ready_line`) with one `TtyService` struct passed strictly by `&mut self` and an injectable `TtyOps` trait, removing `#![allow(dead_code, unused_variables)]`, adding `// SAFETY:` contracts on 100% of `unsafe` blocks, exiting with code `127` on endpoint registration failure, and installing `ring1_panic_exit_handler!` so `init_server` respawns `tty_server` on panic.
2. **Zero-Trust Confinement, `RawCallHeader` Bit-63 Enforcement, and Reply Anti-Spoofing** (`protocol.rs`, `lib.rs`): zeroes the receive buffer before every `SYS_IPC_RECV`, rejects `sender_pid == 0` (`EACCES`), requires kernel `RawCallHeader` frames (`magic = "EXOC"`) to carry non-zero `cookie` and a bit-63 kernel ephemeral `reply_ep` (`kernel/src/ipc/rpc/raw.rs`), validates PID ownership on direct `TtyRequest.reply_endpoint` (`validate_reply_endpoint`), clamps `TTY_MSG_WRITE` against `received_bytes - 32`, blocks `EXO_RESTRICT_SANDBOX_FULL` on **all** opcodes including `TTY_MSG_HEARTBEAT`, and blocks `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes.
3. **Class-Based Foreground Protection & Safe `Ctrl+C` / `Ctrl+D` Signal Handling** (`lib.rs`): replaces the brittle `sender_pid > 19` heuristic with `is_unprivileged_foreground_target(pid, class)` (`pid > 2 && class in {SVC_UNKNOWN, SVC_EXOSH}`), protecting respawned Ring 1 / Stratum 2 servers (even with PID `> 19`) from `foreground_pid` capture and `SIGINT`. Validates `TIOCSPGRP` (`req.b <= u32::MAX`, blocks background jobs from clearing another foreground PID), wakes **all** queued pending readers with `-EINTR` on `Ctrl+C` while sending `SIGINT` at most **once** per unique unprotected PID (clearing stale `foreground_pid` on `ESRCH`), and wakes blocked readers with `EOF` (`status = 0, signal = 4, len = 0`) on `Ctrl+D`.
4. **Dead-Reader Line Preservation & Non-Deadlocking IPC** (`protocol.rs`, `lib.rs`, `main.rs`): skips expired ephemeral readers (`ENOENT` / `ESRCH` / `EACCES`) in `complete_pending_read_with()` and restores typed input back into `self.ready` if no live reader accepts it. Replaces **all** blocking `flags = 0` `SYS_IPC_SEND` calls (`attach_input_stream`, `play_bell`, `send_raw_call_reply`, `send_tty_reply`) and raw timeout flags (`fb_write_all`) with bit-1-safe `ipc_send_timeout_flags(...)` (`20 ms` attach, `12 ms` replies, `4 ms` fb/audio), preventing an absent or stalled `audio_server` / client from freezing the terminal.
5. **Supervisor Observability & `exosh` Interactive Mode Compatibility** (`protocol.rs`, `lib.rs`): adds `TTY_MSG_HEARTBEAT (0x134)` and supervisor-only `TTY_MSG_STATS (0x135)` while preserving the raw+noecho suppression (`!canonical && !echo && pending_reads == 0`) required by `exosh`'s interactive line editor.

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/tty_server/src/lib.rs` | Public `#![no_std]` library crate exposing `TtyOps` trait, `PendingRead`, `TtyStatsSnapshot`, `TtyService`, ACL helpers (`is_unprivileged_foreground_target`, `is_input_injector_class`, `is_session_manager`, `is_supervisor`), `handle_input_with()`, `handle_input_event_with()`, `dispatch_request_with()`, and `dispatch_frame_with()` (imported directly by `tests/ring1-unit`). |
| `servers/tty_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), endpoint `12` registration (`exit_failed` code `127`), `KernelTtyOps` (`fb_server` write, `audio_server` bounded beep, `SYS_KILL`), `tty_input_stream` attachment to `input_server`, single-threaded IPC loop, and `ring1_panic_exit_handler!`. |
| `servers/tty_server/src/protocol.rs` | Canonical constants (`SERVER_ENDPOINT_ID = 12`, `TTY_MSG_HEARTBEAT = 0x134`, `TTY_MSG_STATS = 0x135`, ioctl codes `0x5401..0x5410`), compile-time layout assertions (`RawCallHeader = 24 B`, `TtyRequest = 216 B`, `TtyReply = 200 B`), bit-63 `parse_raw_call()`, safe `decode_tty_request()`, `validate_reply_endpoint()`, stale-buffer-safe `recv_raw_message()`, and bounded `send_raw_call_reply()` / `send_tty_reply()`. |

---

## 2. Cross-Module Boundary (Code Truth)

| Peer / Layer | Direction & Exact Contract |
| :--- | :--- |
| **Ring 0 `fs_bridge` (`kernel/src/syscall/fs_bridge/special/tty_bridge.rs`, `file_ops.rs`)** | `read()` / `ioctl()` on `/dev/pts/0` & `/dev/tty` invoke `ipc::rpc::call_raw` framing `RawCallHeader` (`magic = "EXOC"`, bit-63 ephemeral `reply_ep`) + 216-byte `TtyRequestWire`; `write()` invokes `tty_send` sending bare `TtyRequestWire` (`reply_endpoint = 0`). |
| **Input Stream (`input_server`, Endpoint `11`)** | `tty_server` registers `tty_input_stream` (`(self_pid << 32) \| 0x5454_5902`) and attaches via `INPUT_MSG_ATTACH` (`20 ms` timeout). `input_server` routes keyboard events only (`SVC_TTY_SERVER`) and suppresses attach reply. |
| **Display & Audio (`fb_server` ep `20`, `audio_server` ep `16`)** | Forwards console output to `fb_server` via `FB_MSG_WRITE` (`4 ms` timeout, bounded retry) and emits `AUDIO_MSG_BEEP` (`800 Hz`, `100 ms`, `4 ms` timeout) on BEL (`0x07`) without ever blocking. |
| **IPC Policy (`ipc_policy.rs` / `exocordon.rs`)** | `TtyServer` has 7 bidirectional edges: `InitServer`, `InputServer`, `FbServer`, `VfsServer`, `ExoShield`, `Exosh`, and `AudioServer` (plus Ring 0 kernel `fs_bridge` proxying user `/dev/pts/0` syscalls). |

---

## 3. IPC Wire Protocol

Incoming frames are either a Ring 0 `RawCallHeader` (`24` bytes, `magic = 0x4558_4F43`, `cookie != 0`, bit-63 ephemeral `reply_ep`) followed by `TtyRequest`, or a bare `TtyRequest` (`[sender_pid: u32, msg_type: u32, reply_endpoint: u64, a: u64, b: u64, data: [u8; 184]]`, `32`-byte header + up to `184` inline bytes = `216` bytes total). Replies use the `200`-byte `TtyReply` (`[status: i64, signal: u32, len: u32, data: [u8; 184]]`).

All requests first pass the global Zero-Trust gate:
- `sender_pid == 0` -> `EACCES`
- Forged `RawCallHeader` (non-ephemeral `reply_ep` or `cookie == 0`) or forged bare `reply_endpoint` -> silently dropped (`EPERM`, no reply)
- `EXO_RESTRICT_SANDBOX_FULL` -> `EPERM` (including heartbeat)
- `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` -> `EPERM` on all opcodes except `TTY_MSG_HEARTBEAT`

| Opcode | Name | Request Fields | Authorization & Semantics |
| :---: | :--- | :--- | :--- |
| `0x130` | `TTY_MSG_INPUT_BYTE` | `a = byte (0..=255)` | Input pipeline only (`InitServer`, `InputServer`, `Ps2Driver`, `FbServer`, `TtyServer`; `EPERM` otherwise; `EINVAL` if `a > 255`). Runs byte through `exo_tty::LineDiscipline`. |
| `0x131` | `TTY_MSG_READ_LINE` | None | Any unconfined caller. `RawCall`: updates `foreground_pid` only for unprivileged targets (`SVC_UNKNOWN` / `SVC_EXOSH`), returns ready line immediately or enqueues up to `4` pending canonical readers (`EAGAIN` if non-canonical or queue full). Bare request: non-blocking pop or `EAGAIN`. |
| `0x132` | `TTY_MSG_WRITE` | `a = byte_len`, `data[..n]` | Any unconfined caller. Clamps `n = a.min(available_data).min(184)`. Triggers bounded `AUDIO_MSG_BEEP` on `0x07`, writes to `fb_server` + debug log, returns `len = n`. |
| `0x133` | `TTY_MSG_IOCTL` | `a = ioctl_nr`, `b = arg` | `0x5401` (`TCGETS`): returns `signal = echo \| (canonical << 1)`. `0x5402..=0x5404` (`TCSETS*`): validates `b <= 3` (`EINVAL`), sets mode and flushes line buffer. `0x5410` (`TIOCSPGRP`): validates `b <= u32::MAX` (`EINVAL`), blocks protected PIDs (`<= 2` or Ring 1/Stratum 2 classes -> `EPERM`), enforces session manager or owner ACL (`EPERM`). Others -> `ENOTTY (-25)`. |
| `0x134` | `TTY_MSG_HEARTBEAT` | None | Any non-sandboxed caller. Reply: `status = 0`, `signal = mode_bits \| (pending_reads << 8)`, `len = ready_len`. |
| `0x135` | `TTY_MSG_STATS` | None | Supervisors (`InitServer`, `ExoShield`) only (`EPERM`). Reply: `status = ready_len \| (pending_reads << 16) \| (foreground_pid << 32)`, `signal = mode_bits \| (bell_count << 2)`, `len = denied_requests`. |

---

## 4. Security & Correctness Invariants

1. **Zero `&mut` Aliasing UB**: Eliminated re-entrant global `tty_mut()` borrows across `handle_input`, `complete_pending_read`, and `take_ready_line`.
2. **No Ring 1 Server `SIGINT` Capture**: Foreground eligibility uses kernel-attested `ServiceClass` (`SVC_UNKNOWN | SVC_EXOSH`, `pid > 2`) instead of a hardcoded `pid > 19` threshold.
3. **No Forged `RawCall` or Direct Reply Injection**: `parse_raw_call()` enforces bit-63 ephemeral reply endpoints (`kernel/src/ipc/rpc/raw.rs`), and direct requests enforce `validate_reply_endpoint()`.
4. **Zero Lost Input & Complete Wakeups**: `Ctrl+C` wakes all blocked readers once per PID, `Ctrl+D` wakes readers with EOF, and expired ephemeral readers never consume a ready line.
5. **Non-Deadlocking Outbound IPC**: Every `SYS_IPC_SEND` (`input_server`, `fb_server`, `audio_server`, RPC replies, direct replies) uses `ipc_send_timeout_flags(...)` with bit 1 clear.

---

## 5. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-tty-server crate with deterministic TtyOps mock)
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-tty-server --target x86_64-exo-userspace.json --offline \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# SAFETY contract audit & Semgrep rules
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i tty_server
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/tty_server
```
