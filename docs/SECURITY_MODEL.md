# Exo-OS Security Model (`v0.2.0 "Strata"`)

> **Code = Only Truth.** This document separates **implemented, code-verified controls** from **known gaps and out-of-scope threats**. See [`CLAIMS.md`](../CLAIMS.md) for the four-column evidence matrix and [`SECURITY.md`](../SECURITY.md) for vulnerability reporting.

---

## 1. Trust Boundaries & Privilege Model

| Boundary | Mechanism in Code | Evidence Level |
| :--- | :--- | :--- |
| **Bootloader → Kernel** | `libs/exo-verity/` (`verify_image`, `ed25519_dalek::verify_strict` + SHA-512 over `EXOSIG01` 256-byte footer) called by `exo-boot/src/kernel_loader/verify.rs`. `Tampered` is refused even in dev mode; `Unsigned`/`NoVerifierKey` refused in strict mode. | Host tests + `make verify-kernel` |
| **Kernel → Stratum 1 / Stratum 2** | Hardware Ring 0 vs Hardware **DPL 3 / Ring 3** (`GDT_USER_CS64`, `GDT_USER_DS`), kernel at a random place of the upper half, KPTI, `SMEP`, `SMAP` (verified under QEMU KVM `-cpu host`). | Measured QEMU/KVM |
| **Inter-Service IPC** | Kernel-populated unforgeable `IpcMessage.sender_pid`, constant-time `verify_cap_token()` (`subtle::ConstantTimeEq`), and compile-time **100-route** default-deny allowlist (`kernel/src/security/ipc_policy.rs`). | Unit tests: nobody may write to everybody, and no route is there twice |
| **Process Confinement** | Lock-free per-PID monotonic restriction store (`kernel/src/security/zero_trust/process_state.rs`) + `SYS_EXO_PLEDGE (324)` (`NO_FORK`, `NO_EXEC`, `NO_NETWORK`, `NO_PROCESS_CREATE`, `SANDBOX_FULL`, `NO_RING1_CRITICAL_IPC`). | Unit tests + QEMU audit |
| **Who may do everything** | Nobody but `init`. The user 0 gives no right (`ProcessControlBlock::is_root`), and nothing else runs as it: each server has a user of its own, and the desktop, the shell and the programs run for the user of the console. The images that hold the tests of conformity are the exception (`root-session`). | `run_user_session_check.py` |
| **Levels (Bell-LaPadula and Biba)** | Every file and every program has two levels, asked at each opening, start and change of name, by the POSIX calls and by those of ExoFS (`fs_bridge/rights.rs`). A secret of the system stays one whatever its mode says, the programs of a person never change what the system trusts, and a server never reads a file that a person has written. | Unit tests + `run_user_session_check.py` |
| **Tokens for the administrator** | `admin` gives one command a CapToken for one part of the system (settings, programs, the disk, or reading the log), without the network, for ten minutes at most. The token dies with the command, and a program that does not come from the system loses it before it starts (`security/capability/places.rs`). `/sbin` and the keys cannot be changed at all. `init` itself does the rest, with the same password: `admin restart SERVER`, `admin release NUMBER`, `admin switch`. | Unit tests + `run_user_session_check.py` |
| **Identity of the servers** | A process is a server only if `init` has announced it before it started its program (`SYS_EXO_SERVICE_BEGIN`). Neither its name, nor its number, nor its user count. | Unit tests + `VAR-47` |
| **Build Profile Confinement** | `EXO_PROFILE=pure` enables `strict_exec_signatures`, strips `libc`/`musl`/`ld-exo.so`, and excludes `phoenix-fault-injection` (`0` `phoenix_inject_*`, `0` `out 0xf4`). | `F0`/`S0` audit (`run_security_audit.py --s0-only`) |

---

## 2. Implemented Kernel & Stratum 1 Defenses

### Kernel ExoShield v1.0 (`kernel/src/security/`)
- **`exoseal.rs` (`ExoSeal`)**: Reverse-order boot sealing (`exoseal_boot_phase0` → `exoseal_boot_complete`), `SECURITY_READY` `Release`/`Acquire` gate, static NIC DMA policy lock.
- **`exoveil.rs` (`ExoVeil`)**: **protects nothing yet**. It sets the Intel PKS rights (`IA32_PKRS`) of domains `Default`, `Caps`, `Credentials` and `TcbHot`, but no page of the kernel belongs to one of them.
- **`stack_protector.rs`**: a guard put by the compiler in every kernel function that has an array, drawn before anything else.
- **`exocage.rs` (`ExoCage`)**: **not enabled yet**. Intel CET Shadow Stack + IBT (`CR4.CET`, `IA32_S_CET`) code and `#CP` vector 21 handler exist, but the kernel cannot run with CET on (`KERNEL_CET_READY`); CET-capable CPUs boot without it and record `DEGRADED_NO_CET`.
- **`exokairos.rs` (`ExoKairos`)**: the tokens that the kernel gives to services end by themselves, the sooner the more they allow (1 s to send, 5 min to read).
- **Random numbers (`security/crypto/rng.rs`)**: one generator, that mixes RDSEED and RDRAND, what `exo-boot` has collected, the seed that `init` keeps from one start to the next, and the clock. Its state does not tell the numbers that it has given.
- **`exoledger.rs` (`ExoLedger`)**: BLAKE3-chained audit log in memory, with 16 entries that are never overwritten for critical events, 64 for refusals (16 at most for one process) and 32 for programs that start and end. It is lost when the machine stops.
- **File tokens (`kernel/src/security/capability/{files,questions}.rs`)**: a program of a person has the files that the command names and those that it makes. For any other one it is stopped, and the person is asked. The list is closed when the program starts, and only gets shorter in what it starts. A command of the system gets what its words mean, from the shell; a program that was added, even by the administrator, gets no trust with it. Attack `VAR-50` pushes 45 doors. See [`docs-en/security/file-tokens.md`](../docs-en/security/file-tokens.md).
- **File rights (`kernel/src/syscall/fs_bridge/rights.rs`)**: one place decides who may enter a directory, change a name or a content, for the POSIX calls and for those of ExoFS (attack `VAR-46`), after the levels above.
- **`exonmi.rs` (`ExoNmi`)**: watchdog driven by a timer of the board (HPET), that sends an NMI to every processor twice a second. One that is stuck in the kernel for two of them gives up its work.
- **Former versions (`kernel/src/fs/exofs/store/past.rs`)**: the disk keeps a point each hour (2 days) and each day (30 days), that no program and no administrator can remove, whatever the clock says. See [`docs-en/kernel/exofs.md`](../docs-en/kernel/exofs.md).

### Logical Stratum 1 Security & Hardened Control-Plane Services (Hardware DPL 3)
- **`crypto_server` (Endpoint `4`)**: Keys belong to a process and not to its number, and are destroyed when it ends or is put in quarantine. A key has one use, and what a client gives to make one is not enough to make it elsewhere. Sole Stratum 1 key holder (`RustCrypto` crates: `blake3`, `chacha20poly1305`, `ed25519-dalek`), opaque key handles, 3-pass shredding, `PHOENIX_WAKE_ENTROPY` restricted to `sender_pid == 0` + `IPC_MANAGE`.
- **`exo_shield` (Endpoint `10`)**: Hears from the kernel about what is refused, and about what each command does with the rights that it has (`kernel/src/security/activity`): files read, changed, spoiled, removed, bytes sent. It holds a command that takes files hostage, empties them or sends them away, by rules that can be named (`conduct.rs`) and by a small model trained on commands that have really run (`learned.rs`); a person decides, and gets the files back. It also reads the files that programs write, against rules signed with the system, and closes a dangerous one with levels that nobody has. A program that insists on what it may not do is confined by the kernel (`judge.rs`). Limits: [`docs-en/servers/exo-shield.md`](../docs-en/servers/exo-shield.md).
- **Hardened control planes**: `init_server` (Endpoint `1`, `PHX-03` BLAKE3 manifest), `memory_server` (Endpoint `5`, strict W^X & SHM ACLs), `device_server` (Endpoint `6`, 6-class GI-03 claim allowlist), `input_server` (Endpoint `11`, anti-hijack seat focus), `fb_server` (Endpoint `20`, `SurfaceGrant` MMIO guardian).

---

## 3. Known Security Gaps & Honest Boundaries

The following limitations are **real in the current code** and must not be misrepresented:

1. **TLS 1.3 covers applications only:** RFC 8446 / X.509 runs in the application (`libs/exo-tls-client`), with a signed root store and the server key held by `crypto_server`. No mTLS, revocation check or production certificate issuance.
2. **Intel VT-d confinement scope (`kernel/src/memory/dma/iommu/{intel_vtd/,domain.rs,page_table.rs}`, `kernel/src/memory/dma/core/mapping.rs`, `kernel/src/security/exoseal.rs`):**
   - ACPI `DMAR` parsing covers both `DRHD` (type `0`, multi-DRHD PCI segment/bus scope routing) and `RMRR` (type `1`) with PCI Device Scope resolution (direct endpoints, multi-hop bridges, sub-hierarchies), rejecting RMRRs overlapping Kernel A, SSR, or Pool R3.
   - **No device has passthrough.** Each one only reaches the pages that its driver asked for, in the direction that it asked for, and nothing at all until a driver claims it (`kernel/src/drivers/iommu/confine.rs`). It is stopped before it changes hands. A device that goes elsewhere is cut off, its driver is killed, and the boot log says so.
   - PCI network controllers (`class 0x02`, VirtIO-Net `0x1AF4:0x1000`/`0x1041`, Intel e1000 `0x8086:0x100E`) are attached across any PCI bus `0..=255` (dynamic `ContextTable` allocation) in hardware `TT_TRANSLATED` mode to a 3/4-level SLPT (`R=bit0, W=bit1`, conditional `ECAP.SC`, non-coherent `clflush`, `CAP.RWBF` write-buffer flush, `CAP.CM` IOTLB flush, coalescing IOVA reuse strictly after synchronous IOTLB invalidation, and ExoPhoenix handoff/resurrection IOTLB flushes) limited to authorized `NetGrant` buffers (RX write-only, TX read-only) and NIC descriptor rings (+ validated RMRR).
   - **Verified live under QEMU TCG + `intel-iommu` (`F7` 5-vector oracle + `--net-vtd-e2e`):**
     - `F7` 5/5 hardware DMAR vectors pass on **6 configurations** (`virtio-net-pci-non-transitional,iommu_platform=on` and Intel `e1000` `0x8086:0x100E`, each across 3-level `aw=1,sc=0`, 4-level `aw=2,sc=1`, and PCI Bus 5 behind 5 PCIe Root Ports `sid=0x0500`): V1 unmapped Kernel A (`0x100000`, `reason=0x06`), V2 unmapped ExoPhoenix SSR (`0x1000000`, `reason=0x06`), V3 RX write-only read violation (`reason=0x06`), V4 TX read-only pure-write violation (`reason=0x05`, `write=1`, 4,096/4,096 canary bytes intact), and V5 Thunderclap temporal use-after-revoke on recycled IOVA (`reason=0x06` after valid primed DMA + `unmap()` + sync IOTLB flush).
     - Real external wire-PCAP TCP (`64 B` + `4 KiB` + `64 KiB` sliding window) + 16 UDP datagrams + DHCP + ARP verified byte-for-byte with `0` unexpected VT-d faults across `pre`, post-`SOFT_FORCE`, and post-`COLD_RESPAWN` (`network_server` PID respawn + NIC driver clean reinit) on both `virtio-net` (`662` PCAP frames) and `e1000` (`670` PCAP frames), plus `virtio-net` on PCI Bus 5 (`221` PCAP frames).
   - **Remaining gaps:** there is no AMD-Vi driver: **on an AMD machine no device is confined**, and any device that does DMA reaches all the memory; a VirtIO device without `iommu_platform` bypasses the IOMMU; and physical bare-metal `BM-02` verification (real firmware ACPI `RMRR` entries on physical Intel VT-d hardware) has not yet been executed.
3. **Encrypted disks:** encryption covers the whole disk, but only for one made with a password (`exofs-mkroot --password-file`) and started by `exo-boot`: GRUB cannot ask for it. An encrypted disk that is changed gives noise, that the checksums refuse; it does not prove how recent it is: an older copy of the disk, or of a block at its own place, is accepted. The key stays in the memory of the kernel while the machine runs. A disk that is not encrypted carries checksums only: they find a damaged disk, not somebody who writes on it while the machine is off.
4. **Boot chain:** firmware → `exo-boot` → kernel is verified only on the UEFI image (`make uefi-image`) with UEFI Secure Boot enforcing. GRUB verifies nothing, and the kernel says so in its boot log; a kernel built by someone who has the private key still checks the disk by itself. A kernel verified by `exo-boot` only runs the programs of a list signed with the same key, and refuses an older list; `exo-boot` refuses a kernel older than one it has started. The settings that say what programs may do are in the same list; the other files of `/etc` are preferences and are not covered.
5. **TLA+ models ≠ Rust binary proof:** `docs/Exo-OS-TLA+/` contains 12 core TLA+ modules (+ composition/stress variants, `565,076,967` Monte Carlo states simulated, `0` violations). These validate abstract protocol invariants only — there are `0` Coq `.v` files and no machine-checked proof of the compiled Rust binary.
6. **Code that protects nothing yet:** protection keys (`exoveil.rs`: no page has one) and the shadow stacks of the processor (`exocage.rs`). What `pledge()` enforces is in `zero_trust/process_state.rs`: files, network, `fork` and `exec`; the other promises change nothing.
7. **One person:** the programs of the console all run for the same user. What separates them is the list of their files, `pledge` and quarantine. A program may read a file that it was given and send it, if it may go out: `exo_shield` watches for that. A program that shows a false question for the password of the administrator is not told from the shell. The levels do not follow what a program has read: Bell-LaPadula is applied to what a process is, not to what it has seen.
8. **Out-of-scope threats:** Rowhammer on non-ECC DRAM, compromised UEFI/SMM firmware or CPU microcode, physical cold-boot attacks, and pre-deployment supply-chain compromise.

---

## 4. Deep References

- [`docs-en/security/overview.md`](../docs-en/security/overview.md) — Boot sealing, capability tables, and kernel crypto details
- [`docs-en/security/exoshield.md`](../docs-en/security/exoshield.md) — Kernel ExoShield v1.0 & `exo_shield` server internals
- [`docs-en/servers/crypto-server.md`](../docs-en/servers/crypto-server.md) — `crypto_server` wire protocol
