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

use uefi::prelude::*;
use uefi::proto::media::block::BlockIO;
use uefi::table::boot::{OpenProtocolAttributes, OpenProtocolParams, SearchType};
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

/// Scans physical disks (non-partition Block I/O) and returns the ExoOS
/// layout of the **first GPT disk containing an ExoFS ROOT partition**.
/// `None` if none is found (boot then continues normally).
///
/// Read-only, non-exclusive → does not disrupt the firmware FAT driver.
pub fn scan_boot_disk(bt: &BootServices, image_handle: Handle) -> Option<DiscoveredLayout> {
    let handles = bt
        .locate_handle_buffer(SearchType::ByProtocol(&BlockIO::GUID))
        .ok()?;

    for (i, &handle) in handles.iter().enumerate() {
        if i >= MAX_BLOCK_HANDLES {
            break;
        }
        // NON-exclusive open (GetProtocol): read-only inspection.
        // SAFETY: we install nothing, do not retain the protocol beyond this
        // scope, and agent = image_handle (our own image).
        let params = OpenProtocolParams {
            handle,
            agent: image_handle,
            controller: None,
        };
        let bio = match unsafe { bt.open_protocol::<BlockIO>(params, OpenProtocolAttributes::GetProtocol) }
        {
            Ok(b) => b,
            Err(_) => continue,
        };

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
        let layout = DiscoveredLayout::from_table(&table, block_size);
        if layout.has_exofs_root() {
            return Some(layout);
        }
    }
    None
}
