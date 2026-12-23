# Exo-OS Hardware Compatibility & Bare-Metal `F10` Checklist (`v0.2.0 "Strata"`)

> **Honest Status:** Exo-OS `v0.2.0 "Strata"` is **tested and verified under QEMU TCG and QEMU/KVM (`x86_64`) only**. **Bare-metal execution (`F10`) has not been verified on physical hardware yet.**

---

## 1. Verified vs. Unverified Hardware Matrix

| Subsystem | Supported / Tested (QEMU/KVM) | Driver / Implementation in Code | Bare-Metal `F10` Status & Known Caveats |
| :--- | :--- | :--- | :--- |
| **CPU Architecture** | `x86_64` (SMP `-smp 2..4`, `-cpu host`, `SMAP`, `SMEP`, `KPTI`) | `kernel/src/arch/x86_64/` (`AArch64` not supported) | **Pending:** real `x2APIC` (boots under QEMU TCG when the firmware leaves it on), Invariant TSC (`CPUID 0x8000_0007 EDX[8]`), HPET calibration, hardware CET (not enabled by the kernel yet) |
| **Bootloader / Firmware** | GRUB 2 Multiboot2 (`make iso`); `exo-boot` UEFI image (`make uefi-image`, verified under OVMF) | `bootloader/grub.cfg`, `exo-boot/` | **Pending:** a physical firmware that leaves 1–95 MiB free, where the kernel and the SSR are linked. `exo-boot` checks it and refuses to boot otherwise. With `exo-boot`, the ExoFS root is only found on a VirtIO or legacy IDE disk (HW-09) |
| **IOMMU** | QEMU `intel-iommu` (`DRHD` + `RMRR` + multi-DRHD scope parsed; dynamic 256-bus `ContextTable`; `edu` blocked `0x02`; `virtio-net` & `e1000` verified live across 3-lvl, 4-lvl+`ECAP.SC=1`, and PCI Bus 5 in `TT_TRANSLATED` `NetGrant` SLPT with all 5 `F7` DMAR vectors `0x06`/`0x05`/UAF) | `kernel/src/memory/dma/iommu/{intel_vtd.rs,domain.rs,page_table.rs}`, `kernel/src/memory/dma/core/mapping.rs`, `kernel/src/security/exoseal.rs`, `amd_iommu.rs` | **Pending live hardware `BM-02`:** ACPI `RMRR`, `CAP.RWBF`, `FSTS.PFO/FRI` overflow, and multi-DRHD routing are implemented & host-tested, and `ECAP.C=0` `clflush` + `CAP.CM=1` + `ECAP.SC=0/1` + Bus 5 dynamic `ContextTable` are verified live in QEMU `intel-iommu`, but real physical Intel VT-d hardware with firmware `RMRR` is not yet executed; non-NIC boot devices remain passthrough |
| **Storage** | Legacy VirtIO-Blk (`0x1AF4:0x1001`, kernel ExoFS path) | `kernel/src/fs/exofs_hal/virtio_adapter.rs`; userspace `drivers/storage/{virtio_blk,nvme,ahci}` (`NVMe` class `0x01:0x08`, `AHCI` class `0x01:0x06`, unit-tested) | **Pending:** real physical NVMe + `PCIe FLR` (`Cap 0x10`) under ExoPhoenix switch not yet tested |
| **Network (NIC)** | VirtIO-Net (`0x1AF4:0x1041`, `iommu_platform=on`), QEMU e1000 (`0x8086:0x100E`), loopback (`127.0.0.1`) — live wire-PCAP TCP 64 KiB + 16 UDP + DHCP + ARP + ExoPhoenix `SOFT_FORCE` / `COLD_RESPAWN` verified under strict VT-d (incl. PCI Bus 5) | `drivers/network/{virtio_net,e1000,loopback}`, `servers/network_server` | **Blocker for networked `F10`:** `drivers/network/e1000/src/pci.rs:4` matches **only** `0x8086:0x100E` (QEMU 82540EM). Phase 3 must explicitly choose **networkless `F10` first** OR **one documented physical NIC exception** |
| **Display & Input** | VirtIO-GPU 2D (`0x1AF4:0x1050`), VGA/VBE framebuffer, PS/2 (`i8042`) | `drivers/gpu/virtio_gpu`, `servers/fb_server`, `drivers/input/ps2`, `servers/input_server` | Bare-metal UEFI GOP framebuffer + USB HID untested on physical hardware |
| **Audio & USB** | QEMU `intel-hda` + `qemu-xhci` (basic smoke; frozen during 90-day consolidation) | `servers/audio_server`, `servers/usb_server` | Out of scope for `F10` |
| **Serial Console** | UART `COM1` (`0x3F8`) + QEMU `0xE9` debugcon | `kernel/src/arch/x86_64/terminal.rs` | Required for bare-metal `F10` audit log capture (`COM1` `115200 8N1`) |

---

## 2. Target Bare-Metal Test Platform Requirements (`F10`)

- **CPU:** Intel Core 11th Gen+ or Intel Xeon with **Intel VT-d**, **Invariant TSC**, and **x2APIC**. **Intel CET** (Shadow Stack + IBT) is only needed for BM-03.
- **Firmware:** 64-bit UEFI with VT-d enabled in BIOS.
- **PCIe:** NVMe controller supporting **PCIe FLR** (`Cap 0x10`), plus optional single documented physical NIC if networked `F10` is selected.
- **Audit Console:** Physical UART `COM1` (`0x3F8`, `115200 8N1`) or USB-Serial adapter.

---

## 3. Bare-Metal `F10` Certification Checklist (All Items Pending)

Preserved and aligned from `docs/archive/EXOPHOENIX-BARE-METAL-CHECKLIST.md`:

- [ ] **BM-01 — Real UEFI Boot (`exo-boot`)**:
  - `exo-boot` must report `Noyau pret, chargement a 0x100000`: it reserved 1–95 MiB, SSR included (`SSR_BASE_PHYS = 0x0100_0000`), or named the firmware region in the way.
  - Confirm `CPUID 0x8000_0007` Invariant TSC, zero inter-core negative drift, and `MAX_CORES_RUNTIME <= 256` from ACPI MADT.
- [ ] **BM-02 — Real Hardware Intel VT-d + ACPI RMRR**:
  - Parse both ACPI `DRHD` and `RMRR` entries (`INTEL_VTD.unit_count() >= 1`).
  - Place target NIC/storage devices in strict translated VT-d domains (no boot passthrough for target NIC) and trigger a real hardware DMAR fault from the NIC, trapping it in `IOMMU_FAULT_QUEUE` and killing the faulting driver while preserving Kernel A/B RAM.
- [ ] **BM-03 — Real Hardware Intel CET (`#CP` / `ExoCage`)**:
  - **Blocked:** the kernel does not support CET yet and leaves it off (`KERNEL_CET_READY` in `exocage.rs`). Until then, only check that the boot log says so.
  - Confirm `CR4.CET` and `IA32_S_CET` active at boot; intentional shadow-stack violation traps vector `21` (`#CP`) and logs an immutable `ExoLedger` P0 entry.
- [ ] **BM-04 — Real Hardware `PCIe FLR` (NVMe / target NIC)**:
  - Execute `disable_bus_master()` → PCIe FLR → `wait_link_retraining()` with `0` `#MC`, `0` Completer Abort, and `0` premature `DmaLease` release prior to IOTLB invalidation.
- [ ] **BM-05 — Non-Cooperative Survival & Physical-TSC SLA (`F1` + `F3`)**:
  - Break Ring 0 `cli; pause` deadlock via physical `#NMI` on `IST_NMI`, restore from Golden RAM Mirror, and record `S0_US` and `S1_TOTAL_US` on physical TSC.
- [ ] **BM-06 — Endurance & 24 h Soak (`F9` extended)**:
  - 100 consecutive ExoPhoenix cycles + 24 h continuous workload with `0` frame/PID/FD leaks and `exo audit --verify-chain` intact.

When executed, raw UART capture logs must be archived with exact motherboard, CPU stepping, BIOS version, and Git SHA before flipping any `CLAIMS.md` bare-metal column from `—` to `✅`.
