# Exo-OS Security Architecture Overview

Exo-OS implements a defense-in-depth security model combining verified boot, hardware-enforced kernel invariants, capability-based access control, constant-time cryptography, and isolated logical Stratum 1 (hardware DPL 3) security services.

> **Important disambiguation** — Three distinct components share related names in the repository and must not be conflated:
>
> | Component | Location | Privilege / Scope | Responsibility |
> |---|---|---|---|
> | **ExoShield v1.0 (kernel)** | `kernel/src/security/exo*.rs` | Ring 0 (boot & runtime) | Hardware invariants (IOMMU, PKS), temporal capabilities, chained P0 ledger, NMI watchdog |
> | **`exo_shield` server** | `servers/exo_shield/` | Logical Stratum 1 (DPL 3), IPC endpoint `10` | Remembers who is refused things, confines the programs that look for a hole, and tells people |
> | **ExoPhoenix** | `kernel/src/exophoenix/`, `libs/exo-phoenix-ssr/` | Ring 0 dual-kernel (A/B) | Fault tolerance, SSR v7 handoff, Golden RAM Mirror, physical self-healing, resurrection |

See also:
- [File Tokens — A Program Has What It Was Given](./file-tokens.md)
- [ExoShield — Kernel v1.0 & Server v1](./exoshield.md)
- [ExoPhoenix — Dual-Kernel Fault Tolerance & Resurrection](./exophoenix.md)

---

## 1. Verified Boot Chain (`exo-verity`)

The bootloader (`exo-boot`) is a separate binary from the kernel. Runtime kernel protections do not execute before the kernel starts, so the bootloader-to-kernel trust link relies on a fail-closed Ed25519 signature check implemented in the shared crate **`libs/exo-verity/`** (reused identically by both `exo-boot` in `no_std` mode and `tools/kernel_signer` on the host in `std` mode).

> **Note:** Earlier documentation referred to `drivers/security/verity`; the crate lives at `libs/exo-verity/`.

### Structural Properties

1. **No fail-open stub** — `verify_image()` returns an explicit `KernelVerdict` enum rather than a `bool`:
   - `Verified` — usable key, valid marker, matching recomputed SHA-512, and `verify_strict` succeeded.
   - `Unsigned` — missing footer or `EXOSIG01` marker (tolerated only in permissive dev builds; refused in strict mode).
   - `Tampered` — signature present but invalid (mismatched hash, wrong key, or failed verification). **Always fatal, even in dev.**
   - `NoVerifierKey` — embedded key is all-zero, matches a known RFC 8032 test vector, or is not a valid curve point (fail-closed).
2. **Crypto always compiled in** — Ed25519 + SHA-512 verification is unconditionally linked; only the refusal policy is configurable on the caller side.
3. **Key provenance guard** — `key_is_usable()` is a `const fn` rejecting all-zero keys and both the RFC 8032 Test 1 public key and seed, enabling compile-time guards (`const _: () = assert!(...)`).
4. **Strict verification** — Uses `ed25519_dalek::VerifyingKey::verify_strict()` to reject weak/low-order keys and signature malleability (cofactor 8).

### Signature Footer Format (256 bytes, appended to ELF)

```text
[0x00..0x08]  "EXOSIG01" (8 B)    — magic marker
[0x08..0x48]  Ed25519 sig (64 B)  — signature over SHA-512(body)
[0x48..0x88]  SHA-512 (64 B)      — body digest (recomputed during verification)
[0x88..0x100] padding (120 B)
```

Signing workflow (`tools/kernel_signer` / `Makefile`):
- `make keygen-kernel` — generates an Ed25519 keypair; private seed goes to `.secrets/kernel_signing.seed` (`0600`, gitignored), public key to `exo-boot/src/kernel_loader/signing_key.rs`.
- `make sign-kernel` — idempotently appends the `EXOSIG01` footer (automatically run by `make build` / `make release` when the private seed is present).
- `make verify-kernel` — fails with non-zero exit status if the image verdict is not `Verified`.

### Fail-Closed Policy Matrix (`kernel_loader::verify::decide`)

| Verdict | Dev (permissive) | Strict (`secure_boot_required` / UEFI SB) |
|---|---|---|
| `Verified` | Boot | Boot |
| `Tampered` | **REFUSE** | **REFUSE** |
| `Unsigned` | Warn + boot | **REFUSE** |
| `NoVerifierKey` | Warn + boot | **REFUSE** |

---

## 2. Kernel Security Subsystem (`kernel/src/security/`)

### Module Layout

```text
kernel/src/security/
├── mod.rs                # Facade, SECURITY_READY atomic flag, re-exports
├── lifecycle.rs          # security_init(), periodic checks, ProductionSecurityStatus
├── ipc_policy.rs         # 101-route default-deny inter-service IPC allowlist
├── shield_feed.rs        # Non-blocking 256-entry ring buffer kernel → exo_shield
├── access_control/       # ObjectKind mapping and access checker
├── audit/                # Operational ring-buffer audit logger + syscall audit
├── capability/           # CapTable, CapToken, delegation, revocation, service_tokens
├── crypto/               # Pure-Rust no_std cryptographic primitives
├── stack_protector.rs    # The guard of the kernel stacks
├── integrity_check/      # runtime_check (.text/.rodata BLAKE3), secure_boot, code_signing
├── zero_trust/           # Per-PID lock-free restriction store + MLS policy engine
├── exoseal.rs            # Reverse-order boot seal + static NIC IOMMU policy
├── exoveil.rs            # Intel PKS (IA32_PKRS) domain revocation
├── exocage.rs            # Intel CET Shadow Stack + IBT + #CP trap handler (not enabled yet)
├── exokairos.rs          # Hidden-deadline temporal capabilities (HMAC-BLAKE3)
├── exoledger.rs          # BLAKE3-chained tamper-evident audit log (immutable P0 zone)
├── exoargos.rs           # Fixed-point PMC anomaly snapshot hook on context switch
└── exonmi.rs             # Progressive 3-strike APIC NMI watchdog
```

### Boot Initialization Order (`lifecycle.rs::security_init`)

Security initialization is orchestrated by `security_init(entropy)` in strict order (`SEC-INIT-01`, `SEC-INIT-02`). It brackets core initialization between `exoseal_boot_phase0()` and `exoseal_boot_complete()`, publishing `SECURITY_READY` with `Release` semantics (read with `Acquire` by APs and runtime checks):

1. `exoseal::exoseal_boot_phase0()` — locks NIC IOMMU policy, initializes PKS default-deny (`exoveil`), leaves CET off until the kernel supports it (`exocage`), arms boot watchdog, verifies P0 invariants.
2. `integrity_init()` — computes baseline BLAKE3 hashes for `.text` and `.rodata` before IRQs and measures boot sections into `secure_boot`.
3. `capability::init_capability_subsystem()` — initializes capability tables and revocation tracking.
4. `crypto_init()` — initializes the multi-source CSPRNG (`RDSEED`/`RDRAND` + TSC jitter + stack pointer, BLAKE3-conditioned).
5. `mitigations_init()` — configures the global stack canary. The kernel has had its random address since its first instructions (`arch/x86_64/boot/high_half.rs`).
6. `audit_init()` — initializes the operational audit ring buffer and default rules.
7. `access_control::init()` — registers `ObjectKind` mappings.
8. `exoledger::exo_ledger_init()` — initializes the BLAKE3-chained audit ledger in SSR.
9. `exokairos::init_kernel_secret()` — seeds the 32-byte kernel-only HMAC secret from `rng_fill` (falling back to BLAKE3 over the boot entropy, the slide of the kernel and the TSC, only if RNG fails).
10. `exoargos::exoargos_init()` — initializes PMC monitoring and installs `exoargos_context_switch_snapshot` on context switch out.
11. `exonmi::exonmi_init()` — initializes the progressive NMI watchdog.
12. `exocage::enable_cet_for_thread()` — enables per-thread CET on the current TCB if global CET is active (never, today).
13. `exoseal::exoseal_boot_complete()` — restores operational PKS domains and publishes `SECURITY_READY`.
14. `warn_if_not_production_hardened()` — emits a boot warning if any of the three production hardening flags is inactive.

### Production Hardening Status (`ProductionSecurityStatus`)

`lifecycle::production_security_status()` evaluates three conditions that must all be `true` for `is_hardened()`:
- `strict_exec_signatures` — Cargo feature `strict_exec_signatures` (rejects unsigned binaries in `do_execve()` instead of warning).
- `secure_boot_enforced` — `integrity_check::is_chain_verified()`: UEFI Secure Boot is enforcing **and** `exo-boot` checked the kernel signature. Always false when GRUB starts the kernel.
- `reference_hashes_embedded` — `!exophoenix::forge::kernel_a_hash_is_zero()`.

---

## 3. Access Control, Capabilities & Zero Trust

### Dual-Table Capability Model

Exo-OS enforces capabilities using two distinct, real tables:

| Domain | Backing Store | Mechanism |
|---|---|---|
| **ExoFS objects** (`FileInode`) | Per-process `pcb.cap_table` | `fd`-as-capability: rights derived from open flags (`RDONLY` never grants `WRITE`), `RIGHT_ADMIN` (bit 16) included in `ALL_RIGHTS = 0x0001_FFFF`, `CapTable::inherit_from_masked` strips `PRIVILEGED_RIGHTS` across `fork()` so only PID 1 retains FS root admin by default |
| **IPC endpoints** (`IpcEndpoint`) | `KERNEL_CAP_TABLE` + `SERVICE_CAP_META` | Verified on `sys_exo_ipc_send` via `verify::verify_typed` (generation + rights + type) and ownership check; `recv_ipc_message` enforces endpoint ownership (`caller_pid`); non-trusted callers always have `sender_pid` overwritten with `caller_pid` |

### Zero Trust & `pledge()`

- `kernel/src/security/zero_trust/process_state.rs` maintains a lock-free `[AtomicU64; 1024]` per-PID restriction store (monotonic, inherited on `fork()`, cleared on PID recycle).
- The dispatcher (`syscall/dispatch/`) calls `context_for_caller(pid, tid)` instead of using a static permissive context.
- Enforced syscall restrictions map to `NO_FORK`, `NO_EXEC`, `NO_NETWORK`, and `NO_PROCESS_CREATE`, returning `DenyAndAudit` and logging to `security::audit`.
- `SYS_EXO_PLEDGE` (`324`) lets userspace processes monotonically drop `PROC`, `EXEC`, and `INET` promises.

### IPC Policy Allowlist (`kernel/src/security/ipc_policy.rs`)

- Enforces a compile-time allowlist of **101 authorized `(src_class → dst_class)` routes** (default-deny, verified 1:1 against `servers/ipc_router/src/exocordon.rs` by `tools/check_ipc_policy_mirror.py`).
- Denials are audited to `ExoLedger` and return `EACCES`.
- `register_service_class` prevents dynamic PIDs from impersonating `Init` or `Broker`.

---

## 4. Cryptography Architecture

### Kernel Cryptography (`kernel/src/security/crypto/`)

- `blake3.rs` — BLAKE3: hash, keyed MAC and `derive_key` (`blake3` crate).
- `rng.rs` — the only random generator: `RDSEED` and `RDRAND`, what `exo-boot` has collected, the seed kept from the last start and uneven delays, mixed with BLAKE3; ChaCha20 gives the numbers, and its key changes each time.

Signatures are checked by `libs/exo-verity` (Ed25519, strict), and encrypted disks by `libs/exo-fscrypt` (ChaCha20 and BLAKE3; Argon2id for the password, in `exo-boot` only). Both are shared with the boot program and with the tools: one format, one check. See [ExoFS](../kernel/exofs.md#encryption).

> **No SSE in the kernel** — the usual crates for ChaCha20-Poly1305 and AES-GCM do not compile without these registers. ChaCha20 is written with 32-bit numbers, and checked against the examples of RFC 8439.

### Logical Stratum 1 Cryptography Service (`servers/crypto_server/`, Hardware DPL 3)

`crypto_server` (public IPC endpoint **`4`**, static policy PID **`5`**, dynamic runtime PID resolved via `SYS_GETPID`) is the sole logical Stratum 1 service (running in hardware **DPL 3 / Ring 3**) authorized to hold key material and expose cryptographic operations:

- **Opaque key handles** — raw key bytes are never exported across IPC; `keystore.rs` provides 64 slots, per-owner quota (8), 300 s TTL, DoD 5220.22-M 3-pass volatile shredding on drop/revoke, and **HKDF-BLAKE3** key rotation (`derive_key_hkdf`).
- **Keys of `crypto_server`**: made from the random numbers of the kernel, one use for each, and destroyed with their owner.
- **Protocol v3** — supports `CRYPTO_DERIVE_KEY`, `CRYPTO_RANDOM`, `CRYPTO_ENCRYPT`, `CRYPTO_DECRYPT`, `CRYPTO_HASH`, `CRYPTO_SIGN`, streaming `CRYPTO_VERIFY`, `CRYPTO_TLS_{INIT,HANDSHAKE,ENCRYPT,DECRYPT,CLOSE}`, `CRYPTO_KEY_{REVOKE,REVOKE_OWNER,ROTATE,STATS}`, and `PHOENIX_WAKE_ENTROPY`.
- **Capability gating (`CAP-01`)** — every request passes through `dispatch::authorize_request()` → `exo_cap_check(IPC_SEND, target_pid, IpcEndpoint)`. `PHOENIX_WAKE_ENTROPY` additionally requires `IPC_MANAGE` and `sender_pid == 0`; Ring 3 spoofing attempts fail with `CRYPTO_ERR_CAP` and are audited in `ExoLedger`.

---

## 5. Kernel → `exo_shield` Security Feed

`kernel/src/security/shield_feed.rs` provides a non-blocking, lock-light 256-entry ring buffer forwarding real kernel security events (`PROCESS`, `SYSCALL`, `MEMORY`, `NETWORK`, `IPC`, `CAPABILITY`) to the logical Stratum 1 (DPL 3) `exo_shield` server via `SYS_EXO_SHIELD_DRAIN`. If the server lags behind, the kernel drops events and increments `DROPPED` rather than blocking hot paths — kernel enforcement (`capability`, `zero_trust`, `ipc_policy`, `exoledger`) always remains authoritative.

---

## 6. Known Gaps & Deployment-Dependent Items

- **Root filesystem** — a kernel verified by `exo-boot` only runs the programs of a signed list (`/etc/exo/system.signed`). The settings of `/etc/exo`, `/etc/exo-tls`, `/etc/exonet` and `/etc/exoshield` are in the same list; the other files of `/etc` are preferences and are not covered. From the GRUB ISO, the kernel checks the disk only if it was built with the private key, and nobody checks the kernel.
- **`code_signing` PKI provisioning** — `verify_module_signature()` is real (BLAKE3 + Ed25519 strict verification) with compile-time guards against test/zero keys, but production key provisioning and loader enforcement remain deployment-dependent.
- **Default dev build flags** — `strict_exec_signatures` is disabled by default; production builds must pass `--features strict_exec_signatures`.
- **TLA+ abstract models scope** — TLA+ models (`ExoShield.tla`, `ExoShield_v1.tla`, `SmpBoot.tla`, `ExoPhoenixHandoff.tla`) check abstract kernel/boot invariants via TLC / Monte Carlo simulation, **not** the Rust binary or the logical Stratum 1 `exo_shield` scanning engine.
- **Hardware limits** — software OS defenses do not mitigate unmitigated Rowhammer without ECC DRAM, compromised firmware/microcode, or pre-deployment supply-chain compromise.
