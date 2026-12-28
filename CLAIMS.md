# CLAIMS.md — Verifiable Technical Claims Matrix

This document enforces the **Code = Only Truth** policy for **Exo-OS**. Every technical claim made in `README.md`, `docs/`, and `docs-en/` must be classified into one of four strict evidence columns with a reproducible command or exact artifact reference.

> **Positioning:** Exo-OS is a **reproducible research platform** focused on **ExoPhoenix** (Ring 0 fault survival and bounded service restart) and **hardware-enforced confinement**. It does **not** position itself as a general-purpose desktop replacement for Windows/Linux, nor as a certified sovereign/government operating system. A confined network appliance is deferred to **Phase 2**, pending completion of external demo reproducibility and first bare-metal boot verification (`F10`).

---

## 1. Terminology & Public Claim Corrections

| Legacy Formulation | Current Verified Formulation |
| :--- | :--- |
| Coq formal proofs badge | **Removed** (`0` `.v` Coq files in the repository). |
| Minimal-TCB microkernel | **Hybrid Rust kernel** (about `174,000` non-blank, non-comment lines across `743` non-test `.rs` files in `kernel/src/`; `185,000` across `776` total `.rs` files; release binary `~31.8 MiB`). |
| Hardware Ring 1 servers | **Logical Stratum 1** — system servers execute in hardware **DPL 3 / Ring 3** via `GDT_USER_CS64` / `GDT_USER_DS` (`kernel/src/arch/x86_64/gdt.rs:42-43`). |
| 23–30 ms switch, `O(1)`, seamless network | Nominal switch **`~10–12 ms`** (KVM), post-fault resurrection (`COLD_RESPAWN`) **`74–169 ms`**, TCP loopback reconvergence **`~354 ms`**; BLAKE3 verification (`4.10 MiB` uncached) is **bounded**, not `O(1)`. |
| TLS 1.3 / mTLS termination | X.509 TLS 1.3 client and server run in the application (`libs/exo-tls-client`), with a signed root store. No mTLS, and no production certificate issuance. Servers talk to each other through the kernel, that says who sends each message. |
| 565 M formally verified states | **12 core TLA+ specification modules** (plus stress/composition variants); full composition simulated via **Monte Carlo (`565,076,967` states, `0` violations)** — **not** a formal proof of the Rust binary. |
| 100% Rust | **`pure` profile** ships without `libc`/`musl` (Rust + required hardware assembly); **`compat` profile** is kept separate and confined. |

---

## 2. Four-Column Claims Matrix

| Property / Claim | Proven Bare-Metal | Measured QEMU/KVM | TLA+ Abstract Model | Not Implemented | Reproduction / Reference |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **ExoPhoenix nominal switch, asked for by a command** | — | ✅ `~10–12 ms` — one kernel, that checks and repairs itself; not the recovery from a fault | `ExoPhoenixHandoff.tla` | — | [`docs/EXOPHOENIX_BENCHMARK.md`](docs/EXOPHOENIX_BENCHMARK.md), `make qemu-phoenix-kvm` |
| **A second kernel that takes over when the first one fails** | — | ✅ QEMU TCG only — an untouched copy of the kernel starts in place of the one that failed, without the firmware. What was not saved yet goes from one kernel to the next: files are as they were, or those of the last save if this is damaged. **The programs that were running are lost**; the servers start again | `ExoPhoenixHandoff.tla` models another design | — | `kernel/src/exophoenix/spare.rs`, `scripts/qemu/run_replace_check.py` |
| **Post-fault resurrection (`COLD_RESPAWN`)** | — | ✅ `74–169 ms` | `ExoPhoenixHandoff.tla` | — | [`docs/EXOPHOENIX_BENCHMARK.md`](docs/EXOPHOENIX_BENCHMARK.md) |
| **Survival of a real Ring 0 fault, wherever it comes** | — | ✅ QEMU TCG only — faults at random in the delivered kernel, compared with Linux in the same machine: of 378 that had an effect, 95.8 % left everything at work, or all but one program; 5 machines were lost, and one program was given something wrong (five of these six causes are corrected since; the sixth, a damaged instruction that every system call goes through, is now found within milliseconds but can still give a wrong answer meanwhile; not measured again yet). Linux 6.8: 25.9 % of 112 | — | — | `scripts/qemu/run_fault_campaign.py`, `scripts/qemu/run_phoenix_pure_injection.py` on the unmodified `pure` image |
| **Repair of corrupted kernel code** | — | ✅ QEMU TCG only — found within a third of a second even if it brings no fault, a few milliseconds for the code that runs most | — | — | `kernel/src/exophoenix/vote.rs`, `scripts/qemu/run_phoenix_pure_injection.py --case text` |
| **Recovery from a Ring 0 deadlock with interrupts off (about 1 s)** | — | ✅ QEMU TCG only — also on a single processor, if the board has an HPET | — | — | `kernel/src/exophoenix/stall_watch.rs`, `kernel/src/security/exonmi.rs`, `scripts/qemu/run_phoenix_pure_injection.py --case deadlock --observe 16` |
| **Recovery from an endless Ring 0 loop with interrupts on (3 s)** | — | ✅ QEMU TCG only, a kernel lock held or not | — | — | `kernel/src/exophoenix/stall_watch.rs`, `scripts/qemu/run_phoenix_pure_injection.py --case loop --observe 16` |
| **Former versions of the files, that nobody can remove before their date** | — | ✅ QEMU TCG — one point an hour (2 days) and one a day (30 days); a program with every right cannot change them, nor their date. A removed file keeps its room until then | — | — | `kernel/src/fs/exofs/store/past.rs`, `scripts/qemu/run_versions_check.py` |
| **Verified boot: firmware → `exo-boot` → kernel** | — | ✅ QEMU TCG + OVMF Secure Boot — altered or unsigned kernels are refused; the programs of the root filesystem are covered by a signed list, the settings in `/etc` are not; the GRUB ISO verifies nothing | — | — | `make uefi-image`, `scripts/qemu/run_verified_boot.py` |
| **Programs run at the same time on several processors** | — | ✅ QEMU TCG and Bochs — several processors share the kernel for the usual calls (files, folders, pipes, sockets, memory, `fork`, the end of a program), one at a time for the others; checked under load, during ExoPhoenix switches | — | — | `kernel/src/scheduler/smp/placement.rs`, attacks `VAR-30` and `VAR-31` in `tests/exo-compliance/src/cores.rs`, `scripts/qemu/run_load_check.py` |
| **Wi-Fi** | — | — | — | ❌ No driver for any card. The software half (WPA2 station) is checked against the real `hostapd`, without a radio | `libs/exo-wifi`, `scripts/wifi/run_wifi_check.py`, [`docs/WIFI.md`](docs/WIFI.md) |
| **Hardware control-flow integrity (Intel CET)** | — | — | — | ❌ Kept off: the kernel has no working supervisor shadow stack nor `ENDBR64` targets | `KERNEL_CET_READY` in `kernel/src/security/exocage.rs` |
| **TCP loopback reconvergence after switch** | — | ✅ `~354 ms` (client reconnect) | — | — | [`docs/EXOPHOENIX_BENCHMARK.md`](docs/EXOPHOENIX_BENCHMARK.md), `servers/network_server/` |
| **In-SSR TCP session survival** | — | — | — | ❌ Rejected (`TcpStateStore` `386 KiB` > `64 KiB` SSR) | `servers/network_server/src/tcp_store.rs`, `transient_drain.rs` |
| **BLAKE3 kernel integrity check (`4.10 MiB`)** | — | ✅ Bounded cost (not `O(1)`) | — | — | `kernel/src/exophoenix/golden_mirror.rs` |
| **External wire-PCAP TCP 64 KiB + UDP + ExoPhoenix E2E (`--net-vtd-e2e`)** | — | ✅ QEMU TCG + `intel-iommu` (`virtio-net` & `e1000`, 3 phases `pre`/`post_soft`/`post_cold` `NET_PID` respawn + Bus 5: `209,088 B` TCP + `48` UDP/run, `662–670` PCAP frames, `0` VT-d faults) | — | 100-cycle TAP soak (`make demo-phoenix-net`) pending | `servers/network_server/`, `drivers/network/{virtio_net,e1000}`, `tests/exo-compliance/src/phoenix_qualification/` |
| **Hardware isolation of system servers (DPL 3)** | — | ✅ (`GDT_USER_CS64`/`DS`) | `CapTokens.tla` | — | `kernel/src/arch/x86_64/gdt.rs:42-43` |
| **Intel VT-d DMAR trap on QEMU `edu` (`0x1234:0x11e8`)** | — | ✅ (`F7`, `hw_dmar_fault_trapped=1`) | `IommuQueue.tla` (`34,790` states) | — | `kernel/src/memory/dma/iommu/intel_vtd/`, `make qemu-phoenix-kvm` |
| **Strict VT-d translated NIC domain (`NetGrant`) & ACPI `RMRR`** | — | ✅ QEMU TCG + `intel-iommu` (`F7` 5/5 vectors on 6 configs: `virtio-net` & `e1000` × 3-lvl, 4-lvl+`ECAP.SC=1`, PCI Bus 5 `sid=0x0500` — V1 Kernel A `0x06`, V2 SSR `0x06`, V3 RX-WO read `0x06`, V4 TX-RO write `0x05` + 4 KiB canary intact, V5 post-unmap IOTLB UAF `0x06`; `RMRR`/multi-DRHD/IOVA-pool host-tested) | `IommuQueue.tla` | Bare-metal `BM-02` (real ACPI `RMRR`) pending | `kernel/src/memory/dma/iommu/{intel_vtd/,domain.rs,page_table.rs}`, `kernel/src/memory/dma/core/mapping.rs`, `kernel/src/security/exoseal.rs`, `kernel/src/exophoenix/fault_inject/` |
| **First bare-metal boot verification (`F10`)** | — | — | — | ❌ Pending (Phase 3) | [`docs/HARDWARE_COMPATIBILITY.md`](docs/HARDWARE_COMPATIBILITY.md) |
| **SMP boot sequence (18 steps)** | — | ✅ QEMU/KVM | `SmpBoot.tla` (`481` states) | — | `docs/Exo-OS-TLA+/SmpBoot.tla` |
| **IRQ routing & atomic invariants** | — | ✅ (`F8` storm soak) | `IrqRouting.tla` (`524,288` states) | — | `docs/Exo-OS-TLA+/IrqRouting.tla` |
| **PCI claim & `do_exit()` 7-step teardown** | — | — | `PciDoExit.tla` (`37,133` states) | — | `docs/Exo-OS-TLA+/PciDoExit.tla` |
| **Context switch atomicity** | — | — | `ContextSwitch.tla` (`135,117` states) | — | `docs/Exo-OS-TLA+/ContextSwitch.tla` |
| **ExoFS crash consistency** | — | — | `ExoFS.tla` (`5,128` states) | — | `docs/Exo-OS-TLA+/ExoFS.tla`, [`docs-en/kernel/exofs.md`](docs-en/kernel/exofs.md) |
| **ExoFS encryption at rest (`exo-fscrypt`)** | — | — | — | ❌ Inactive (`unlock_encrypted_volume` uncalled; keystream reuse blocker) | [`docs-en/kernel/exofs.md`](docs-en/kernel/exofs.md) |
| **Kernel ExoShield + CapTokens invariants** | — | — | `ExoShield.tla`, `CapTokens.tla` (`107,584` states) | — | `docs/Exo-OS-TLA+/` |
| **Full TLA+ composition (Monte Carlo)** | — | — | `ExoOS_Full.tla` (`565,076,967` states, `0` violations) | — | `docs/Exo-OS-TLA+/ExoOS_Full.tla` |
| **Formal proof of the Rust binary (Coq/etc.)** | — | — | — | ❌ Not present (`0` `.v` files) | `find . -name '*.v'` |
| **X.509 TLS 1.3 client and server in Ring 3** | — | ✅ QEMU TCG — chain and name verified, unknown authority refused, server key held by `crypto_server` | — | ❌ mTLS, production certificate issuance | `scripts/qemu/run_network_check.py`, [`docs-en/networking/tls.md`](docs-en/networking/tls.md) |
| **Signed network policy (`net_policy_server`, `enforce` mode)** | — | ✅ QEMU TCG — a refused name is never sent to the DNS server, a refused port is never reached | — | Barrier in the drivers themselves | `scripts/qemu/run_network_check.py`, [`docs-en/networking/netpolicy.md`](docs-en/networking/netpolicy.md) |
| **Network back after an ExoPhoenix switch or the death of any network process** | — | ✅ QEMU TCG, `virtio-net` and `e1000` — new connections only, open TCP sessions are lost with `network_server` | — | — | `scripts/qemu/run_network_check.py` |
| **ExoFS across power cuts, and files larger than one kernel allocation** | — | ✅ QEMU TCG — cuts replayed from a recorded write log, contents compared on the disk image | — | — | `scripts/qemu/run_storage_check.py` |
| **Confined network appliance (Phase 2)** | — | — | — | ❌ Deferred | Deferred until external demo & bare-metal `F10` |
| **Signed A/B OTA updates & CVE process** | — | — | — | ❌ Not implemented | Out of scope for research platform (`SECURITY.md`) |
| **33 `std`-powered coreutils binaries** | — | ✅ Built for `x86_64-unknown-exo` | — | — | `ls userspace/apps/coreutils/src/bin/` |
| **Static audit suite (8 Python gates + Semgrep)** | — | ✅ Host/CI (`0` errors, `0` warnings) | — | — | `.github/workflows/audit.yml` (`audit-constants`, `semgrep`) |
| **Locked compilation across all 6 Cargo workspaces** | — | ✅ Host/CI (`31/31` locked checks) | — | — | `.github/workflows/audit.yml` (`cargo-check`) |
| **`cargo-deny` supply-chain gate (`0.22.2`)** | — | ✅ Host/CI (`advisories/bans/licenses/sources ok`) | — | — | `cargo deny --manifest-path ./Cargo.toml --all-features check all` |
| **Deterministic CycloneDX 1.5 SBOM + `SHA256SUMS`** | — | ✅ Host/CI (`6` workspaces) | — | — | `make sbom && sha256sum -c target/sbom/SHA256SUMS` |

---

## 3. Version Alignment Status

Workspace manifests (`Cargo.toml`, `libs/Cargo.toml`, `exo-boot/Cargo.toml`, `userspace/Cargo.toml`, `tests/exo-compliance/Cargo.toml`, and member crates), `bootloader/grub.cfg`, `README.md`, `docs/`, and `docs-en/` are unified on **`0.2.0`** (`v0.2.0 "Strata"`). Historical Git tags are preserved without rewriting history:

| Location | Current Value | Notes |
| :--- | :--- | :--- |
| All 6 workspace manifests (`Cargo.toml`, etc.) | `0.2.0` | Unified canonical workspace version (`Cargo.lock` tracked for all 6 workspaces) |
| `bootloader/grub.cfg` | `v0.2.0` | Unified menu entry labels |
| `README.md` / `docs/` / `docs-en/` | `v0.2.0 "Strata"` | Matches workspace version |
| Historical Git tags (`git tag -l`) | `v0.1.0(elder&bobby)`, `v0.2-std-green`, `v0.7.0` | Preserved (no history rewrite) |

---

## 4. Verification Commands

Run inside Linux / **WSL2** from the repository root:

```bash
# Static architectural & constant invariants
python3 tools/audit_constants.py --fail-on-warn
python3 tools/check_service_order.py
python3 tools/check_phoenix_strata.py
python3 tools/check_abi_sync.py
python3 tools/check_crate_dag.py
python3 tools/check_arch_asm_border.py
python3 tools/check_module_hygiene.py

# Supply-chain & SBOM checks
cargo deny --manifest-path ./Cargo.toml --all-features check all
make sbom && sha256sum -c target/sbom/SHA256SUMS

# Kernel & subsystem tests + QEMU execution
make test                        # Kernel invariants and unit tests
make test-exofs                  # ExoFS unit tests
make test-drivers                # Driver unit tests
make qemu-nographic              # Headless serial boot
make qemu                        # Interactive QEMU/KVM graphical boot
```
