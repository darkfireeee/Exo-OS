//! disk/gpt.rs — **Real** GPT/MBR parsing on the bootloader side (UEFI path).
//!
//! This module fills a historical gap: previously, the bootloader had NO
//! partition table parser (the kernel assumed a hardcoded LBA). It now reuses
//! the **same** parser as the kernel — the shared crate `exo-partition`
//! (equivalent to `redox-os/drivers/storage/partitionlib`) — via an adapter on
//! `EFI_BLOCK_IO_PROTOCOL`. A single source of truth for GPT/MBR across all of
//! Exo-OS (bootloader + kernel), ensuring zero divergence.
//!
//! ## Usage
//! The UEFI path loads the kernel via the ESP's FAT file protocol (the firmware
//! already handles partitioning for THIS need). This module serves to **locate
//! the ExoFS partitions (ROOT/DATA) by their type-GUID** in order to pass their
//! LBAs to the kernel (BootInfo) — the kernel no longer needs to guess where its
//! volume resides. Additive: if nothing is found, boot continues normally (the
//! kernel re-scans itself via `partition_scan`).
//!
//! ## Safety
//! Read-only (`GetProtocol`, never exclusive → no conflict with the firmware FAT
//! driver). Any error (no Block I/O, invalid CRC, no ExoFS) is non-fatal and
//! treated as "unrecognized disk".

use alloc::vec::Vec;
use uefi::prelude::*;
use uefi::proto::device_path::{DevicePath, DeviceSubType, DeviceType};
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::block::BlockIO;
use uefi::proto::ProtocolPointer;
use uefi::table::boot::{
    AllocateType, MemoryType, OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol, SearchType,
};
use uefi::Identify; // brings `BlockIO::GUID` (Identify trait) into scope

// Re-export of the shared parser: bootloader and kernel manipulate EXACTLY
// the same GPT/MBR structures (Guid, PartitionType, scan, …).
pub use exo_partition::guid::{PartitionType, GUID_ESP, GUID_EXOOS_DATA, GUID_EXOOS_ROOT};
pub use exo_partition::{BlockReader, PartError, Partition, PartitionTable, Scheme};

/// Maximum number of Block I/O handles to inspect (guardrail).
const MAX_BLOCK_HANDLES: usize = 64;

/// Adapter: exposes an `EFI_BLOCK_IO_PROTOCOL` to the `exo-partition` parser.
pub struct BlockIoReader<'a> {
    io: &'a BlockIO,
    media_id: u32,
    block_size: usize,
    num_blocks: u64,
}

impl<'a> BlockIoReader<'a> {
    /// Builds the adapter from an open Block I/O protocol.
    pub fn new(io: &'a BlockIO) -> Self {
        let media = io.media();
        Self {
            media_id: media.media_id(),
            block_size: media.block_size() as usize,
            // `last_block` is the index of the last LBA → +1 for block count.
            num_blocks: media.last_block().saturating_add(1),
            io,
        }
    }
}

impl<'a> BlockReader for BlockIoReader<'a> {
    fn block_size(&self) -> usize {
        self.block_size
    }
    fn num_blocks(&self) -> u64 {
        self.num_blocks
    }
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), PartError> {
        self.io
            .read_blocks(self.media_id, lba, buf)
            .map_err(|_| PartError::Io)
    }
}

/// ExoOS layout discovered on the boot disk (absolute disk LBAs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredLayout {
    pub esp_lba: Option<u64>,
    pub root_lba: Option<u64>,
    pub root_sectors: u64,
    pub data_lba: Option<u64>,
    pub data_sectors: u64,
    pub block_size: u32,
    /// The disk itself. `None` only in an empty layout.
    pub disk: Option<Handle>,
    /// On a USB stick, that the kernel cannot read.
    pub is_usb: bool,
}

impl DiscoveredLayout {
    fn from_table(table: &PartitionTable, block_size: u32) -> Self {
        let mut out = DiscoveredLayout {
            block_size,
            ..Default::default()
        };
        if let Some(esp) = table.esp() {
            out.esp_lba = Some(esp.start_lba);
        }
        if let Some(root) = table.exofs_root() {
            out.root_lba = Some(root.start_lba);
            out.root_sectors = root.sectors;
        }
        if let Some(data) = table.exofs_data() {
            out.data_lba = Some(data.start_lba);
            out.data_sectors = data.sectors;
        }
        out
    }

    /// True if an ExoFS ROOT partition was located.
    pub fn has_exofs_root(&self) -> bool {
        self.root_lba.is_some()
    }
}

/// Non-exclusive open: nothing of the firmware is disturbed, and nothing is installed.
fn open<'a, P: ProtocolPointer + ?Sized>(
    bt: &'a BootServices,
    image_handle: Handle,
    handle: Handle,
) -> Option<ScopedProtocol<'a, P>> {
    let params = OpenProtocolParams { handle, agent: image_handle, controller: None };
    // SAFETY: the protocol is only read, and never kept after the end of the boot services.
    unsafe { bt.open_protocol::<P>(params, OpenProtocolAttributes::GetProtocol) }.ok()
}

/// True if `partition` is on `disk`: its path starts with the one of the disk.
fn is_on_disk(partition: &DevicePath, disk: &DevicePath) -> bool {
    let mut of_disk = disk.node_iter();
    let mut of_partition = partition.node_iter();
    of_disk.all(|node| of_partition.next() == Some(node))
}

fn is_usb(path: &DevicePath) -> bool {
    const KINDS: [DeviceSubType; 3] =
        [DeviceSubType::MESSAGING_USB, DeviceSubType::MESSAGING_USB_WWID, DeviceSubType::MESSAGING_USB_CLASS];
    path.node_iter().any(|node| {
        let (kind, detail) = node.full_type();
        kind == DeviceType::MESSAGING && KINDS.contains(&detail)
    })
}

/// Reads the root volume of a USB stick into memory of its own: address and size in bytes.
///
/// The kernel has no driver for USB disks. What is written to this copy is lost at power off.
pub fn load_root(
    bt: &BootServices,
    image_handle: Handle,
    layout: &DiscoveredLayout,
) -> Result<(u64, u64), &'static str> {
    /// Read at once: some firmwares fail with more.
    const CHUNK: usize = 1 << 20;
    let first = layout.root_lba.ok_or("pas de partition racine")?;
    let disk = layout.disk.and_then(|disk| open::<BlockIO>(bt, image_handle, disk)).ok_or("cle illisible")?;
    let mut reader = BlockIoReader::new(&disk);
    let block = reader.block_size();
    let end = first.checked_add(layout.root_sectors).filter(|&end| end <= reader.num_blocks());
    if end.is_none() || block == 0 || !CHUNK.is_multiple_of(block) {
        return Err("partition racine hors de la cle");
    }
    let size = usize::try_from(layout.root_sectors)
        .ok()
        .and_then(|sectors| sectors.checked_mul(block))
        .filter(|&size| size > 0)
        .ok_or("partition racine trop grande")?;
    let phys = bt
        .allocate_pages(
            AllocateType::MaxAddress(crate::memory::IDENTITY_MAP_END),
            MemoryType::LOADER_DATA,
            size.div_ceil(crate::memory::PAGE_SIZE),
        )
        .map_err(|_| "pas assez de memoire pour la partition racine")?;
    // SAFETY: just allocated for this only, of at least `size` bytes.
    let content = unsafe {
        core::ptr::write_bytes(phys as *mut u8, 0, size);
        core::slice::from_raw_parts_mut(phys as *mut u8, size)
    };
    for (i, chunk) in content.chunks_mut(CHUNK).enumerate() {
        reader
            .read_lba(first + (i * (CHUNK / block)) as u64, chunk)
            .map_err(|_| "erreur de lecture de la cle")?;
    }
    Ok((phys, size as u64))
}

/// The blocks of the root partition that may hold its superblock: the first one, and the copy at 12 KiB. Those that cannot be
/// read are left out.
pub fn read_first_blocks(bt: &BootServices, image_handle: Handle, layout: &DiscoveredLayout) -> Vec<Vec<u8>> {
    const COPY_AT: usize = 12 * 1024;
    let disk = layout.disk.and_then(|disk| open::<BlockIO>(bt, image_handle, disk));
    let (Some(disk), Some(root)) = (disk, layout.root_lba) else { return Vec::new() };
    let mut reader = BlockIoReader::new(&disk);
    let size = reader.block_size();
    if size < 512 {
        return Vec::new();
    }
    [0, COPY_AT / size]
        .into_iter()
        .filter_map(|block| {
            let mut content = alloc::vec![0u8; size];
            let lba = root.checked_add(block as u64)?;
            reader.read_lba(lba, &mut content).ok().map(|()| content)
        })
        .collect()
}

/// Scans physical disks (non-partition Block I/O) and returns the ExoOS layout of the disk that
/// exo-boot comes from if it has an ExoFS ROOT partition, else of the first GPT disk with one.
/// `None` if none is found (boot then continues normally).
///
/// Read-only, non-exclusive → does not disrupt the firmware FAT driver.
pub fn scan_boot_disk(bt: &BootServices, image_handle: Handle) -> Option<DiscoveredLayout> {
    let handles = bt
        .locate_handle_buffer(SearchType::ByProtocol(&BlockIO::GUID))
        .ok()?;
    let boot_device = open::<LoadedImage>(bt, image_handle, image_handle).and_then(|image| image.device());
    let boot_path = boot_device.and_then(|device| open::<DevicePath>(bt, image_handle, device));
    let mut other = None;

    for (i, &handle) in handles.iter().enumerate() {
        if i >= MAX_BLOCK_HANDLES {
            break;
        }
        let Some(bio) = open::<BlockIO>(bt, image_handle, handle) else { continue };

        let media = bio.media();
        // We scan ONLY whole physical disks — not logical partitions
        // (where the disk's GPT is not visible) nor absent media.
        if media.is_logical_partition() || !media.is_media_present() {
            continue;
        }
        let block_size = media.block_size();

        let mut reader = BlockIoReader::new(&bio);
        let table = match exo_partition::scan(&mut reader) {
            Ok(t) => t,
            Err(_) => continue,
        };
        if table.scheme != Scheme::Gpt {
            continue;
        }
        let mut layout = DiscoveredLayout::from_table(&table, block_size);
        if !layout.has_exofs_root() {
            continue;
        }
        let path = open::<DevicePath>(bt, image_handle, handle);
        layout.disk = Some(handle);
        layout.is_usb = path.as_ref().is_some_and(|path| is_usb(path));
        if boot_path.as_ref().zip(path.as_ref()).is_some_and(|(boot, disk)| is_on_disk(boot, disk)) {
            return Some(layout);
        }
        other = other.or(Some(layout));
    }
    other
}
