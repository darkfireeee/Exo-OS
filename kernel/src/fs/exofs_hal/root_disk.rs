//! Finds the disk of the root volume.
//!
//! A real machine has disks that belong to someone else. ExoFS takes a disk only if it holds an
//! ExoFS volume, or if it is blank and nothing else can be the root. A disk with anything else
//! on it is never registered, so nothing can write to it.

use super::virtio_adapter::{has_global_disk, register_global_disk};
use crate::fs::exofs::core::ExofsResult;
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::partition_scan::{scan_root, PartitionOffsetDevice};
use crate::fs::exofs::storage::superblock::{ExoSuperblockDisk, SUPERBLOCK_DISK_SIZE};
use crate::fs::exofs::syscall::object_store;
use alloc::sync::Arc;
use alloc::vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Content {
    ExoFs,
    Blank,
    /// Another system, or something unknown.
    Foreign,
}

/// What a disk holds. An unreadable disk is an error: it must not pass for a blank one.
pub fn content_of(disk: &Arc<dyn BlockDevice>) -> ExofsResult<Content> {
    match scan_root(disk) {
        Ok(None) => content_of_volume(disk.as_ref()),
        Ok(Some(root)) => {
            content_of_volume(&PartitionOffsetDevice::new(disk.clone(), root.base_lba, root.sectors))
        }
        // An ExoFS partition that goes past the end of the disk.
        Err(_) => Ok(Content::Foreign),
    }
}

fn content_of_volume(volume: &dyn BlockDevice) -> ExofsResult<Content> {
    /// Where every known partition table and file system leaves a trace.
    const LOOKED_AT: u64 = 1024 * 1024;
    let size = volume.block_size() as usize;
    if size < SUPERBLOCK_DISK_SIZE || volume.total_blocks() == 0 {
        return Ok(Content::Foreign);
    }
    let mut block = vec![0u8; size];
    volume.read_block(0, &mut block)?;
    if ExoSuperblockDisk::from_bytes(&block).is_ok_and(|sb| sb.verify().is_ok())
        || object_store::has_catalog(volume)?
    {
        return Ok(Content::ExoFs);
    }
    for lba in 0..volume.total_blocks().min(LOOKED_AT / size as u64) {
        volume.read_block(lba, &mut block)?;
        if block.iter().any(|&byte| byte != 0) {
            return Ok(Content::Foreign);
        }
    }
    Ok(Content::Blank)
}

/// Registers `disk` as the root if its content is one of `accepted`.
pub fn offer(disk: Arc<dyn BlockDevice>, accepted: &[Content]) -> bool {
    !has_global_disk()
        && content_of(&disk).is_ok_and(|content| accepted.contains(&content))
        && register_global_disk(disk)
}

#[cfg(target_os = "none")]
pub fn find() {
    use super::{ahci, ata_pio, nvme, pci_disk, ramdisk, virtio_adapter};
    use crate::drivers::{find_pci_device, reserve_for_kernel, set_kernel_device_active};
    use spin::Mutex;

    const OWN: &[Content] = &[Content::ExoFs];
    const OWN_OR_BLANK: &[Content] = &[Content::ExoFs, Content::Blank];

    if let Some(disk) = virtio_adapter::open_legacy_pci() {
        if offer(disk, OWN_OR_BLANK) {
            let first = find_pci_device(0x1AF4, 0x1001, u16::MAX, u16::MAX, 0);
            first.iter().for_each(reserve_for_kernel);
            return say("virtio");
        }
    }
    for device in pci_disk::controllers(0x08, 0x02) {
        let Some(hal) = pci_disk::KernelHal::map(&device, 0, 0x1000) else { continue };
        let Ok(mut disk) = nvme::Nvme::open(hal) else {
            say("none, an NVMe controller does not answer");
            set_kernel_device_active(&device, false);
            continue;
        };
        let namespaces = disk.namespaces();
        let disk = Arc::new(nvme::NvmeDisk(Mutex::new(disk)));
        for namespace in namespaces {
            if disk.0.lock().select(namespace).is_ok() && offer(disk.clone(), OWN) {
                reserve_for_kernel(&device);
                return say("NVMe");
            }
        }
        disk.0.lock().stop();
        set_kernel_device_active(&device, false);
    }
    for device in pci_disk::controllers(0x06, 0x01) {
        let open = || pci_disk::KernelHal::map(&device, 5, ahci::MIN_WINDOW);
        let Some(hal) = open() else { continue };
        for port in ahci::start_controller(&hal) {
            let Some(Ok(disk)) = open().map(|hal| ahci::Ahci::open(hal, port)) else { continue };
            let disk = Arc::new(ahci::AhciDisk(Mutex::new(disk)));
            if offer(disk.clone(), OWN) {
                reserve_for_kernel(&device);
                return say("SATA");
            }
            disk.0.lock().stop();
        }
        set_kernel_device_active(&device, false);
    }
    let ide = ata_pio::open();
    if ide.clone().is_some_and(|disk| offer(disk, OWN)) {
        return say("IDE");
    }
    if ramdisk::init_global_disk_ramdisk() {
        return say("memory: files are lost at power off");
    }
    if ide.is_some_and(|disk| offer(disk, OWN_OR_BLANK)) {
        say("blank IDE disk");
    }
}

#[cfg(target_os = "none")]
fn say(what: &str) {
    for part in ["exofs: root disk: ", what, "\n"] {
        part.bytes().for_each(crate::arch::x86_64::debug_e9_byte);
    }
}
