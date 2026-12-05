//! ahci_driver — Ring 3 userspace AHCI/SATA storage daemon
//!
//! Enforces the formal TLA+ invariants:
//! - S19/S20: Atomic BDF/MMIO claim (`SYS_PCI_CLAIM`).
//! - S24: PCI topology registration before IRQ (`SYS_PCI_SET_TOPOLOGY`).
//! - S31: Synchronous FLUSH acknowledgment before VFS tree updates.
//! - SRV-02: Strict #![no_std], pure integer arithmetic.

#![no_std]
#![no_main]

use exo_ahci::AhciDevice;
use exo_storage_common_hal::{BlockReplyWire, ExoUserspaceStorageHal};
use exo_syscall_abi as syscall;

pub const AHCI_DRIVER_ENDPOINT: u64 = 30;
const SERVICE_NAME: &[u8] = b"ahci_driver";

#[no_mangle]
pub extern "C" fn _start() -> ! {
    let mut pci_info = syscall::PciDeviceInfo::default();
    let rc = unsafe {
        syscall::syscall6(
            syscall::SYS_PCI_FIND_DEVICE,
            0, // Wildcard vendor
            0, // Wildcard device
            1, // Class Mass Storage
            6, // Subclass SATA
            0, // Index 0
            &mut pci_info as *mut _ as u64,
        )
    };

    if rc >= 0 {
        // In standard AHCI, the AHCI Base Address Register (ABAR) resides in BAR 5
        let (bar_phys, bar_size) = if pci_info.bars[5].phys != 0 && pci_info.bars[5].size != 0 {
            (pci_info.bars[5].phys, pci_info.bars[5].size)
        } else {
            (pci_info.bar0_phys, pci_info.bar0_size)
        };

        let bdf = ((pci_info.bus as u32) << 8)
            | ((pci_info.device as u32) << 3)
            | (pci_info.function as u32);

        if bar_phys != 0 && bar_size != 0 {
            if let Ok(hal) = ExoUserspaceStorageHal::claim_and_map_pci(bar_phys, bar_size, bdf) {
                if let Ok(mut dev) = AhciDevice::new(hal) {
                    exo_storage_common_hal::run_block_server(
                        AHCI_DRIVER_ENDPOINT,
                        SERVICE_NAME,
                        &mut dev,
                    );
                }
            }
        }
    }

    // Passive fallback if no hardware is detected or initialization fails
    passive_loop()
}

fn passive_loop() -> ! {
    let _ = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            SERVICE_NAME.as_ptr() as u64,
            SERVICE_NAME.len() as u64,
            AHCI_DRIVER_ENDPOINT,
        )
    };

    let mut buf = [0u8; syscall::IPC_ENVELOPE_SIZE];
    loop {
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_IPC_RECV,
                AHCI_DRIVER_ENDPOINT,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                0,
            )
        };
        if rc >= syscall::IPC_HEADER_SIZE as i64 {
            let sender_pid = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
            let reply_wire = BlockReplyWire::error(syscall::ENODEV);
            let mut reply_packet = [0u8; syscall::IPC_ENVELOPE_SIZE];
            unsafe {
                core::ptr::write_unaligned(
                    reply_packet.as_mut_ptr().add(syscall::IPC_HEADER_SIZE) as *mut BlockReplyWire,
                    reply_wire,
                );
                let _ = syscall::syscall6(
                    syscall::SYS_IPC_SEND,
                    sender_pid as u64,
                    reply_packet.as_ptr() as u64,
                    reply_packet.len() as u64,
                    0,
                    0,
                    0,
                );
            }
        }
    }
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"");
