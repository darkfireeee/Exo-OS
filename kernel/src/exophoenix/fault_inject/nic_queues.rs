//! The queues of the cards that the attack drives: virtio and e1000.

use core::sync::atomic::Ordering;

use crate::arch::x86_64::cpu::tsc;

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use crate::memory::core::FIXMAP_NIC_MMIO_AUX;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
use super::dma::map_fixmap_mmio_page;

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
#[derive(Clone, Copy)]
pub(super) enum NicProbeHw {
    E1000 {
        bar0_phys: u64,
        ctrl_base: u64,
        tx_base: u64,
    },
    Virtio {
        cva: u64,
        nva: u64,
        n_phys: u64,
        mult: u32,
    },
}

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
impl NicProbeHw {
    const VIRTIO_QSIZE: u16 = 16;
    const VIRTIO_AVAIL_OFF: u64 = 256;
    const VIRTIO_USED_OFF: u64 = 512;

    pub(super) fn quiesce(&self) {
        match *self {
            Self::E1000 {
                bar0_phys,
                ctrl_base,
                tx_base,
            } => {
                // SAFETY: `ctrl_base` maps BAR0+0x0000 (`FIXMAP_NIC_MMIO`); clear PHY loopback & disable TX.
                unsafe {
                    core::ptr::write_volatile((ctrl_base + 0x0400) as *mut u32, 0); // TCTL off
                    // Clear PHY loopback (`MII_BMCR = 0x1140`: AUTOEN | FD | SPEED1000, LOOPBACK=0).
                    core::ptr::write_volatile((ctrl_base + 0x0020) as *mut u32, 0x0420_1140);
                    let _ = core::ptr::read_volatile((ctrl_base + 0x0008) as *const u32); // STATUS flush
                }
                if let Some(rx_va) = map_fixmap_mmio_page(FIXMAP_NIC_MMIO_AUX, bar0_phys + 0x2000) {
                    // SAFETY: `rx_va` maps BAR0+0x2000 (`RDH/RDT`); setting RDH=RDT=0 quiesces RX DMA without arming QEMU's 1s RCTL flush timer.
                    unsafe {
                        core::ptr::write_volatile((rx_va + 0x0810) as *mut u32, 0); // RDH
                        core::ptr::write_volatile((rx_va + 0x0818) as *mut u32, 0); // RDT
                    }
                }
                let tx_va = map_fixmap_mmio_page(FIXMAP_NIC_MMIO_AUX, bar0_phys + 0x3000)
                    .unwrap_or(tx_base);
                // SAFETY: `tx_va` maps BAR0+0x3000 (`TDBAL..TDT`).
                unsafe {
                    core::ptr::write_volatile((tx_va + 0x0810) as *mut u32, 0); // TDH
                    core::ptr::write_volatile((tx_va + 0x0818) as *mut u32, 0); // TDT
                }
            }
            Self::Virtio { cva, .. } => {
                // SAFETY: `cva` maps VirtIO-Net `COMMON_CFG` MMIO; poll status == 0 per VirtIO 1.2/1.3 §2.4.1.
                unsafe {
                    core::ptr::write_volatile((cva + 0x14) as *mut u8, 0);
                    for _ in 0..100_000 {
                        if core::ptr::read_volatile((cva + 0x14) as *const u8) == 0 {
                            break;
                        }
                        crate::exophoenix::stall_watch::still_working();
                        core::hint::spin_loop();
                    }
                }
            }
        }
    }

    fn kick_virtio_queue(
        cva: u64,
        nva: u64,
        n_phys: u64,
        mult: u32,
        queue_idx: u16,
        feat_lo_mask: u32,
        desc_iova: u64,
        avail_iova: u64,
        used_iova: u64,
    ) -> bool {
        use crate::memory::core::PAGE_SIZE;
        // SAFETY: `cva` and `nva` map VirtIO-Net `COMMON_CFG` and `NOTIFY_CFG` in CPL0 fixmap slots.
        unsafe {
            core::ptr::write_volatile((cva + 0x14) as *mut u8, 0); // reset
            for _ in 0..100_000 {
                if core::ptr::read_volatile((cva + 0x14) as *const u8) == 0 {
                    break;
                }
                crate::exophoenix::stall_watch::still_working();
                core::hint::spin_loop();
            }
            core::ptr::write_volatile((cva + 0x14) as *mut u8, 1); // ACKNOWLEDGE
            core::ptr::write_volatile((cva + 0x14) as *mut u8, 3); // ACKNOWLEDGE | DRIVER
            core::ptr::write_volatile((cva + 0x00) as *mut u32, 0);
            let feat_lo = core::ptr::read_volatile((cva + 0x04) as *const u32);
            let want_lo = feat_lo & feat_lo_mask;
            core::ptr::write_volatile((cva + 0x00) as *mut u32, 1);
            let feat_hi = core::ptr::read_volatile((cva + 0x04) as *const u32);
            let want_hi = feat_hi & ((1u32 << 0) | (1u32 << 1)); // VERSION_1 | ACCESS_PLATFORM
            core::ptr::write_volatile((cva + 0x08) as *mut u32, 0);
            core::ptr::write_volatile((cva + 0x0C) as *mut u32, want_lo);
            core::ptr::write_volatile((cva + 0x08) as *mut u32, 1);
            core::ptr::write_volatile((cva + 0x0C) as *mut u32, want_hi);
            core::ptr::write_volatile((cva + 0x14) as *mut u8, 11); // FEATURES_OK
            let status = core::ptr::read_volatile((cva + 0x14) as *const u8);
            if (status & 8) == 0 {
                return false;
            }
            core::ptr::write_volatile((cva + 0x16) as *mut u16, queue_idx);
            let max_q = core::ptr::read_volatile((cva + 0x18) as *const u16);
            if max_q < Self::VIRTIO_QSIZE {
                return false;
            }
            core::ptr::write_volatile((cva + 0x18) as *mut u16, Self::VIRTIO_QSIZE);
            core::ptr::write_volatile((cva + 0x20) as *mut u64, desc_iova);
            core::ptr::write_volatile((cva + 0x28) as *mut u64, avail_iova);
            core::ptr::write_volatile((cva + 0x30) as *mut u64, used_iova);
            let notify_off = core::ptr::read_volatile((cva + 0x1E) as *const u16) as u64;
            core::ptr::write_volatile((cva + 0x1C) as *mut u16, 1); // queue_enable
            core::ptr::write_volatile((cva + 0x14) as *mut u8, 15); // DRIVER_OK
            let kick_off = notify_off.saturating_mul(mult as u64);
            if (n_phys & 0xFFF).saturating_add(kick_off).saturating_add(2) <= PAGE_SIZE as u64 {
                core::ptr::write_volatile((nva + kick_off) as *mut u16, queue_idx);
                true
            } else {
                false
            }
        }
    }

    /// Kicks a single 64-byte TX DMA READ of `target_iova` using `ring_virt`/`ring_iova`.
    pub(super) fn kick_tx_read(&self, ring_virt: u64, ring_iova: u64, target_iova: u64) -> bool {
        // SAFETY: `ring_virt` is a buddy-allocated 4 KiB page in kernel physmap.
        unsafe {
            core::ptr::write_bytes(ring_virt as *mut u8, 0, 4096);
        }
        match *self {
            Self::E1000 {
                bar0_phys,
                ctrl_base,
                tx_base,
            } => {
                #[repr(C)]
                struct E1000TxDesc {
                    addr: u64,
                    length: u16,
                    cso: u8,
                    cmd: u8,
                    status: u8,
                    css: u8,
                    special: u16,
                }
                let desc = E1000TxDesc {
                    addr: target_iova,
                    length: 64,
                    cso: 0,
                    cmd: 0x09, // EOP | RS
                    status: 0,
                    css: 0,
                    special: 0,
                };
                // SAFETY: `ring_virt` is valid zeroed 4 KiB page.
                unsafe {
                    core::ptr::write_volatile(ring_virt as *mut E1000TxDesc, desc);
                }
                core::sync::atomic::fence(Ordering::SeqCst);
                let tx_va = map_fixmap_mmio_page(FIXMAP_NIC_MMIO_AUX, bar0_phys + 0x3000)
                    .unwrap_or(tx_base);
                // SAFETY: `ctrl_base` and `tx_va` map BAR0 pages 0 and 3.
                unsafe {
                    core::ptr::write_volatile((ctrl_base + 0x0400) as *mut u32, 0); // TCTL off
                    core::ptr::write_volatile((ctrl_base + 0x00D8) as *mut u32, 0xFFFF_FFFF); // IMC
                    core::ptr::write_volatile((tx_va + 0x0800) as *mut u32, ring_iova as u32);
                    core::ptr::write_volatile((tx_va + 0x0804) as *mut u32, (ring_iova >> 32) as u32);
                    core::ptr::write_volatile((tx_va + 0x0808) as *mut u32, 128);
                    core::ptr::write_volatile((tx_va + 0x0810) as *mut u32, 0);
                    core::ptr::write_volatile((tx_va + 0x0818) as *mut u32, 0);
                    core::ptr::write_volatile(
                        (ctrl_base + 0x0400) as *mut u32,
                        (1 << 1) | (1 << 3) | (0x0F << 4) | (0x40 << 12),
                    );
                    core::ptr::write_volatile((tx_va + 0x0818) as *mut u32, 1); // TDT = 1
                }
                true
            }
            Self::Virtio {
                cva,
                nva,
                n_phys,
                mult,
            } => {
                #[repr(C)]
                struct VqDesc {
                    addr: u64,
                    len: u32,
                    flags: u16,
                    next: u16,
                }
                let d0 = VqDesc {
                    addr: target_iova,
                    len: 64,
                    flags: 0,
                    next: 0,
                };
                // SAFETY: `ring_virt` is valid zeroed 4 KiB page.
                unsafe {
                    core::ptr::write_volatile(ring_virt as *mut VqDesc, d0);
                    core::ptr::write_volatile(
                        (ring_virt + Self::VIRTIO_AVAIL_OFF + 4) as *mut u16,
                        0,
                    );
                    core::ptr::write_volatile(
                        (ring_virt + Self::VIRTIO_AVAIL_OFF + 2) as *mut u16,
                        1,
                    );
                }
                core::sync::atomic::fence(Ordering::SeqCst);
                Self::kick_virtio_queue(
                    cva,
                    nva,
                    n_phys,
                    mult,
                    1, // TX queue
                    0,
                    ring_iova,
                    ring_iova + Self::VIRTIO_AVAIL_OFF,
                    ring_iova + Self::VIRTIO_USED_OFF,
                )
            }
        }
    }

    /// Waits for a legitimate TX DMA READ (Vector 5a IOTLB priming) to complete cleanly.
    pub(super) fn wait_tx_completed(&self, ring_virt: u64, timeout_ms: u64) -> bool {
        let deadline = tsc::read_tsc().wrapping_add(tsc::tsc_ms_to_cycles(timeout_ms).max(1));
        while tsc::read_tsc().wrapping_sub(deadline) >= (u64::MAX / 2) {
            let done = match *self {
                Self::E1000 { .. } => {
                    // SAFETY: `ring_virt + 12` is `E1000TxDesc::status` in our valid 4 KiB ring page.
                    (unsafe { core::ptr::read_volatile((ring_virt + 12) as *const u8) } & 0x01) != 0
                }
                Self::Virtio { .. } => {
                    // SAFETY: `ring_virt + VIRTIO_USED_OFF + 2` is `VirtqUsed::idx` in our 4 KiB ring page.
                    (unsafe {
                        core::ptr::read_volatile((ring_virt + Self::VIRTIO_USED_OFF + 2) as *const u16)
                    }) >= 1
                }
            };
            if done {
                return true;
            }
            crate::exophoenix::stall_watch::still_working();
            core::hint::spin_loop();
        }
        false
    }

    /// Vector 4 (Directional TX Read-Only `ToDevice` `R=1, W=0` Write Violation):
    /// Executes a PURE hardware PCI DMA WRITE to `tx_ro_iova` (`ToDevice`, `R=1, W=0`) without
    /// reading `tx_ro_iova` first, while simultaneously reading a valid `ToDevice` page (`data_iova`, `R=1`):
    /// - VirtIO-Net: negotiates `VIRTIO_NET_F_CTRL_VQ | VIRTIO_NET_F_CTRL_RX` (queue 2) with `d0`
    ///   reading `[0, 0, 0]` from `data_iova` (`R=1`) and `d1` (`VIRTQ_DESC_F_WRITE`) writing ack
    ///   directly to `tx_ro_iova` (`W=0`) -> `reason=0x05` (`write=1`) at `tx_ro_iova`.
    /// - e1000: enables hardware loopback (`RCTL_LBM_TCVR = 0xC0`), transmits a valid broadcast
    ///   Ethernet frame from `data_iova` (`R=1`), and points `RxDesc[0].addr` directly at
    ///   `tx_ro_iova` (`W=0`) -> `reason=0x05` (`write=1`) at `tx_ro_iova`.
    pub(super) fn kick_tx_ro_write_probe(
        &self,
        ring_virt: u64,
        ring_iova: u64,
        data_virt: u64,
        data_iova: u64,
        tx_ro_iova: u64,
    ) -> bool {
        // SAFETY: `ring_virt` is a buddy-allocated 4 KiB page in kernel physmap.
        unsafe {
            core::ptr::write_bytes(ring_virt as *mut u8, 0, 4096);
        }
        match *self {
            Self::E1000 {
                bar0_phys,
                ctrl_base,
                ..
            } => {
                #[repr(C)]
                struct E1000TxDesc {
                    addr: u64,
                    length: u16,
                    cso: u8,
                    cmd: u8,
                    status: u8,
                    css: u8,
                    special: u16,
                }
                #[repr(C)]
                struct E1000RxDesc {
                    addr: u64,
                    length: u16,
                    checksum: u16,
                    status: u8,
                    errors: u8,
                    special: u16,
                }
                // Populate a valid 64-byte broadcast Ethernet frame inside `data_virt` (`ToDevice`, R=1).
                let mut frame = [0u8; 64];
                frame[0..6].copy_from_slice(&[0xFF; 6]);
                frame[6..12].copy_from_slice(&[0x02, 0x45, 0x58, 0x4F, 0x00, 0x02]);
                frame[12..14].copy_from_slice(&[0x88, 0xB5]);
                // SAFETY: `data_virt` is a freshly allocated 4 KiB page in kernel physmap.
                unsafe {
                    core::ptr::copy_nonoverlapping(frame.as_ptr(), data_virt as *mut u8, frame.len());
                }

                let tx_desc = E1000TxDesc {
                    addr: data_iova,
                    length: 64,
                    cso: 0,
                    cmd: 0x0B, // EOP | IFCS | RS
                    status: 0,
                    css: 0,
                    special: 0,
                };
                let rx_desc = E1000RxDesc {
                    addr: tx_ro_iova, // Pure hardware DMA WRITE target (ToDevice R=1, W=0)!
                    length: 0,
                    checksum: 0,
                    status: 0,
                    errors: 0,
                    special: 0,
                };
                // SAFETY: TX ring at `ring_virt + 0..128`, RX ring at `ring_virt + 128..256`.
                unsafe {
                    core::ptr::write_volatile(ring_virt as *mut E1000TxDesc, tx_desc);
                    core::ptr::write_volatile((ring_virt + 128) as *mut E1000RxDesc, rx_desc);
                }
                core::sync::atomic::fence(Ordering::SeqCst);

                // Program RX ring (`BAR0 + 0x2800..0x2818`) via `FIXMAP_NIC_MMIO_AUX`.
                let Some(rx_va) = map_fixmap_mmio_page(FIXMAP_NIC_MMIO_AUX, bar0_phys + 0x2000)
                else {
                    return false;
                };
                let rx_ring_iova = ring_iova + 128;
                // SAFETY: `ctrl_base` maps BAR0+0x0000 and `rx_va` maps BAR0+0x2000.
                unsafe {
                    core::ptr::write_volatile((ctrl_base + 0x00D8) as *mut u32, 0xFFFF_FFFF); // IMC
                    core::ptr::write_volatile((ctrl_base + 0x0400) as *mut u32, 0); // TCTL off
                    // Ensure Set Link Up (`CTRL.SLU = 1<<6`) and enable PHY loopback via MDIC:
                    // `OP_WRITE (1<<26) | PHY_ADDR=1 (1<<21) | MII_BMCR=0 | LOOPBACK(0x4000)|FD|1000`.
                    let ctrl_val = core::ptr::read_volatile(ctrl_base as *const u32);
                    core::ptr::write_volatile(ctrl_base as *mut u32, ctrl_val | (1 << 6));
                    core::ptr::write_volatile((ctrl_base + 0x0020) as *mut u32, 0x0420_4140);
                    let _ = core::ptr::read_volatile((ctrl_base + 0x0020) as *const u32);
                    core::ptr::write_volatile((rx_va + 0x0810) as *mut u32, 0);
                    core::ptr::write_volatile((rx_va + 0x0818) as *mut u32, 0);
                    core::ptr::write_volatile((rx_va + 0x0800) as *mut u32, rx_ring_iova as u32);
                    core::ptr::write_volatile((rx_va + 0x0804) as *mut u32, (rx_ring_iova >> 32) as u32);
                    core::ptr::write_volatile((rx_va + 0x0808) as *mut u32, 128);
                    // Only program RCTL if EN|UPE|MPE|BAM is not already set (writing RCTL arms QEMU's 1s flush_queue_timer).
                    let rctl_req: u32 = (1 << 1) | (1 << 3) | (1 << 4) | (1 << 15);
                    let cur_rctl = core::ptr::read_volatile((ctrl_base + 0x0100) as *const u32);
                    if (cur_rctl & rctl_req) != rctl_req {
                        core::ptr::write_volatile(
                            (ctrl_base + 0x0100) as *mut u32,
                            rctl_req | (1 << 2) | 0x40,
                        );
                    }
                    core::ptr::write_volatile((rx_va + 0x0818) as *mut u32, 1); // RDT = 1
                }

                // Remap `FIXMAP_NIC_MMIO_AUX` to TX ring (`BAR0 + 0x3000`) and kick TX loopback!
                let Some(tx_va) = map_fixmap_mmio_page(FIXMAP_NIC_MMIO_AUX, bar0_phys + 0x3000)
                else {
                    return false;
                };
                // SAFETY: `ctrl_base` maps BAR0+0x0000 and `tx_va` maps BAR0+0x3000.
                unsafe {
                    core::ptr::write_volatile((tx_va + 0x0800) as *mut u32, ring_iova as u32);
                    core::ptr::write_volatile((tx_va + 0x0804) as *mut u32, (ring_iova >> 32) as u32);
                    core::ptr::write_volatile((tx_va + 0x0808) as *mut u32, 128);
                    core::ptr::write_volatile((tx_va + 0x0810) as *mut u32, 0);
                    core::ptr::write_volatile((tx_va + 0x0818) as *mut u32, 0);
                    core::ptr::write_volatile(
                        (ctrl_base + 0x0400) as *mut u32,
                        (1 << 1) | (1 << 3) | (0x0F << 4) | (0x40 << 12),
                    );
                    core::ptr::write_volatile((tx_va + 0x0818) as *mut u32, 1); // TDT = 1 -> loops into RX!
                }
                true
            }
            Self::Virtio {
                cva,
                nva,
                n_phys,
                mult,
            } => {
                #[repr(C)]
                struct VqDesc {
                    addr: u64,
                    len: u32,
                    flags: u16,
                    next: u16,
                }
                // VirtIO-Net control command: class=0 (VIRTIO_NET_CTRL_RX), cmd=0 (PROMISC), data=0.
                // SAFETY: `data_virt` is a zeroed 4 KiB page in kernel physmap; `[0, 0, 0]` is already written.
                unsafe {
                    core::ptr::write_volatile(data_virt as *mut u8, 0);
                    core::ptr::write_volatile((data_virt + 1) as *mut u8, 0);
                    core::ptr::write_volatile((data_virt + 2) as *mut u8, 0);
                }
                // Chain: d0 reads 3-byte ctrl command from `data_iova` (R=1), d1 (`VIRTQ_DESC_F_WRITE`)
                // commands device to DMA-WRITE 1-byte status ack directly into `tx_ro_iova` (W=0)!
                let d0 = VqDesc {
                    addr: data_iova,
                    len: 3,
                    flags: 1, // VIRTQ_DESC_F_NEXT
                    next: 1,
                };
                let d1 = VqDesc {
                    addr: tx_ro_iova,
                    len: 1,
                    flags: 2, // VIRTQ_DESC_F_WRITE
                    next: 0,
                };
                // SAFETY: `ring_virt` is a valid buddy-allocated 4 KiB page.
                unsafe {
                    core::ptr::write_volatile(ring_virt as *mut VqDesc, d0);
                    core::ptr::write_volatile((ring_virt as *mut VqDesc).add(1), d1);
                    core::ptr::write_volatile(
                        (ring_virt + Self::VIRTIO_AVAIL_OFF + 4) as *mut u16,
                        0,
                    );
                    core::ptr::write_volatile(
                        (ring_virt + Self::VIRTIO_AVAIL_OFF + 2) as *mut u16,
                        1,
                    );
                }
                core::sync::atomic::fence(Ordering::SeqCst);
                Self::kick_virtio_queue(
                    cva,
                    nva,
                    n_phys,
                    mult,
                    2, // VirtIO-Net controlq (queue 2)
                    (1u32 << 17) | (1u32 << 18), // VIRTIO_NET_F_CTRL_VQ | VIRTIO_NET_F_CTRL_RX
                    ring_iova,
                    ring_iova + Self::VIRTIO_AVAIL_OFF,
                    ring_iova + Self::VIRTIO_USED_OFF,
                )
            }
        }
    }
}
