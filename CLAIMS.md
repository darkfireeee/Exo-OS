# CLAIMS.md — Verifiable Technical Claims Matrix

This document enforces the **Code = Only Truth** policy for **Exo-OS**. Every technical claim made in `README.md` and `docs-en/` must be classified into one of four strict evidence columns with a reproducible command or exact artifact reference.

> **Positioning:** Exo-OS is a **reproducible research platform** focused on **ExoPhoenix** (Ring 0 fault survival and bounded service restart) and **hardware-enforced confinement**. It does **not** position itself as a general-purpose desktop replacement for Windows/Linux, nor as a certified sovereign/government operating system. A confined network appliance is deferred to **Phase 2**, pending completion of external demo reproducibility and first bare-metal boot verification.

---

## 1. Terminology & Public Claim Corrections

| Legacy Formulation | Current Verified Formulation |
| :--- | :--- |
| Coq formal proofs badge | **Removed** (`0` `.v` Coq files in the repository). |
| Minimal-TCB microkernel | **Hybrid Rust kernel** (`~177k` non-blank, non-comment lines across `775` `.rs` files in `kernel/src/`, release binary `~29.5 MiB`). |
| Hardware Ring 1 servers | **Logical Stratum 1** — system servers execute in hardware **DPL 3 / Ring 3** via `GDT_USER_CS64` / `GDT_USER_DS`. |
| 23–30 ms switch, O(1), seamless network | Nominal switch **`~10–12 ms`** (KVM), post-fault resurrection (`COLD_RESPAWN`) **`74–169 ms`**, TCP loopback reconvergence **`~354 ms`**; BLAKE3 verification (`4.1 MiB`) is **bounded**, not `O(1)`. |
| TLS 1.3 / mTLS termination | Internal key-exchange protocol (**`ExoIPC-KX`**); no standard X.509 TLS 1.3 / mTLS stack is integrated in Ring 3 yet. |
| 565 M formally verified states | **12 core TLA+ specification modules** (plus stress/composition variants); full composition simulated via **Monte Carlo (`565,076,967` states, `0` violations)** — **not** a formal proof of the Rust binary. |
| 100% Rust | **`pure` profile** ships without libc/musl (Rust + required hardware assembly); **`compat` profile** is kept separate and confined. |

---

## 2. Four-Column Claims Matrix

| Property / Claim | Proven Bare-Metal | Measured QEMU/KVM | TLA+ Abstract Model | Not Implemented | Reproduction / Reference |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **ExoPhoenix nominal dual-kernel switch** | — | ✅ `~10–12 ms` | `ExoPhoenixHandoff.tla` | — | `docs-en/security/exophoenix.md`, `make qemu` |
| **Post-fault resurrection (`COLD_RESPAWN`)** | — | ✅ `74–169 ms` | `ExoPhoenixHandoff.tla` | — | `docs-en/security/exophoenix.md` |
| **TCP loopback reconvergence after switch** | — | ✅ `~354 ms` | — | — | `docs-en/networking/exonet.md` |
| **BLAKE3 kernel integrity check (`4.1 MiB`)** | — | ✅ Bounded cost (not `O(1)`) | — | — | `kernel/src/exophoenix/`, `docs-en/security/exophoenix.md` |
| **First bare-metal boot verification (F10)** | — | — | — | ❌ Pending | `docs/EXOPHOENIX-BARE-METAL-CHECKLIST.md` |
| **Hardware isolation of system servers (DPL 3)** | — | ✅ (`GDT_USER_CS64`/`DS`) | `CapTokens.tla` | — | `kernel/src/arch/x86_64/` |
| **SMP boot sequence (18 steps)** | — | ✅ QEMU/KVM | `SmpBoot.tla` (`481` states) | — | `docs/Exo-OS-TLA+/SmpBoot.tla` |
| **IRQ routing & atomic invariants** | — | — | `IrqRouting.tla` (`524,288` states) | — | `docs/Exo-OS-TLA+/IrqRouting.tla` |
| **IOMMU fault queue (CAS-based)** | — | — | `IommuQueue.tla` (`34,790` states) | — | `docs/Exo-OS-TLA+/IommuQueue.tla` |
| **PCI claim & `do_exit()` 7-step teardown** | — | — | `PciDoExit.tla` (`37,133` states) | — | `docs/Exo-OS-TLA+/PciDoExit.tla` |
| **Context switch atomicity** | — | — | `ContextSwitch.tla` (`135,117` states) | — | `docs/Exo-OS-TLA+/ContextSwitch.tla` |
| **ExoFS crash consistency** | — | — | `ExoFS.tla` (`5,128` states) | — | `docs/Exo-OS-TLA+/ExoFS.tla` |
| **Kernel ExoShield + CapTokens invariants** | — | — | `ExoShield.tla`, `CapTokens.tla` (`107,584` states) | — | `docs/Exo-OS-TLA+/` |
| **Full TLA+ composition (Monte Carlo)** | — | — | `ExoOS_Full.tla` (`565,076,967` states, `0` violations) | — | `docs/Exo-OS-TLA+/ExoOS_Full.tla` |
| **Formal proof of the Rust binary (Coq/etc.)** | — | — | — | ❌ Not present (`0` `.v` files) | Verified via repo scan |
| **Standard X.509 TLS 1.3 / mTLS stack in Ring 3** | — | — | — | ❌ Not implemented (internal `ExoIPC-KX` only) | `servers/crypto_server/` |
| **Confined network appliance (Phase 2)** | — | — | — | ❌ Deferred | Deferred until bare-metal F10 |
| **Signed A/B OTA updates & CVE process** | — | — | — | ❌ Not implemented | Out of scope for research platform |
| **33 `std`-powered coreutils binaries** | — | ✅ Built in `target/exofs-rootfs/` | — | — | `ls userspace/apps/coreutils/src/bin/` |
| **Exo-OS constant audit (zero errors/warnings)** | — | ✅ Host check | — | — | `python3 tools/audit_constants.py` |
| **`cargo-deny` CI gate** | — | — | — | ⚠️ Tool not installed locally | Tracked in CI hygiene backlog |

---

## 3. Version Alignment Status

Workspace manifests (`Cargo.toml`, `libs/Cargo.toml`, `exo-boot/Cargo.toml`, and member crates), `bootloader/grub.cfg`, `README.md`, and `docs-en/` are unified on **`0.2.0`** (`v0.2.0 "Strata"`). Historical Git tags are preserved without rewriting history:

| Location | Current Value | Notes |
| :--- | :--- | :--- |
| `Cargo.toml` & `libs/Cargo.toml` (`[workspace.package]`) | `0.2.0` | Unified canonical workspace version |
| `bootloader/grub.cfg` | `v0.2.0` | Unified menu entry labels |
| `README.md` / `docs-en/` | `v0.2.0 "Strata"` | Matches workspace version |
| Historical Git tags (`git tag -l`) | `v0.1.0(elder&bobby)`, `v0.2-std-green`, `v0.7.0` | Preserved (no history rewrite) |

---

## 4. Verification Commands

Run inside Linux / **WSL2** from the repository root:

```bash
make test                        # Kernel invariants and unit tests
make test-exofs                  # ExoFS unit tests
make test-drivers                # Driver unit tests
python3 tools/audit_constants.py # Constant & magic-number audit
make qemu                        # Interactive QEMU/KVM graphical boot
make qemu-nographic              # Headless serial boot
```
