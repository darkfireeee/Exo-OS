//! # drivers/iommu/fault_handler.rs
//!
//! Processing of faults reported by `IommuFaultQueue`.
//! Source: GI-03_Drivers_IRQ_DMA.md §4
//!
//! Logic is executed within worker/softirq context, NEVER in hard ISR,
//! as it involves heavyweight actions like IPC notification to drivers
//! or terminating corrupted PIDs.

use super::fault_queue::{IommuFaultEvent, IOMMU_FAULT_QUEUE};
use super::pid_of_domain;
use crate::drivers::device_server_ipc;
use crate::memory::dma::iommu::domain::PciBdf;
use crate::memory::dma::iommu::{INTEL_VTD, IOMMU_DOMAINS};

/// Drains pending hardware VT-d DMAR faults from `FSTS`/`FRCD_REG`, immediately revokes
/// the faulting PCI BDF's `ContextEntry` to halt further unauthorized DMA, logs the fault
/// to `ExoLedger` P0, and enqueues an `IommuFaultEvent` for driver termination.
fn harvest_vtd_hardware_faults() {
    if !INTEL_VTD.is_initialized() || INTEL_VTD.is_manual_fault_capture() {
        return;
    }

    // Bound per-tick drain to avoid starving the scheduler under fault storms.
    for _ in 0..16 {
        let Some(hw) = INTEL_VTD.poll_hardware_dmar_fault() else {
            break;
        };
        let bus = (hw.source_id >> 8) as u8;
        let devfn = (hw.source_id & 0xFF) as u8;
        let bdf = PciBdf::new(bus, devfn >> 3, devfn & 0x7);

        // Immediately clear the offending device's hardware ContextEntry + flush Context/IOTLB.
        // SAFETY: Ring 0 fault handler; revoking a faulting PCI BDF stops further rogue DMA.
        let _ = unsafe { INTEL_VTD.revoke_device_bdf(bus, devfn) };
        super::confine::stop(bdf);

        let domain_id = IOMMU_DOMAINS
            .find_domain_for_bdf(bdf)
            .map(|d| d.0)
            .unwrap_or(0);

        if domain_id != 0 {
            let _ = IOMMU_DOMAINS.with_domain(
                crate::memory::dma::core::types::IommuDomainId(domain_id),
                |dom| {
                    dom.stats
                        .page_faults
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                },
            );
        }

        crate::security::exoledger::exo_ledger_append_p0(
            crate::security::exoledger::ActionTag::IommuFault {
                domain_id,
                fault_addr: hw.fault_addr,
            },
        );

        let _ = IOMMU_FAULT_QUEUE.push(IommuFaultEvent {
            device_id: hw.source_id,
            fault_type: hw.reason,
            domain_id,
            faulted_addr: hw.fault_addr,
        });
    }
}

/// Scans hardware VT-d fault records + `IOMMU_FAULT_QUEUE` and applies confinement policies.
/// Must be called regularly (e.g. via the timer tick).
pub fn process_iommu_faults() {
    harvest_vtd_hardware_faults();

    let dropped = IOMMU_FAULT_QUEUE.drain_dropped();
    if dropped > 0 {
        log::error!("IOMMU fault queue overflow: {} event(s) dropped", dropped);
    }

    let mut count = 0;
    let mut told = None;
    while let Some(fault) = IOMMU_FAULT_QUEUE.pop() {
        count += 1;

        let fa = fault.faulted_addr;
        let pci_dev = fault.device_id;
        let dom = fault.domain_id;
        let ftype = fault.fault_type;

        if told.replace((pci_dev, dom)) == Some((pci_dev, dom)) {
            // The same device again, before it stopped. Its driver has its signal.
            continue;
        }
        super::confine::say(format_args!(
            "{:02x}:{:02x}.{} went to {:#x}, that is not its own (reason {:#x}): it is cut off",
            pci_dev >> 8,
            pci_dev >> 3 & 0x1F,
            pci_dev & 7,
            fa,
            ftype
        ));

        // GI-03 §4 implementation: Bind domain_id to owner PID
        // and send SIGKILL (DMA corruption).
        if let Some(pid) = pid_of_domain(crate::memory::dma::core::types::IommuDomainId(dom)) {
            device_server_ipc::notify_iommu_fault_kill(pid, fa, ftype);
            let malicious_pid = crate::process::core::pid::Pid(pid);
            if let Err(_e) = crate::process::signal::send_signal_to_pid(
                malicious_pid,
                crate::process::signal::Signal::SIGKILL,
            ) {
                log::error!(
                    "Failed to deliver SIGKILL to misbehaving PID {}",
                    malicious_pid.0
                );
            } else {
                super::confine::say(format_args!("its driver, process {}, is stopped", malicious_pid.0));
            }
        }
    }

    if count > 0 {
        log::warn!("Processed {} IOMMU hardware faults this tick.", count);
    }
}
