# ExoPhoenix Benchmark & Qualification Report (`v0.2.0 "Strata"`)

> **Evidence boundary:** All timing figures below are **measured under QEMU/TCG and QEMU/KVM** (`F0`–`F9`), **not bare-metal** (`F10` is pending). Full BLAKE3 verification (`~4.10 MiB` uncached per switch) has a **bounded** cost — **not `O(1)`**. An externally measured host-side TAP/PCAP 100-cycle benchmark (`make demo-phoenix-net`) is scheduled for Phase 2.

---

## 1. Qualification Tiers Summary

| Tier | Environment | Build Profile & Features | Command | Status |
| :--- | :--- | :--- | :--- | :--- |
| **Tier 0 (`F0` / `S0`)** | Host binary audit | `EXO_PROFILE=pure make release` (2-pass LTO, Ed25519 signed) | `EXO_PROFILE=pure make release` + `python3 scripts/qemu/run_security_audit.py --s0-only` | **PASS** (`0 phoenix_inject_*`, `0 fault_inject`, `0 out 0xf4`, `0 libc.so`) |
| **Tier 1 (`F1`–`F9`)** | QEMU TCG `-smp 4` + Intel VT-d (`caching-mode=on`) + `-device edu` | `EXO_PROFILE=compat` + `phoenix-fault-injection` + `qemu-compliance-exit` | `python3 scripts/qemu/run_phoenix_qualification.py --suite all --accel tcg --smp 4` | **PASS** (`9/9`, 71 cycles, `hw_dmar_fault_trapped=1`) |
| **Tier 2 (`F1`–`F9`)** | QEMU KVM `-cpu host -smp 4` + Intel VT-d (`intremap=on,device-iotlb=on`) + `SMAP=1 + SMEP=1 + KPTI` + `-device edu` | `EXO_PROFILE=compat` + `phoenix-fault-injection` + `qemu-compliance-exit` (`29,539,176 B` release kernel, commit `200f513f`) | `make qemu-phoenix-kvm` | **PASS** (`9/9`, 71 cycles, `hw_dmar_fault_trapped=1`, `pid_delta=0`, `corrupted_bits=0`) |
| **Tier 3 (`F10`)** | Physical `x86_64` bare-metal (UEFI + VT-d + NVMe) | Production + qualification ISO | See [`HARDWARE_COMPATIBILITY.md`](HARDWARE_COMPATIBILITY.md) | **Pending** (not yet executed on physical hardware) |

> **Audit transparency note (production vs. fault-injection binary):** Tier 1 and Tier 2 currently run `make iso-phoenix-fault-test` (`EXO_PROFILE=compat` + `phoenix-fault-injection`), whereas `EXO_PROFILE=pure` compiles out all fault-injection hooks (`F0`). Resolving this gap via external host-side fault injection (QMP/GDB) or dual SHA-256 + exact diff publication is tracked in Phase 2 (`make demo-phoenix-net`).

---

## 2. Cryptographic Verification Cost (Bounded, Not `O(1)`)

On **every** dual-kernel switch (`t1 → t2`, under `cli`, zero heap allocation, zero disk I/O), `kernel/src/exophoenix/golden_mirror.rs` runs an **uncached full BLAKE3 hash** over:
- The read-only Golden RAM Mirror (`~2.69 MiB`: Kernel A `.text` + `.rodata` + 7 Stratum 1 `#![no_std]` ELFs)
- Live Kernel A `.text` (`__text_start..__text_end`) and `.rodata` (`__rodata_start..__rodata_end`)

| Switch Kind | Bytes Hashed (`MIRROR_BYTES`) | KVM Median (`S0_FORGE_US`) | Notes |
| :--- | :---: | :---: | :--- |
| Nominal (`HEALED=0`) | `4,300,654 B` (`~4.10 MiB`) | `10.0 ms` | Bounded by mirror + kernel text/rodata size (linear in image size, not `O(1)`) |
| Physical `.text` self-heal (`HEALED=1`) | `5,758,019 B` (`~5.49 MiB`) | `10.5 ms` (`F1c`) | Includes full post-repair `.text` re-hash (`+1,457,365 B`) |

---

## 3. Measured QEMU/KVM Results (`make qemu-phoenix-kvm`, 71 Cycles)

### 3.1 Nominal `SOFT_FORCE` Distribution (60 Cycles, `DEGRADED=0`)

| Metric | TCG + VT-d (`-smp 4`) | KVM + VT-d (`-cpu host -smp 4`) | Description |
| :--- | :--- | :--- | :--- |
| `S0_FREEZE_US` (`t0 → t1`) | min `326 µs` · med `500 µs` · p95 `823 µs` | min `314 µs` · med **`438 µs`** · p95 `557 µs` | 4-core SMP IPI freeze |
| `S0_FORGE_US` (`t1 → t2`) | min `145.5 ms` · med `185.8 ms` · p95 `240.8 ms` | min `7.6 ms` · med **`10.0 ms`** · p95 `12.4 ms` | Uncached `4.10 MiB` BLAKE3 check |
| `S0_TOTAL_US` (`t0 → t3`) | min `146.3 ms` · med `186.8 ms` · p95 `241.9 ms` | min `8.2 ms` · med **`10.6 ms`** · p95 `13.3 ms` | Complete Stratum 0 switch (`~10–12 ms`) |
| `S1_TOTAL_US` (`t0 → t5`) | min `150.0 ms` · med `195.1 ms` · p95 `249.4 ms` | min `8.6 ms` · med **`12.2 ms`** · p95 `34.1 ms` | Full logical Stratum 1 SLA |

### 3.2 Destructive `COLD_RESPAWN` (`SIGKILL` + `wait4` + `4.10 MiB` BLAKE3 + `PHX-03` + `R0 → R1 → R2`)

| Cycle / Oracle | Environment | `S0_TOTAL_US` | `S1_RESPAWN_US` | `S1_TOTAL_US` (`t0 → t5`) | Stratum 2 Wall Reconvergence |
| :--- | :--- | :---: | :---: | :---: | :---: |
| `CYCLE=7` (`F3`) | KVM + VT-d | `9.8 ms` | `159.2 ms` | **`169.0 ms`** | **`354 ms`** (`exo_compositor` + Wayland + TCP `127.0.0.1`) |
| `CYCLE=18` (`F5`) | KVM + VT-d | `9.8 ms` | `63.9 ms` | **`73.7 ms`** | — (2 MiB ExoFS file intact post-cold `vfs_server`) |
| `CYCLE=46` (`F9`) | KVM + VT-d | `11.7 ms` | `75.1 ms` | **`86.8 ms`** | — (50-cycle soak: `pid_delta=0`) |

### 3.3 Non-Cooperative Faults & Invariant Oracles (`F1`–`F9`, KVM + VT-d)

| Oracle | Scenario Verified | Key Measured Output |
| :--- | :--- | :--- |
| `F1` | Ring 0 `#UD`, `cli` deadlock broken by `#NMI` (`IST_NMI`), `.text` corruption healed via `CR0.WP=0` | `panic_ud_recovered=1`, `nmi_ist_deadlock_broken=1`, `text_phys_healed=1`, `HEALED=1` in `12.0 ms` |
| `F2` | 4-core SMP freeze + stalled AP bounded timeout (`CORR-33`) | `corr33_timeout_us=100364`, `DEGRADED=1 (0xDEAD_0001)`, `post_recovery=OK` |
| `F4` | FPU/SSE2/XMM integrity across 4 threads (2 active + 2 lazy) & 10 switches | `111,709,022` SIMD checks, `corrupted_bits=0` |
| `F6` | AEAD nonce uniqueness, pre-Phoenix key revocation, Ring 3 `PHOENIX_WAKE_ENTROPY` spoof denied | `aead_nonce_distinct=1`, `ring3_spoof_send_rc=-7` |
| `F7` | Real QEMU `intel-iommu` DMAR fault from `-device edu` (`sid=0x0010`) targeting `0x0010_0000` | `hw_dmar_fault_trapped=1`, `dmar_victim_sigkill=1`, Kernel RAM intact *(note: `edu` device, not yet real NIC)* |
| `F8` | IRQ storm blacklisting with guaranteed EOI + 10 s soak | `soak_ms=10021`, `soak_ops=156` |
| `F9` | `ExoVeil` revocation, 200-write `ExoLedger` P0 immutability, 50 consecutive switches | `2,068 ms` total, `pid_delta=0`, `ledger_verified=112` |

---

## 4. Network Resilience Model & Phase 2 External Benchmark

- **Documented model (Option A):** UDP resumes statelessly; TCP sessions reconnect from the client (`~354 ms` observed on in-guest loopback `127.0.0.1` during `F3`). In-SSR TCP survival is not implemented (`TcpStateStore` = `386 KiB` > `64 KiB` SSR).
- **Phase 2 target (`make demo-phoenix-net`):** Host-side external traffic over TAP + host PCAP + JSON + serial logs across **100 consecutive cycles** (reporting full distribution: median, p95, and failures included, with acceptance thresholds fixed prior to measurement).

Historical French raw benchmark logs are preserved in [`archive/BENCHMARK-EXOPHOENIX-KVM.md`](archive/BENCHMARK-EXOPHOENIX-KVM.md).
