//! partition_scan — **real** ExoFS partition resolution via GPT.
//!
//! Before this module, the kernel assumed the *entire* block device was
//! the ExoFS volume (superblock read at LBA 0). That is false whenever a disk is
//! GPT-partitioned (ESP + ExoFS ROOT + ExoFS DATA): the superblock is at the
//! start of the **ROOT partition**, not at disk LBA 0.
//!
//! This module uses the shared GPT/MBR parser (`exo-partition`, equivalent to
//! redox-os/partitionlib) to locate the ExoFS ROOT partition by its
//! **type-GUID**, then wraps the global device in a
//! [`PartitionOffsetDevice`] that shifts **all** ExoFS I/O to the partition's
//! starting LBA. Thus the rest of ExoFS keeps reasoning in
//! "LBA 0 = start of volume" without any modification.
//!
//! ## Additive — zero regression
//! - **Raw** disk (current mkfs image, superblock at LBA 0, no table) ->
//!   `scan` fails / no GPT -> **no offset**, unchanged behavior.
//! - **Legacy MBR** table (no protective GPT) -> not interpreted, base 0.
//! - GPT **without** ExoFS ROOT partition -> base 0.
//! - GPT **with** ExoFS ROOT partition at `start_lba > 0` -> offset applied.
//!
//! Any parse error (signature, CRC, anti-OOM guard) is treated as
//! "no partition": we fall back to LBA 0 behavior. The guarantee is
//! thus upheld without ever risking breaking an existing volume.
//!
//! However, if a valid GPT specifies an ExoFS ROOT partition whose range
//! exceeds the physical disk capacity (or overflows `u64`), [`scan_root`]
//! returns `Err(ExofsError::InvalidSize)` instead of falling back to LBA 0.

extern crate alloc;

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::storage::virtio_adapter;
use alloc::sync::Arc;
use alloc::vec::Vec;
use exo_partition::{BlockReader, PartError, Scheme};

/// Resolved ExoFS partition: start LBA (on physical disk) + size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedPartition {
    /// First block of the partition on the physical device.
    pub base_lba: u64,
    /// Number of device blocks in the partition.
    pub sectors: u64,
}

/// Sector size of a GPT on every disk that is not 4K-native.
const GPT_SECTOR: usize = 512;

/// Adapter: exposes a kernel `Arc<dyn BlockDevice>` to the `exo-partition` parser.
///
/// A GPT counts in sectors of the disk, while drivers expose 4 KiB blocks to ExoFS. The parser
/// reads sectors of `sector_size` bytes, taken from the device block that holds them.
struct ArcDiskReader {
    disk: Arc<dyn BlockDevice>,
    sector_size: usize,
}

impl BlockReader for ArcDiskReader {
    fn block_size(&self) -> usize {
        self.sector_size
    }
    fn num_blocks(&self) -> u64 {
        let per_block = self.disk.block_size() as u64 / self.sector_size as u64;
        self.disk.total_blocks().saturating_mul(per_block)
    }
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), PartError> {
        let block_size = self.disk.block_size() as usize;
        let per_block = (block_size / self.sector_size) as u64;
        let mut block = Vec::new();
        block.try_reserve_exact(block_size).map_err(|_| PartError::Io)?;
        block.resize(block_size, 0);
        self.disk.read_block(lba / per_block, &mut block).map_err(|_| PartError::Io)?;
        let start = (lba % per_block) as usize * self.sector_size;
        let sector = block.get(start..start + buf.len()).ok_or(PartError::Io)?;
        buf.copy_from_slice(sector);
        Ok(())
    }
}

/// "Partition view" block device: shifts every LBA by `base_lba` and
/// clamps capacity to `sectors`. Transparent to the rest of ExoFS.
pub struct PartitionOffsetDevice {
    inner: Arc<dyn BlockDevice>,
    base_lba: u64,
    sectors: u64,
}

impl PartitionOffsetDevice {
    pub fn new(inner: Arc<dyn BlockDevice>, base_lba: u64, sectors: u64) -> Self {
        Self {
            inner,
            base_lba,
            sectors,
        }
    }

    #[inline]
    fn map_lba(&self, lba: u64, bytes: usize) -> ExofsResult<u64> {
        // Strict bound: reject any I/O beyond the partition (prevents
        // reading/writing into a neighboring partition if an upper layer
        // passes a wrong LBA).
        let count = (bytes as u64).div_ceil(self.inner.block_size().max(1).into()).max(1);
        if lba >= self.sectors || count > self.sectors - lba {
            return Err(crate::fs::exofs::core::ExofsError::IoError);
        }
        self.base_lba
            .checked_add(lba)
            .ok_or(crate::fs::exofs::core::ExofsError::IoError)
    }
}

impl BlockDevice for PartitionOffsetDevice {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        let phys = self.map_lba(lba, buf.len())?;
        self.inner.read_block(phys, buf)
    }

    fn read_blocks(&self, lba: u64, out: &mut [u8]) -> ExofsResult<()> {
        self.inner.read_blocks(self.map_lba(lba, out.len())?, out)
    }

    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        self.inner.write_blocks(self.map_lba(lba, bytes.len())?, bytes)
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        let phys = self.map_lba(lba, buf.len())?;
        self.inner.write_block(phys, buf)
    }

    fn block_size(&self) -> u32 {
        self.inner.block_size()
    }

    fn total_blocks(&self) -> u64 {
        // Capacity = partition size, NOT entire disk.
        self.sectors
    }

    fn flush(&self) -> ExofsResult<()> {
        self.inner.flush()
    }
}

/// Scans the disk partition table and returns the ExoFS ROOT partition
/// (by type-GUID) if — and only if — a valid GPT contains it.
///
/// **Pure** function (does not use global state) -> unit-testable.
/// - `Ok(Some(rp))` : valid GPT with ExoFS ROOT partition fitting within `disk`.
/// - `Ok(None)`     : raw disk, legacy MBR, GPT without ROOT, or parse error
///                    (CRC/signature/anti-OOM guard).
/// - `Err(InvalidSize)` : ExoFS ROOT partition extends past the physical disk end, overflows
///                        `u64`, or does not start on a device block.
///
/// The result is in device blocks.
pub fn scan_root(disk: &Arc<dyn BlockDevice>) -> Result<Option<ResolvedPartition>, ExofsError> {
    let block_size = disk.block_size() as usize;
    if block_size < GPT_SECTOR || !block_size.is_multiple_of(GPT_SECTOR) {
        return Ok(None);
    }
    // A 4K-native disk has a GPT in 4 KiB sectors; all others use 512 bytes.
    for sector_size in [block_size, GPT_SECTOR] {
        let mut reader = ArcDiskReader { disk: Arc::clone(disk), sector_size };
        // Enable the offset ONLY for a real GPT (legacy MBR is not reinterpreted, to never alter a
        // differently partitioned disk). Any scan error -> fall back to LBA 0 behavior.
        let Ok(table) = exo_partition::scan(&mut reader) else {
            continue;
        };
        let root = (table.scheme == Scheme::Gpt).then(|| table.exofs_root()).flatten();
        let Some(root) = root.filter(|r| r.start_lba != 0 && r.sectors != 0) else {
            continue;
        };
        let per_block = (block_size / sector_size) as u64;
        let end = root.start_lba.checked_add(root.sectors).ok_or(ExofsError::InvalidSize)?;
        if end > reader.num_blocks() || !root.start_lba.is_multiple_of(per_block) {
            return Err(ExofsError::InvalidSize);
        }
        return Ok(Some(ResolvedPartition {
            base_lba: root.start_lba / per_block,
            sectors: root.sectors / per_block,
        }));
    }
    Ok(None)
}

/// Resolves the ExoFS ROOT partition on the **global disk** and, if found,
/// wraps the global device in a [`PartitionOffsetDevice`] so that
/// all ExoFS I/O is shifted to the start of the partition.
///
/// Must be called **once** at mount (after `init_global_disk`, before boot
/// recovery). Idempotence is guaranteed by the fact that after wrapping, the global
/// disk is no longer a GPT at LBA 0 (the offset device already bounds the view).
///
/// - `Ok(Some(rp))` : ExoFS ROOT partition located, offset installed.
/// - `Ok(None)`     : no GPT / no ROOT partition / no disk -> LBA 0.
/// - `Err(InvalidSize)` : ExoFS ROOT partition exceeds physical disk bounds
///                        or overflows `u64`; global disk is NOT wrapped.
pub fn resolve_exofs_partition() -> Result<Option<ResolvedPartition>, ExofsError> {
    let Some(disk) = virtio_adapter::current_global_disk() else {
        return Ok(None);
    };
    let Some(rp) = scan_root(&disk)? else {
        return Ok(None);
    };
    let wrapper = Arc::new(PartitionOffsetDevice::new(disk, rp.base_lba, rp.sectors));
    virtio_adapter::replace_global_disk(wrapper);
    Ok(Some(rp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicU64, Ordering};
    use exo_partition::crc32::crc32;
    use exo_partition::gpt::GPT_SIGNATURE;
    use exo_partition::guid::{Guid, GUID_ESP, GUID_EXOOS_ROOT};
    use exo_partition::mbr::{MBR_SIGNATURE, MBR_TYPE_GPT_PROTECTIVE};
    use spin::Mutex;

    const BS: usize = 512;

    /// In-memory raw disk implementing the kernel `BlockDevice`.
    struct MemDisk {
        data: Mutex<Vec<u8>>,
        reads: AtomicU64,
    }
    impl MemDisk {
        fn new(blocks: usize) -> Self {
            Self {
                data: Mutex::new(vec![0u8; blocks * BS]),
                reads: AtomicU64::new(0),
            }
        }
        fn put(&self, lba: u64, off: usize, bytes: &[u8]) {
            let mut d = self.data.lock();
            let base = lba as usize * BS + off;
            d[base..base + bytes.len()].copy_from_slice(bytes);
        }
    }
    impl BlockDevice for MemDisk {
        fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let d = self.data.lock();
            let base = lba as usize * BS;
            if base + buf.len() > d.len() {
                return Err(crate::fs::exofs::core::ExofsError::IoError);
            }
            buf.copy_from_slice(&d[base..base + buf.len()]);
            Ok(())
        }
        fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
            let mut d = self.data.lock();
            let base = lba as usize * BS;
            if base + buf.len() > d.len() {
                return Err(crate::fs::exofs::core::ExofsError::IoError);
            }
            d[base..base + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn block_size(&self) -> u32 {
            BS as u32
        }
        fn total_blocks(&self) -> u64 {
            (self.data.lock().len() / BS) as u64
        }
        fn flush(&self) -> ExofsResult<()> {
            Ok(())
        }
    }

    /// Writes a valid GPT (protective MBR + header + table) with an ESP partition
    /// and an ExoFS ROOT partition at `root_start`/`root_sectors`.
    fn write_gpt(disk: &MemDisk, root_start: u64, root_sectors: u64) {
        // Protective MBR (LBA 0).
        disk.put(0, 446 + 4, &[MBR_TYPE_GPT_PROTECTIVE]);
        disk.put(0, 446 + 12, &0xFFFF_FFFFu32.to_le_bytes());
        disk.put(0, 510, &MBR_SIGNATURE.to_le_bytes());

        // Table (LBA 2), 4 entries of 128 B.
        let entry_size = 128usize;
        let num_entries = 4u32;
        let mut table = vec![0u8; entry_size * num_entries as usize];
        let mut mk = |slot: usize, ty: &Guid, start: u64, end: u64| {
            let o = slot * entry_size;
            table[o..o + 16].copy_from_slice(&ty.0);
            table[o + 16..o + 32].copy_from_slice(&[(slot as u8) + 1; 16]);
            table[o + 32..o + 40].copy_from_slice(&start.to_le_bytes());
            table[o + 40..o + 48].copy_from_slice(&end.to_le_bytes());
        };
        mk(0, &GUID_ESP, 2048, 2048 + 1024 - 1);
        mk(
            1,
            &GUID_EXOOS_ROOT,
            root_start,
            root_start + root_sectors - 1,
        );
        let table_crc = crc32(&table);

        // Header (LBA 1).
        let mut hdr = vec![0u8; 92];
        hdr[0..8].copy_from_slice(GPT_SIGNATURE);
        hdr[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
        hdr[24..32].copy_from_slice(&1u64.to_le_bytes());
        hdr[32..40].copy_from_slice(&(disk.total_blocks() - 1).to_le_bytes());
        hdr[40..48].copy_from_slice(&34u64.to_le_bytes());
        hdr[48..56].copy_from_slice(&(disk.total_blocks() - 34).to_le_bytes());
        hdr[56..72].copy_from_slice(&[0xCD; 16]);
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
        hdr[80..84].copy_from_slice(&num_entries.to_le_bytes());
        hdr[84..88].copy_from_slice(&(entry_size as u32).to_le_bytes());
        hdr[88..92].copy_from_slice(&table_crc.to_le_bytes());
        let hcrc = crc32(&hdr[..92]);
        hdr[16..20].copy_from_slice(&hcrc.to_le_bytes());

        disk.put(1, 0, &hdr);
        disk.put(2, 0, &table);
    }

    #[test]
    fn scan_root_finds_exofs_partition_on_gpt() {
        let disk = MemDisk::new(8192);
        write_gpt(&disk, 4096, 2048);
        let arc: Arc<dyn BlockDevice> = Arc::new(disk);
        let rp = scan_root(&arc)
            .unwrap()
            .expect("partition ExoFS ROOT trouvée");
        assert_eq!(rp.base_lba, 4096);
        assert_eq!(rp.sectors, 2048);
    }

    /// Same bytes as a [`MemDisk`], read in 4 KiB blocks: what the storage drivers expose to
    /// ExoFS, whereas the GPT counts in 512-byte sectors.
    struct Blocks4k(MemDisk);
    impl BlockDevice for Blocks4k {
        fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
            assert_eq!(buf.len(), 4096);
            self.0.read_block(lba * 8, buf)
        }
        fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
            self.0.write_block(lba * 8, buf)
        }
        fn block_size(&self) -> u32 {
            4096
        }
        fn total_blocks(&self) -> u64 {
            self.0.total_blocks() / 8
        }
        fn flush(&self) -> ExofsResult<()> {
            Ok(())
        }
    }

    fn scan_4k(root_start: u64, root_sectors: u64) -> Result<Option<ResolvedPartition>, ExofsError> {
        let disk = MemDisk::new(8192);
        write_gpt(&disk, root_start, root_sectors);
        let arc: Arc<dyn BlockDevice> = Arc::new(Blocks4k(disk));
        scan_root(&arc)
    }

    #[test]
    fn scan_root_reads_a_512_byte_gpt_on_a_4k_block_device() {
        // The result is in device blocks: 4096 / 8 and 2048 / 8.
        assert_eq!(scan_4k(4096, 2048), Ok(Some(ResolvedPartition { base_lba: 512, sectors: 256 })));
    }

    #[test]
    fn scan_root_refuses_a_partition_not_aligned_on_device_blocks() {
        assert_eq!(scan_4k(4097, 2048), Err(ExofsError::InvalidSize));
    }

    #[test]
    fn scan_root_keeps_bounds_on_a_4k_block_device() {
        assert_eq!(scan_4k(4096, 8192), Err(ExofsError::InvalidSize));
    }

    #[test]
    fn test_scan_root_rejects_partition_exceeding_disk() {
        let disk = MemDisk::new(4096);
        write_gpt(&disk, 4096, 2048);
        let arc: Arc<dyn BlockDevice> = Arc::new(disk);
        assert_eq!(scan_root(&arc), Err(ExofsError::InvalidSize));
    }

    #[test]
    fn scan_root_none_on_raw_disk() {
        // Raw disk (no MBR signature) -> no table -> base 0 preserved.
        let disk = MemDisk::new(256);
        let arc: Arc<dyn BlockDevice> = Arc::new(disk);
        assert!(matches!(scan_root(&arc), Ok(None)));
    }

    #[test]
    fn scan_root_none_on_legacy_mbr() {
        // Legacy MBR (no protective GPT) -> not interpreted -> base 0.
        let disk = MemDisk::new(256);
        disk.put(0, 446, &[0x80]);
        disk.put(0, 446 + 4, &[0x83]); // Linux type, not 0xEE
        disk.put(0, 446 + 8, &2048u32.to_le_bytes());
        disk.put(0, 446 + 12, &4096u32.to_le_bytes());
        disk.put(0, 510, &MBR_SIGNATURE.to_le_bytes());
        let arc: Arc<dyn BlockDevice> = Arc::new(disk);
        assert!(matches!(scan_root(&arc), Ok(None)));
    }

    #[test]
    fn offset_device_translates_lba() {
        // Disk large enough to hold the partition (base 4096 + 2048 sectors).
        let disk = MemDisk::new(8192);
        // Marker at physical LBA 4096 (= partition LBA 0).
        disk.put(4096, 0, b"EXOFS-SUPERBLOCK-AT-PARTITION-START");
        let inner: Arc<dyn BlockDevice> = Arc::new(disk);
        let part = PartitionOffsetDevice::new(Arc::clone(&inner), 4096, 2048);

        // Reading partition LBA 0 -> must read physical LBA 4096.
        let mut buf = vec![0u8; BS];
        part.read_block(0, &mut buf).unwrap();
        assert_eq!(&buf[..35], b"EXOFS-SUPERBLOCK-AT-PARTITION-START");

        // Capacity clamped to partition.
        assert_eq!(part.total_blocks(), 2048);
        assert_eq!(part.block_size(), BS as u32);

        // I/O beyond partition rejected.
        assert!(part.read_block(2048, &mut buf).is_err());
    }

    #[test]
    fn offset_device_write_roundtrip() {
        let disk = MemDisk::new(4096);
        let inner: Arc<dyn BlockDevice> = Arc::new(disk);
        let part = PartitionOffsetDevice::new(Arc::clone(&inner), 100, 64);

        let payload = {
            let mut v = vec![0u8; BS];
            v[..4].copy_from_slice(b"DATA");
            v
        };
        part.write_block(5, &payload).unwrap();

        // Read back via physical device at LBA 105.
        let mut buf = vec![0u8; BS];
        inner.read_block(105, &mut buf).unwrap();
        assert_eq!(&buf[..4], b"DATA");
    }
}
