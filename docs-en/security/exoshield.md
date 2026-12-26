# ExoShield — Kernel v1.0 & Logical Stratum 1 Server v1

Exo-OS has **two distinct components** named ExoShield. They are complementary layers, not the same codebase or specification:

1. **Kernel ExoShield v1.0** (`kernel/src/security/exo*.rs`) — Ring 0 boot sealing, hardware exploit mitigations, temporal capabilities, tamper-evident audit ledger, PMC telemetry, and NMI watchdog.
2. **ExoShield Server v1** (`servers/exo_shield/`) — Logical Stratum 1 (hardware DPL 3) server that watches what programs do with their rights and what files hold, on IPC endpoint `10`.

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
| Stratum 1 lateral movement | Unauthorized IPC | Blocked (101-route static `ipc_policy` allowlist) |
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
| **IPC Policy** | `ipc_policy.rs` | Static compile-time **101-route** default-deny `(src_class → dst_class)` allowlist enforced at syscall boundary (`send`/`call`) and mirrored by `servers/ipc_router/src/exocordon.rs`. |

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

## Part B — The `exo_shield` server (Logical Stratum 1 / DPL 3, Endpoint 10)

It holds a program that takes files hostage or sends them away, gives the files back, closes dangerous files, and confines a program that looks for a hole. See [`exo_shield`](../servers/exo-shield.md).
