# `audio_server` — Stratum 1 System Audio Server (Endpoint `16`)

> **Source of truth:** `servers/audio_server/src/{lib,main,protocol}.rs`, `drivers/audio/src/{lib,synth,hda,virtio_sound,dummy}.rs`, `libs/exo-wire/src/audio.rs`, `kernel/src/security/ipc_policy.rs`, and `servers/init_server/src/service_table.rs`.

`audio_server` (`exo-audio-server`, `#![no_std]`, zero heap allocation) runs in hardware Ring 3 (DPL 3, logical Stratum 1, ExoPhoenix Stratum 2 `TransientAsync`, `critical: false`) on canonical endpoint `16` (`AUDIO_SERVER_ENDPOINT = 16`) and mediates boot chimes, terminal bells, and ExoShield security alerts over Intel HDA hardware or an explicit sound-optional fallback:

1. **Eliminated Re-Entrant `&mut` Aliasing UB & Respawn-Safe Runtime** (`lib.rs`, `main.rs`): replaces nested `state_mut()` calls (`handle_play_sound`/`handle_beep` -> `get_active_device()`) with disjoint `AudioService` (owning `pcm_buffer`) and `HardwareAudioOps` (`HdaDriver` / `DummyAudioDevice`), exits with code `127` if endpoint registration fails, removes unused `spin`, replaces the infinite-spin panic handler with `ring1_panic_exit_handler!`, and adds `// SAFETY:` contracts to 100% of `unsafe` blocks across `servers/audio_server/` and `drivers/audio/`.
2. **Zero-Trust Confinement, 240-Byte Anti-`EMSGSIZE` Receive & Reply Anti-Spoofing** (`protocol.rs`, `lib.rs`): receives into a scrubbed full `IPC_KERNEL_MAX_MSG_SIZE` (`240`-byte) buffer before decoding via `decode_audio_request()` (preventing Ring 0 `InnerRing::dequeue()` head-of-line `EMSGSIZE` livelock on `200`-byte capability envelopes or `128`-byte `VAR-16` probes), uses timed `SYS_IPC_RECV` (`5_000 ms`), validates `received_bytes` per opcode, enforces `validate_reply_endpoint(sender_pid, reply_endpoint)` (blocking cross-PID and bit-63 reflector attacks with `reply_target = 0`), uses bit-1-safe bounded replies (`ipc_send_timeout_flags(12)`), rejects `sender_pid == 0` (`EACCES`), blocks `EXO_RESTRICT_SANDBOX_FULL` on **all** opcodes including `AUDIO_MSG_HEARTBEAT`, and blocks `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes.
3. **Granular Sound ACLs, Time-Bounded Security Alert Protection & Honest Error Propagation** (`lib.rs`):
   - `AUDIO_SOUND_SECURITY_ALERT (1)` is restricted strictly to supervisors (`InitServer`, `ExoShield`, `AudioServer`; `EPERM` for `Exosh`/`TtyServer`/`ExoCompositor`). While the alert plays (`~740 ms` monotonic window), non-supervisors cannot mute it (`AUDIO_MSG_STOP -> EPERM`) or drown it out (`BEEP`/`BOOT_COMPLETE -> EBUSY`); playback resumes automatically once the window expires or a supervisor calls `STOP`.
   - Rejects unknown `sound_id` and zero `freq_hz`/`dur_ms` with `EINVAL` (no false-positive `status = 0`), bounds beep duration to `10..=740 ms` (fitting inside the `65_536`-sample / `128 KiB` HDA buffer without silent tail truncation), and propagates `AudioError` honestly (`EIO` / `EINVAL` / `EBUSY`).
   - Adds `AUDIO_MSG_HEARTBEAT (3)` and supervisor-only `AUDIO_MSG_STATS (4)`.
4. **Hardware Driver Hardening (`drivers/audio/`)**:
   - `hda.rs`: validates `GCAP` (`!= 0xFFFF`, `num_oss > 0`, MMIO size `>= out_sd_offset + 0x20`), checks `send_verb()` completion timeouts, propagates mandatory DAC `0x02` and pin output errors in `init_codecs()`, frees DMA pages (`SYS_DMA_FREE`) on partial-init failure or `detach()`, validates `44_100 Hz` stereo format and `>= 8`-byte aligned PCM lengths (no zero-length BDL entries), stops and drains `SD_CTL.RUN` + clears W1C `SD_STS` before reprogramming streams.
   - `virtio_sound.rs`: removes the false-positive `Ok(())` stub (which copied PCM to RAM without virtqueue submission); honestly returns `DriverError::InvalidConfiguration` / `AudioError::HwError` until real VirtIO v1.2 virtqueue transport is implemented, so `audio_server` falls back explicitly to `DummyAudioDevice`.
   - `synth.rs`: adds smooth `5 ms` fade-in / `20 ms` fade-out anti-click shaping to `synthesize_security_alert()` and bounds it to `740 ms` (`128 KiB` DMA buffer).

---

## 1. Module Architecture

| File | Responsibility |
| :--- | :--- |
| `servers/audio_server/src/lib.rs` | Public `#![no_std]` library crate exposing `AudioOps`, `AudioBackendKind`, `DispatchOutcome`, `AudioStatsSnapshot`, `AudioService`, ACL helpers (`is_supervisor`, `is_security_alert_caller`, `is_boot_chime_caller`, `is_audio_client_caller`), and `dispatch_request_with()` (imported directly by `tests/ring1-unit`). |
| `servers/audio_server/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), endpoint `16` registration (`exit_failed` code `127`), Intel HDA PCI probe (`0x04:0x03`, `DeviceHandle::claim_and_map`) with silent `DummyAudioDevice` fallback, single-threaded IPC loop, and `ring1_panic_exit_handler!`. |
| `servers/audio_server/src/protocol.rs` | Canonical constants (`SERVER_ENDPOINT_ID = 16`, `AUDIO_MSG_HEARTBEAT = 3`, `AUDIO_MSG_STATS = 4`, beep clamps `100..=10_000 Hz`, `10..=740 ms`), layout assertions (`AudioRequest = 40 B`, `AudioReply = 24 B`), `validate_reply_endpoint()`, `decode_audio_request()`, `current_pid()`, stale-scrubbing 240-byte `recv_raw_message()`, and bounded `send_reply()`. |
| `drivers/audio/src/{hda,virtio_sound,dummy,synth}.rs` | Intel HDA 1.0a MMIO/BDL/DMA driver, honest VirtIO Sound unimplemented refusal, `DummyAudioDevice` fallback, and pure-integer `44.1 kHz` stereo PCM synthesizer. |

---

## 2. Cross-Module Boundary (Code Truth)

| Peer / Layer | Direction & Exact Contract |
| :--- | :--- |
| **IPC Policy (`ipc_policy.rs` / `exocordon.rs`)** | `AudioServer` (`ServiceClass::AudioServer = 16`, endpoint `16`) has 4 bidirectional ExoCordon edges: `InitServer`, `TtyServer`, `ExoShield`, and `Exosh` (plus `SVC_EXO_COMPOSITOR` / `SVC_AUDIO_SERVER` in server ACL). |
| **PCI Claim (`device_server` & Ring 0 `kernel/src/drivers/`)** | `SVC_AUDIO_SERVER` is one of the 6 hardware driver classes authorized for `SYS_PCI_CLAIM`; `audio_server` registers endpoint `16` (establishing `ServiceClass::AudioServer`) before invoking `DeviceHandle::claim_and_map()`. |
| **Callers (`init_server`, `tty_server`, `exo_shield`, `exosh`)** | `init_server` plays `BOOT_COMPLETE` at boot; `tty_server` sends `BEEP (800 Hz, 100 ms)` on BEL (`0x07`); `exo_shield` sends `BEEP (300 Hz, 150 ms)` on high threats and `SECURITY_ALERT` on critical threats; `exosh` runs `exo beep` / `exo chime` (`BOOT_COMPLETE`). All send fire-and-forget (`reply_endpoint = 0`). |
| **Compliance (`tests/exo-compliance`)** | `VAR-16` probes unauthorized Ring 3 `AUDIO_MSG_BEEP (1)` on `audio_server`, expecting rejection (`status = EPERM`). |

---

## 3. IPC Wire Protocol

Requests use the `40`-byte `exo_wire::AudioRequest` (`[sender_pid: u32, msg_type: u32, reply_endpoint: u64, a: u32, b: u32, _reserved: [u8; 16]]`); replies use the `24`-byte `exo_wire::AudioReply` (`[status: i64, _reserved: [u8; 16]]`).

Global Zero-Trust & anti-spoofing gate:
- `sender_pid == 0` -> `EACCES` (dropped, no reply)
- `received_bytes < 16` -> `EINVAL` (dropped, no reply)
- Invalid / cross-PID / bit-63 `reply_endpoint` -> `EPERM` (dropped, no reply)
- `EXO_RESTRICT_SANDBOX_FULL` -> `EPERM` (including `AUDIO_MSG_HEARTBEAT`)
- `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` -> `EPERM` on all opcodes except `AUDIO_MSG_HEARTBEAT`

| Opcode | Name | Request Fields (`min_bytes`) | Authorization & Semantics |
| :---: | :--- | :--- | :--- |
| `0` | `AUDIO_MSG_PLAY_SYSTEM_SOUND` | `a = sound_id` (`>= 20 B`) | `0` (`BOOT_COMPLETE`): `InitServer`, `ExoShield`, `ExoCompositor`, `Exosh`, `AudioServer` (`EBUSY` during active security alert for non-supervisors). `1` (`SECURITY_ALERT`): `InitServer`, `ExoShield`, `AudioServer` only (`EPERM` otherwise; arms `~740 ms` alert window). Unknown `sound_id` -> `EINVAL`. |
| `1` | `AUDIO_MSG_BEEP` | `a = freq_hz`, `b = dur_ms` (`>= 24 B`) | `InitServer`, `ExoShield`, `ExoCompositor`, `TtyServer`, `Exosh`, `AudioServer`. Rejects `a == 0 \|\| b == 0` (`EINVAL`), returns `EBUSY` during active security alert for non-supervisors, clamps to `100..=10_000 Hz` and `10..=740 ms`. |
| `2` | `AUDIO_MSG_STOP` | Header (`>= 16 B`) | Same callers as `BEEP`. Non-supervisors receive `EPERM` while a security alert window is active; supervisors clear the alert window immediately. |
| `3` | `AUDIO_MSG_HEARTBEAT` | Header (`>= 16 B`) | Any non-sandboxed caller. `_reserved`: `[0..4] self_pid`, `[4..8] 16`, `[8] backend`, `[9] alert_active`, `[12..16] total_plays`. |
| `4` | `AUDIO_MSG_STATS` | Header (`>= 16 B`) | Supervisors (`InitServer`, `ExoShield`) only (`EPERM`). `_reserved`: `[0] backend`, `[1] alert_active`, `[2..4] hw_errors`, `[4..8] sounds_played`, `[8..12] beeps_played`, `[12..16] denied_requests`. |

---

## 4. Verification

All commands run in WSL from the repository root:

```bash
# Host unit tests (real exo-audio-server + exo-audio-drivers crates with deterministic AudioOps mock)
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-audio-server --target x86_64-exo-userspace.json --offline \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# SAFETY contract audit & Semgrep rules
python3 tools/scan_unsafe_contracts.py --dir all --list | grep -iE "audio_server|drivers/audio"
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/audio_server drivers/audio
```
