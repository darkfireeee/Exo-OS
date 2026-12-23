# `exo_shield` — Stratum 1 NGAV, Containment & Forensics Server (Endpoint `10`)

> **Source of truth:** `servers/exo_shield/src/{lib,main,subscription,restore_sequence}.rs`, `servers/exo_shield/src/server/{mod,protocol,gate,pipeline,handlers,feed,maintenance}.rs`, `servers/exo_shield/src/{ipc_gate,sandbox,hooks,forensics,engine,signatures,behavioral,ml,network}/*`, `tools/check_phoenix_strata.py`, and `tests/ring1-unit/src/lib.rs`.

`exo_shield` (`exo-shield`, `#![cfg_attr(target_os = "none", no_std)]` library + `#![no_std] #![no_main]` binary, zero heap allocation) is the Stratum 1 security, behavioral NGAV, process containment, and forensics server executing in hardware Ring 3 (DPL 3, `SVC_EXO_SHIELD = 13`) on canonical endpoint `10`. It owns:

1. **Zero-Trust IPC access gate & audit trail** (`server/gate.rs`, `ipc_gate/{access,policy,audit}.rs`): enforces kernel Zero-Trust confinement (`EXO_RESTRICT_SANDBOX_FULL | EXO_RESTRICT_NO_RING1_CRITICAL_IPC`), capability-first authorization (`ExoCapTokenWire` at `payload[172..192]`), per-`(src_pid, dst_pid, msg_type)` rate limiting (including privileged callers), fail-closed argument parsing, and a 128-entry deterministic LE audit log.
2. **Non-starvable security event loop & Ring 0 feed** (`main.rs`, `server/{feed,maintenance,pipeline}.rs`): drains the kernel security ring (`SYS_EXO_SHIELD_DRAIN`) on a monotonic `200 ms` deadline, runs security hooks, per-PID behavioral profiling, and the 3-model ML ensemble (`MLP` + `IsolationForest` + `Markov`), and escalates to quarantine or `SIGKILL` containment while protecting critical PIDs (`pid <= 2 || pid == runtime_pid() || peer_service_class(pid) == SVC_IPC_BROKER`).
3. **Fail-closed containment & sandbox** (`sandbox/{container,fs_restriction,net_isolation,syscall_filter}.rs`): manages 64 full container slots (`FsPolicy::Strict` default) backed by a non-evictable 512-PID `QUARANTINED_PIDS` table, canonicalized path filtering with bounded `O(P * Q)` DP glob matching, fail-closed network isolation with CAS bandwidth accounting, and wraparound-safe syscall filtering.
4. **Runtime hooks, scanner, signatures & forensics** (`hooks/*`, `engine/*`, `signatures/*`, `forensics/*`): memory canary overflow & PID-scoped UAF checks, fork-exec chain depth tracking with cycle guard, network exfiltration/port-scan hooks, native Exo-OS + Linux dangerous syscall tracking, exact Q16 Shannon entropy scanning, non-diluting YARA and wildcard matchers, `crypto_server`-verified Ed25519 signature updates, 900-byte LE `IncidentReport` serialization, unified-lock 64 KB `MemoryDump` storage with compaction, and chronological `Timeline` correlation.
5. **Behavioral analytics, ML ensemble & network inspection** (`behavioral/*`, `ml/*`, `network/*`): corrected Q16 variance anomaly scoring, 600-syscall per-PID profiler, slot-reclaiming sequence FSM, 32->128->64->4 Q16.16 MLP + early-isolation 8-tree `IsolationForest` + warmup-safe anti-poisoning order-2 `MarkovChain`, exact Q8.8 Shannon entropy `DnsGuard`, priority-complete `Firewall`, `IDS`, and saturating `TrafficAnalyzer`.
6. **ExoPhoenix Stratum 1 recovery coordination** (`subscription.rs`, `restore_sequence.rs`): enforces Stratum 1 restore wave SLAs (`R0 <= 150 ms`, `R1 <= 250 ms`, `R2 <= 150 ms`; total `550 ms <= 750 ms` hard budget), preserves `expected_mask` on IPC send failures, and gates Stratum 2 handoff on all three waves succeeding.

---

## 1. Module Architecture

| Path | Responsibility |
| :--- | :--- |
| `servers/exo_shield/src/main.rs` | `#![no_std] #![no_main]` entry point (`_start`), subsystem init, endpoint `10` registration, stale-payload-safe `SYS_IPC_RECV`, reply suppression (`sender_pid == 0` and async broker `EVENT_REPORT`), and bounded replies (`ipc_send_timeout_flags(12)`). |
| `servers/exo_shield/src/server/protocol.rs` | Opcodes (`0..=7`), 200-byte `ShieldRequest`, 60-byte `ShieldReply`, status codes (`0..=5, 7`), `IPC_REPLY_TIMEOUT_MS = 12`, `MAINTENANCE_INTERVAL_MS = 200`, and monotonic clock helpers. |
| `servers/exo_shield/src/server/gate.rs` | Zero-Trust confinement check (`peer_restrictions`), `ExoCapTokenWire` verification against `runtime_pid()`, and request audit recording. |
| `servers/exo_shield/src/server/pipeline.rs` | Hook dispatch, strictly per-PID feature extraction (`behaviour_data_for_event`), ML classification, protected-PID containment guards, and non-blocking audio alerts (`ipc_send_timeout_flags(0)`). |
| `servers/exo_shield/src/server/handlers.rs` | Wire handlers for all 8 opcodes and 11 `POLICY_UPDATE` subcommands with exact payload-length validation and integrated YARA evaluation in `SCAN_REQUEST`. |
| `servers/exo_shield/src/server/{feed,maintenance}.rs` | Ring 0 `SYS_EXO_SHIELD_DRAIN` ingestion and periodic scan/cleanup maintenance. |
| `servers/exo_shield/src/ipc_gate/{access,policy,audit}.rs` | Capability-first access classifier, 64-rule priority/specificity/fail-closed policy engine, 64-slot `(src, dst, msg_type)` rate limiter, and 128-entry audit ring with `AUDIT_FILTER_ANY_MSG_TYPE = u32::MAX` and 40-byte LE export. |
| `servers/exo_shield/src/sandbox/{container,fs_restriction,net_isolation,syscall_filter}.rs` | 64-slot container manager + non-evictable 512-PID quarantine set, path canonicalization & bounded DP glob matcher, fail-closed network policy & CAS bandwidth limiter, and syscall filter. |
| `servers/exo_shield/src/hooks/{memory_hooks,exec_hooks,net_hooks,syscall_hooks}.rs` | Live canary overflow & PID-scoped UAF detection, fork-exec chain cycle-guarded validation, single-burst `>= 10 MB` exfil detection, and 32-entry dangerous syscall tracker (including Exo-OS `307, 308, 312, 314, 340, 341`). |
| `servers/exo_shield/src/forensics/{report,memory_dump,timeline}.rs` | Deterministic 900-byte LE `IncidentReport` codec (checksum-verified, zero padding UB), single-lock 64 KB `MemoryDump` store with multi-eviction and compaction, and non-self-correlating chronological `Timeline`. |
| `servers/exo_shield/src/engine/{core,realtime,scanner}.rs` | Non-diluting `assess_pid`, violation escalation (`Throttle -> Quarantine -> Kill`), LRU risk/rate stores, and Q16 Shannon entropy + exact FNV-1a scanner. |
| `servers/exo_shield/src/signatures/{database,matcher,yara,update}.rs` | Active-count-synced signature DB, mid-buffer wildcard matcher, non-diluting YARA engine, and authenticated `crypto_server` (endpoint `4`, live PID resolved via `endpoint_owner_pid`) Ed25519 signature updates with version monotonicity. |
| `servers/exo_shield/src/behavioral/{anomaly,heuristic,profiler,sequence}.rs` | Q16 variance anomaly baseline with overflow-safe `isqrt`, pattern/metric heuristic rules, 600-syscall per-PID profiler, and slot-reclaiming sequence FSM. |
| `servers/exo_shield/src/ml/{features,model,inference,mlp,iforest,markov,ensemble,update,trained_weights}.rs` | Overflow-safe min-max/z-score scaling, Q16.16 MLP (`32->128->64->4`, binary asset `trained_weights.bin`), early-isolation 8-tree `IsolationForest`, warmup-safe anti-poisoning order-2 `MarkovChain`, weighted ensemble (`0.45 / 0.35 / 0.20`), and snapshot-popping `ModelUpdateManager`. |
| `servers/exo_shield/src/network/{dns_guard,firewall,ids,traffic_analysis}.rs` | Exact Q8.8 Shannon entropy DNS tunneling guard (fail-closed empty allowlist), priority-`u16::MAX` & `pid == 0`-safe firewall, `AlertSeverity::Info` + 64-byte-pattern IDS, and saturating flow/burst traffic analyzer. |
| `servers/exo_shield/src/{subscription,restore_sequence}.rs` | ExoPhoenix Stratum 1 subscriber and 3-wave restore coordinator (`check_phoenix_strata.py` invariants). |

---

## 2. IPC Wire Protocol

Requests arrive in a 200-byte `ShieldRequest` (`[sender_pid: u32 LE, msg_type: u32 LE, payload: [u8; 192]]`) zeroed before every `SYS_IPC_RECV` and sliced to exact received `payload_len`. Replies use a 60-byte `ShieldReply` (`[status: u32 LE, data: [u8; 56]]`) sent via `ipc_send_timeout_flags(12)`.

| Opcode | Name | Authorization | Request Payload (minimum / layout) | Reply (`status == 0`) |
| :---: | :--- | :--- | :--- | :--- |
| `0` | `SCAN_REQUEST` | Self-scan public (rate-limited); cross-PID requires cap at `[172..192]` | `[0..4]` `target_pid` (`!= 0`), `[4]` `scan_type`, `[5]` `priority`, `[6..10]` `data_len`, `[10..]` inline bytes (or `[10..22]` remote `(addr, len)` when `scan_type == 2 && data_len == 0`) | `[0..4]` `scan_id`, `[4..8]` `composite_score`, `[8]` `max_severity`, `[9]` `matched`, `[10..14]` `match_count` |
| `1` | `EVENT_REPORT` | Self (`target_pid == sender_pid`) public; cross-PID (including `ipc_router`) requires cap at `[172..192]` | `>= 29` bytes: `[0..4]` `target_pid` (`!= 0`), `[4]` `event_type`, `[8..12]` `opcode`, `[12..20]` `arg0`, `[20..28]` `arg1`, `[28]` `severity` | `[0..4]` `alert_id`, `[4]` `action`, `[5]` `rate_exceeded`, `[6]` `contained` (reply suppressed for `sender_pid == 0` and `ipc_router` / `SVC_IPC_BROKER`) |
| `2` | `QUARANTINE_CMD` | Cap required (`[172..192]`, rate-limited `200/win`) | `>= 5` bytes: `[0]` `cmd` (`0=contain`, `1=release`, `2=query`), `[1..5]` `target_pid` (`!= 0`; `cmd=0` denies `pid <= 2 \|\| pid == runtime_pid() \|\| SVC_IPC_BROKER`) | `cmd 0/1`: `[0]` `success`; `cmd 2`: `[0]` `is_contained`, `[1..5]` `active_threats` |
| `3` | `THREAT_QUERY` | `query_type 1/2` self (`target_pid == sender_pid`) public; cross-PID `1/2` and `0` (`BY_ID`) / `3` (`STATS`) require cap at `[172..192]` | `query_type == 3`: `>= 1` byte (with cap tail); `0/1/2`: `>= 5` bytes (`[1..5]` `id_or_pid != 0`) | Threat details, PID assessment `(score, level)`, or aggregate threat stats |
| `4` | `POLICY_UPDATE` | Cap required (`[172..192]`, rate-limited `200/win`) | Subcommands `0..=10`: IPC policy add/remove, scan/YARA signature add/remove, filter/scan profile, exec/net blacklist, signed signature update | Subcommand-specific ID/status in `data` |
| `5` | `HEARTBEAT` | Public (rate-limited `100/win`) | Empty | Uptime ticks, active threats, request counters |
| `6` | `PMC_ANOMALY_REPORT` | Kernel (`sender_pid == 0`) public; all userspace callers require cap at `[172..192]` | Hardware PMC anomaly report payload | Alert ID and containment action taken |
| `7` | `AUDIT_QUERY` | Cap required (`[172..192]`) | Filter/stats query (`msg_type = u32::MAX` wildcard; `0` matches `SCAN_REQUEST`) | Audit stats (`total`, `allowed`, `denied`, `rate_limited`) or matching entries |

Status codes: `0 = SHIELD_OK`, `1 = SHIELD_ERR_ARGS`, `2 = SHIELD_ERR_BUSY`, `3 = SHIELD_ERR_NOT_FOUND`, `4 = SHIELD_ERR_DENIED`, `5 = SHIELD_ERR_CAP`, `7 = SHIELD_ERR_NOT_CONTAINED`.

---

## 3. Security & Reliability Invariants

1. **Zero-Trust & Capability-First Authorization**: `server/gate.rs` rejects confined peers (`EXO_RESTRICT_SANDBOX_FULL | EXO_RESTRICT_NO_RING1_CRITICAL_IPC`) before policy evaluation. Privileged opcodes require a live `ExoCapTokenWire` validated by Ring 0 against `runtime_pid()` and remain bounded by `PRIVILEGED_RATE_LIMIT = 200` per window.
2. **Non-Evictable Quarantine & Protected System PIDs**: `sandbox/container.rs` tracks quarantined PIDs in a 512-slot `QUARANTINED_PIDS` set independent of the 64-slot `ContainerManager` LRU pool, so container pressure never un-quarantines an isolated process. `is_protected_pid()` (`pid <= 2 || pid == runtime_pid() || peer_service_class(pid) == SVC_IPC_BROKER`) prevents self-containment or killing `init_server` and `ipc_router` (even after ExoPhoenix cold respawn). In quarantine the kernel refuses every system call except `exit` and `exit_group` (and `sched_yield`, `getpid`, `clock_gettime`, which are not checked), so the process can end and its parent gets its status.
3. **Per-PID Telemetry Isolation**: `server/pipeline.rs` extracts ML feature vectors strictly from per-PID profiler, risk, and event metrics — never global hook counters — preventing one malicious process from poisoning ML scores of benign peers.
4. **Active ML Discrimination & Anti-Poisoning**: `ml/features.rs` clamps min-max scaling in `i128` before narrowing to `i32` (preventing high-value wrap-to-zero bypasses); `ml/iforest.rs` isolates outliers early instead of traversing fixed depth 5; `ml/markov.rs` avoids synthetic `(0, 0)` warmup trigrams and refuses to learn extreme anomalies (`>= 6` bits surprise).
5. **Memory-Safe Binary Codecs & Zero Missing `// SAFETY:`**: `forensics/report.rs`, `ipc_gate/audit.rs`, and `signatures/update.rs` serialize/deserialize wire structs via explicit little-endian byte layouts without unaligned pointer reads or struct-padding UB. Every `unsafe { }` block in `servers/exo_shield/src/` carries a `// SAFETY:` contract.

---

## 4. Verification

All commands run in WSL from the repository root:

```bash
# Crate unit tests (115 tests) and Stratum 1 integration/hardening unit tests
cargo test -p exo-shield --lib
cargo test -p exo-ring1-unit

# Bare-metal Stratum 1 target compilation check
cargo check -p exo-shield --target x86_64-exo-userspace.json \
  -Z json-target-spec -Z build-std=core,alloc,compiler_builtins \
  -Z build-std-features=compiler-builtins-mem

# CI invariant, safety-contract, and static-analysis gates
python3 tools/check_phoenix_strata.py
python3 tools/check_abi_sync.py
python3 tools/check_module_hygiene.py
python3 tools/audit_constants.py --fail-on-warn
python3 tools/scan_unsafe_contracts.py --dir servers --list | grep -i exo_shield
semgrep --config tools/semgrep-rules/exoos.yaml --error --no-git-ignore servers/exo_shield
```

Live QEMU compliance tests `VAR-03`, `VAR-06`, `VAR-07`, `VAR-09`, `VAR-10`, and `VAR-22` in `tests/exo-compliance/src/security_and_phoenix.rs` (with `IPC_FLAG_TIMEOUT` aligned to `exo_abi::IPC_FLAG_TIMEOUT = 0x0001` in `tests/exo-compliance/src/raw.rs` and `SANDBOX_FULL = 1 << 5`) validate forged `PHOENIX_WAKE_ENTROPY` rejection, `HEARTBEAT` burst liveness, unauthenticated `QUARANTINE_CMD` denial, `SYS_EXO_SHIELD_DRAIN` isolation, ExoCordon violation containment, multi-process stability, and the end of a quarantined process using legal `<= 240`-byte IPC envelopes.
