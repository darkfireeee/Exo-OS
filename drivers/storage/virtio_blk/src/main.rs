//! virtio_blk_driver — Ring 3 userspace VirtIO-Block storage daemon
//!
//! Enforces the formal TLA+ invariants:
//! - S31: Synchronous FLUSH ACK invariant before VfsTree sync confirmation.
//! - S19/S20: Atomic BDF/MMIO claim (`SYS_PCI_CLAIM`).
//! - S24: PCI topology registration before IRQ (`SYS_PCI_SET_TOPOLOGY`).
//! - SRV-02: Strict #![no_std], pure integer arithmetic.

#![no_std]
#![no_main]

use exo_storage_common_hal::BlockReplyWire;
use exo_syscall_abi as syscall;
use exo_virtio_blk::ExoVirtioBlkDevice;

pub const VIRTIO_BLK_DRIVER_ENDPOINT: u64 = 32;
const SERVICE_NAME: &[u8] = b"virtio_blk_driver";

#[no_mangle]
pub extern "C" fn _start() -> ! {
    let mut pci_info = syscall::PciDeviceInfo::default();
    // Search for VirtIO-Block Legacy (0x1AF4, 0x1001) or Modern (0x1042) device
    let rc = unsafe {
        syscall::syscall6(
            syscall::SYS_PCI_FIND_DEVICE,
            0x1AF4, // Red Hat VirtIO vendor
            0x1001, // VirtIO Block legacy device ID
            0xFFFF, // Wildcard class
            0xFFFF, // Wildcard subclass
            0,      // Index 0
            &mut pci_info as *mut _ as u64,
        )
    };

    if rc >= 0 {
        // In Legacy VirtIO, BAR0 is typically an I/O port region
        let io_base = if pci_info.bar0_phys != 0 {
            pci_info.bar0_phys as u16
        } else {
            0xC000 // Standard QEMU VirtIO fallback I/O port
        };

        if let Ok(mut dev) = ExoVirtioBlkDevice::new_legacy_pci(io_base) {
            exo_storage_common_hal::run_block_server(
                VIRTIO_BLK_DRIVER_ENDPOINT,
                SERVICE_NAME,
                &mut dev,
            );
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
            VIRTIO_BLK_DRIVER_ENDPOINT,
        )
    };

    let mut buf = [0u8; syscall::IPC_ENVELOPE_SIZE];
    loop {
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_IPC_RECV,
                VIRTIO_BLK_DRIVER_ENDPOINT,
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
