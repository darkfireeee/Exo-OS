# ExoShield — Kernel v1.0 & Logical Stratum 1 Server v1

Exo-OS has **two distinct components** named ExoShield. They are complementary layers, not the same codebase or specification:

1. **Kernel ExoShield v1.0** (`kernel/src/security/exo*.rs`) — Ring 0 boot sealing, hardware exploit mitigations, temporal capabilities, tamper-evident audit ledger, PMC telemetry, and NMI watchdog.
2. **ExoShield Server v1** (`servers/exo_shield/`) — Logical Stratum 1 (hardware DPL 3) NGAV / process-containment server registered on IPC endpoint `10`.

---

## Part A — Kernel ExoShield v1.0 (Ring 0)

### 1. Threat Model & Scope

| Threat Class | Vector | Outcome |
|---|---|---|
| Classic malware / rootkit | DPL 3 execution (Stratum 1–2) | Blocked (Rust isolation + IOMMU) |
| ROP / JOP / gadget chains | Control-flow hijacking | **Not prevented by hardware**: CET is not enabled yet (see ExoCage) |
| Driver → kernel escalation | DMA pivoting | Default-deny on unenumerated BDFs & `edu` (`F7`); strict translated NIC domain tracked in Phase 3 (`docs/SECURITY_MODEL.md`) |
| Credential harvesting | Kernel memory reads | KPTI hides the kernel from programs. PKS domains exist but no page belongs to one: they protect nothing yet |
| Unauthorized NIC exfiltration | Socket / MMIO / DMA | Policy locked at boot (`exoseal`); hardware translated NIC VT-d domain tracked in Phase 3 |
| Boot-window attack | Early boot steps | Closed (`exoseal` reverse-order boot seal) |
| Stratum 1 lateral movement | Unauthorized IPC | Blocked (122-route static `ipc_policy` allowlist) |
| Privilege accumulation | Persistent capabilities | Bounded (`exokairos` monotonic budgets & hidden TTLs) |
| Post-attack trace erasure | Audit log tampering | Critical events are never overwritten; refusals only by other refusals, 16 at most for one process. The log is lost when the machine stops |
| Control-flow violation | Any CET fault | Not detected while CET is off; the `#CP` handler (vector 21) exists but cannot fire |

Explicitly out of scope:
- Targeted Rowhammer attacks on non-ECC DRAM (ECC recommended).
- Compromised firmware or CPU microcode below Ring 0.
- Pre-deployment supply-chain compromise (partially mitigated by verified/measured boot).

### 2. Modules (`kernel/src/security/`)

| Module | File | Responsibility |
|---|---|---|
| **ExoSeal** | `exoseal.rs` | Reverse-order boot (`exoseal_boot_phase0` / `exoseal_boot_complete`), static NIC IOMMU DMA policy (`0x0A00_0000..0x0B00_0000`, locked against runtime modification), `verify_p0_fixes()`. Failure logs `BootSealViolation` to `ExoLedger` and triggers SSR handoff. |
| **ExoVeil** | `exoveil.rs` | Intel PKS (`IA32_PKRS`, MSR `0x6E1`) protection keys across domains `Default` (`0`), `Caps` (`1`), `Credentials` (`2`), and `TcbHot` (`4`). Revocation updates the MSR without TLB shootdowns. Active statically at boot and on ExoPhoenix handoff (`exoveil_revoke_all_on_handoff`). |
| **ExoCage** | `exocage.rs` | **Not enabled** (`KERNEL_CET_READY = false`): the kernel has no live supervisor shadow stack, no `SETSSBSY` on system call entry and no `ENDBR64` targets, so turning CET on crashed the CPU at boot. A CET-capable CPU boots with `DEGRADED_NO_CET` recorded. Existing code: Intel CET Shadow Stack + IBT (`CR4.CET`, `IA32_U_CET` `0x6A0`, `IA32_S_CET` `0x6A2`, `IA32_PL0_SSP` `0x6A4`, `IA32_INTERRUPT_SSP_TABLE` `0x6A8`). Allocates shadow stacks with a busy-bit supervisor token (Intel CET §3.4) stored in TCB `_cold_reserve[144]` (preserving hardcoded GI-01 offsets). `#CP` handler logs `CpViolation` to P0 and immediately raises `HANDOFF_FREEZE_REQ`. |
| **ExoKairos** | `exokairos.rs` | Inline constant-time temporal capabilities (`TemporalCap`). The real `deadline_tsc` is **never** exposed in the token; it lives in a kernel-only table, while the token carries a 16-byte truncated `HMAC-BLAKE3(oid \|\| deadline_tsc \|\| KERNEL_SECRET)` MAC. Atomic call and byte budgets decrement without IPC. Default TTLs: `NETWORK_SEND` 5 s, `FILE_WRITE` 30 s, `EXEC` 1 s, `IPC_CALL` 60 s, default 5 min. |
| **ExoLedger** | `exoledger.rs` | Append-only BLAKE3-chained audit log stored in SSR (`SSR_LOG_AUDIT_OFFSET = 0x8000`, 16 KiB). Contains an immutable P0 zone (`P0_ZONE_ENTRIES = 16`, never overwritten — saturates cleanly) for critical events (`CpViolation`, `IommuFault`, `HandoffTriggered`, `BootSealViolation`, `WatchdogExpired`) plus a circular ring buffer for operational events. ISR-safe (atomics, no allocation). |
| **ExoArgos** | `exoargos.rs` | Minimal PMC telemetry hook installed on `context_switch` out (`IA32_FIXED_CTR0`, `IA32_FIXED_CTR1`, L3 misses, branch mispredicts, RDTSCP). Uses fixed-point integer math (zero `f64`), comparing against `DECEPTION_THRESHOLD = 3500` (0.35 fixed-point) and logging anomalies to `ExoLedger`. |
| **ExoNmi** | `exonmi.rs` | Progressive APIC LVT NMI watchdog with 3 strikes before escalation to `ExoLedger` (`WatchdogExpired` P0) and ExoPhoenix handoff, avoiding single-jitter false positives. |
| **IPC Policy** | `ipc_policy.rs` | Static compile-time **122-route** default-deny `(src_class → dst_class)` allowlist enforced at syscall boundary (`send`/`call`) and mirrored by `servers/ipc_router/src/exocordon.rs`. |

### 3. Boot Sequence

```text
Phase 0: exoseal_boot_phase0()
  ├─ configure_nic_iommu_policy()     (static DMA whitelist, locked)
  ├─ exoveil_init()                   (PKS domains revoked default-deny)
  ├─ exocage_global_enable()          (refused: the kernel does not support CET yet)
  ├─ arm_watchdog(500 ms)             (boot-phase watchdog)
  └─ verify_p0_fixes()                (fail → BootSealViolation + SSR handoff)

Steps 1–17: Kernel A security subsystems initialize
  └─ integrity, capability, crypto, mitigations, audit, access_control,
     exoledger, exokairos secret, exoargos hook, exonmi, per-thread CET

Phase 1: exoseal_boot_complete()
  ├─ pks_restore_for_normal_ops()
  ├─ arm_watchdog(50 ms)
  └─ SECURITY_READY.store(true, Release)
```

### 4. Abstract Models (TLA+)

The kernel layer is modeled in `docs/Exo-OS-TLA+/ExoShield.tla` and `ExoShield_v1.tla` (abstract model checking only — not a proof of the Rust binary):
- **S1 `BootSafety`**: `¬SecurityReady ⟹ ¬NetworkEnabled ∧ ¬MutableFS`
- **S2 `IommuEnforced`**: all NIC DMA requests fall within `ALLOWED_DMA_REGION`
- **S3 `CetNoRop`**: threads with `CetEnabled` and valid shadow token cannot execute ROP
- **S4 `BudgetMonotonicity`**: capability use strictly decrements remaining budget
- **S5 `HandoffAtomicity`**: `¬(A_Active ∧ B_Active ∧ HandoffIncomplete)`
- **S6 `P0Immutability`**: logged P0 events are never overwritten

---

## Part B — ExoShield Server v1 (Logical Stratum 1 / DPL 3, Endpoint 10)

### 1. Module Layout (`servers/exo_shield/src/`)

```text
servers/exo_shield/src/
├── main.rs               # Entry point, module init, non-starvable IPC + drain loop
├── lib.rs
├── restore_sequence.rs   # ExoPhoenix switch preparation / recovery hook
├── subscription.rs       # Event subscription management
├── server/               # IPC protocol, gate, handlers, feed drain, pipeline, maintenance
│   ├── protocol.rs       # ShieldRequest (200 B), ShieldReply (64 B), msg types 0..=7
│   ├── gate.rs           # Access control & capability check wiring
│   ├── handlers.rs       # Command dispatch
│   ├── feed.rs           # SYS_EXO_SHIELD_DRAIN consumer
│   ├── pipeline.rs       # NGAV + ML inference + automatic containment
│   └── maintenance.rs    # Periodic scan & maintenance scheduling
├── ipc_gate/             # Active IPC policy, audit log, access checks
├── engine/               # Core scanning engine & realtime dispatcher
├── signatures/           # Signature DB, matcher, YARA rules, delegated Ed25519 updater
├── behavioral/           # Anomaly scoring, heuristics, profiler, sequence detector
├── ml/                   # Ensemble (Isolation Forest, Markov, MLP), features, inference
├── network/              # Firewall, IDS, DNS guard, traffic analysis
├── sandbox/              # Container, FS restriction, net isolation, syscall filter
├── hooks/                # Exec, memory, network, syscall event hooks
└── forensics/            # Memory dumps, timeline, incident reports
```

### 2. IPC Protocol (Endpoint `10`)

- **Public endpoint ID**: `10` (`EXO_SHIELD_ENDPOINT`). `EXO_SHIELD_POLICY_ID` is imported from `ipc_gate::policy::EXO_SHIELD_PID` (`10`) and asserted equal at compile time (fixing a historical collision with TTY endpoint `12`).
- **Runtime PID**: queried via `SYS_GETPID` at startup and stored in `RUNTIME_PID` because `exo_cap_check` requires `caller_pid == target_pid`.
- **Wire envelope**:
  - `ShieldRequest` (`200 B`): `sender_pid: u32`, `msg_type: u32`, `payload: [u8; 192]`. For privileged requests, `payload[172..192]` carries a 20-byte `ExoCapTokenWire`.
  - `ShieldReply` (`64 B`): `status: u32`, `data: [u8; 56]` (note: aligned struct size 64 bytes).

| `msg_type` | Name | Capability Requirement |
|---:|---|---|
| `0` | `SCAN_REQUEST` | Self-service for own PID; capability-gated when targeting another PID |
| `1` | `EVENT_REPORT` | Self-service for own PID; capability-gated when reporting on another PID |
| `2` | `QUARANTINE_CMD` | Always capability-gated |
| `3` | `THREAT_QUERY` | Self-service for own PID; capability-gated for `by_id`, `stats`, or third-party PIDs |
| `4` | `POLICY_UPDATE` | Always capability-gated |
| `5` | `HEARTBEAT` | Public, logged, and rate-limited |
| `6` | `PMC_ANOMALY_REPORT` | Always capability-gated |
| `7` | `AUDIT_QUERY` | Always capability-gated |

> **Doc-vs-code note:** Older `ExoShield_Server_v1.md` protocol tables listed only message types `0..=5`. The code in `servers/exo_shield/src/server/protocol.rs` also defines `PMC_ANOMALY_REPORT = 6` and `AUDIT_QUERY = 7`.

Reply status codes: `SHIELD_OK (0)`, `SHIELD_ERR_ARGS (1)`, `SHIELD_ERR_BUSY (2)`, `SHIELD_ERR_NOT_FOUND (3)`, `SHIELD_ERR_DENIED (4)`, `SHIELD_ERR_CAP (5)`, `SHIELD_ERR_NOT_CONTAINED (7)`.

### 3. Signature Updates (`signatures/update.rs`)

> **Doc-vs-code note:** An older April 2026 audit report flagged `signatures/update.rs` as using a local Ed25519/hash implementation. The current code **no longer verifies Ed25519 locally** — it delegates streaming verification to `crypto_server`.

Update verification flow:
1. Confirm `publisher_key` belongs to the local trusted key set.
2. Reconstruct the signed message (header with signature field zeroed + payload).
3. Stream the message to `crypto_server` (endpoint `4`, protocol v3, opcode `CRYPTO_VERIFY = 6`) via `VERIFY_OP_BEGIN (0)` → `VERIFY_OP_UPDATE (1)` → `VERIFY_OP_FINAL (2)` with chunk size `193` bytes (`200 - 7`).
4. Apply the update only on `CRYPTO_OK (0)`. A rollback stack of depth `8` snapshots is maintained locally.

### 4. Non-Starvable Maintenance Loop

In `servers/exo_shield/src/main.rs`, the IPC receive loop computes a bounded timeout (`MAINTENANCE_INTERVAL_MS = 200 ms`, even because bit 0 encodes `IPC_FLAG_TIMEOUT`). Even under a continuous IPC flood, `drain_shield_feed()` is forced after every 4 messages or whenever `monotonic_ms() >= next_maint_ms`, preventing starvation of kernel-to-shield telemetry.

### 5. Known Limitations

- The logical Stratum 1 (hardware DPL 3) `exo_shield` server itself does not have a dedicated formal TLA+ specification (existing TLA+ models cover the abstract kernel ExoShield layer; none constitute a formal proof of the Rust binary).
- Channels between services do not use TLS: `crypto_server` exposes an internal key-exchange protocol (**`ExoIPC-KX`**). X.509 TLS 1.3 exists for applications only ([tls](../networking/tls.md)).
