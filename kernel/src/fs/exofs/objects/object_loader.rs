// SPDX-License-Identifier: GPL-3.0
// ExoFS — object_loader.rs
// ObjectLoader — reconstruction of a LogicalObject from disk.
//
// Rules:
//   HDR-03   : LogicalObjectDisk.verify() BEFORE any use
//   DAG-01   : NO imports from storage/, ipc/, process/, arch/ — injected read
//   ARITH-02 : checked_add / saturating_* everywhere
//   OOM-02   : try_reserve everywhere

use alloc::sync::Arc;
use core::fmt;
use core::mem;

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;
use crate::fs::exofs::objects::logical_object::{
    LogicalObject, LogicalObjectDisk, LogicalObjectRef,
};
use crate::scheduler::sync::rwlock::RwLock;

// ── Read function type (DAG-01: injection) ────────────────────────────────────

/// Type of the injected disk read function (DAG-01: neither storage nor ipc).
///
/// `fn(offset, buf) -> ExofsResult<()>`
/// Reads exactly `buf.len()` bytes from `offset` on disk.
pub type ReadFn = fn(DiskOffset, &mut [u8]) -> ExofsResult<()>;

// ── Load parameters ────────────────────────────────────────────────────────────

/// Parameters for loading a LogicalObject.
pub struct LoadParams {
    /// Disk offset of the LogicalObjectDisk.
    pub disk_offset: DiskOffset,
    /// True if inline data must be verified against the BlobId.
    pub verify_content: bool,
    /// Injected read function (DAG-01).
    pub read_fn: ReadFn,
}

impl LoadParams {
    pub fn new(offset: DiskOffset, verify: bool, read_fn: ReadFn) -> Self {
        Self {
            disk_offset: offset,
            verify_content: verify,
            read_fn,
        }
    }
}

// ── Load result ────────────────────────────────────────────────────────────────

/// Result of a successful load.
pub struct LoadResult {
    /// Reference to the loaded object.
    pub object: LogicalObjectRef,
    /// Disk offset from which it was read.
    pub disk_offset: DiskOffset,
    /// Effective bytes read (LogicalObjectDisk = 256 B minimum).
    pub bytes_read: usize,
}

// ── ObjectLoader ───────────────────────────────────────────────────────────────

/// Loads and reconstructs a `LogicalObject` from its on-disk representation.
///
/// DAG-01: physical read is provided by the caller via `LoadParams.read_fn`.
/// HDR-03: `LogicalObjectDisk.verify()` is called first on the buffer.
pub struct ObjectLoader;

impl ObjectLoader {
    fn disk_to_bytes(disk: &LogicalObjectDisk) -> [u8; 256] {
        let mut out = [0u8; 256];
        // SAFETY: LogicalObjectDisk is #[repr(C)] and callers are guarded
        // by the size assertions in the logical_object module.
        unsafe {
            core::ptr::copy_nonoverlapping(
                disk as *const LogicalObjectDisk as *const u8,
                out.as_mut_ptr(),
                256,
            );
        }
        out
    }

    // ── Primary load ───────────────────────────────────────────────────────────

    /// Loads a `LogicalObject` from its disk offset.
    ///
    /// Protocol:
    /// 1. Read 256 bytes (= `size_of::<LogicalObjectDisk>()`) via `read_fn`.
    /// 2. Verify checksum and version (HDR-03).
    /// 3. Reconstruct the in-memory `LogicalObject`.
    /// 4. If inline + verify_content, verify the payload BlobId.
    pub fn load(params: &LoadParams) -> ExofsResult<LoadResult> {
        let disk_size = mem::size_of::<LogicalObjectDisk>();

        // On-stack buffer, explicit initialization.
        let mut buf = [0u8; mem::size_of::<LogicalObjectDisk>()];
        assert_eq!(buf.len(), 256, "LogicalObjectDisk doit être 256 octets");

        // Read via the injected function (DAG-01).
        (params.read_fn)(params.disk_offset, &mut buf)?;

        // SAFETY: LogicalObjectDisk is #[repr(C, packed)], buf is aligned.
        let lod: LogicalObjectDisk =
            unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const LogicalObjectDisk) };

        // HDR-03: verify checksum and version BEFORE any use.
        lod.verify()?;

        // Reconstruct in-memory object.
        let obj = LogicalObject::from_disk(&lod)?;

        // Optional inline content verification.
        if params.verify_content && obj.is_inline() {
            Self::verify_inline_content(&obj)?;
        }

        EPOCH_STATS.inc_objects_read();

        let arc = Arc::new(RwLock::new(obj));
        Ok(LoadResult {
            object: arc,
            disk_offset: params.disk_offset,
            bytes_read: disk_size,
        })
    }

    /// Loads a `LogicalObject` from a pre-filled buffer (avoids a disk read
    /// if the buffer is already cached).
    ///
    /// HDR-03: `verify()` is called first on the buffer.
    pub fn load_from_buf(
        buf: &[u8; 256],
        _disk_offset: DiskOffset,
        verify_content: bool,
    ) -> ExofsResult<LogicalObjectRef> {
        // SAFETY: LogicalObjectDisk is #[repr(C, packed)], same size.
        let lod: LogicalObjectDisk =
            unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const LogicalObjectDisk) };
        lod.verify()?;

        let obj = LogicalObject::from_disk(&lod)?;
        if verify_content && obj.is_inline() {
            Self::verify_inline_content(&obj)?;
        }

        EPOCH_STATS.inc_objects_read();
        Ok(Arc::new(RwLock::new(obj)))
    }

    /// Batch-loads multiple contiguous objects on disk.
    ///
    /// OOM-02: allocates the vector in one operation.
    /// DAG-01: always via `read_fn`.
    pub fn load_batch(
        base_offset: DiskOffset,
        count: usize,
        verify: bool,
        read_fn: ReadFn,
    ) -> ExofsResult<alloc::vec::Vec<LoadResult>> {
        if count == 0 {
            return Ok(alloc::vec::Vec::new());
        }
        let disk_size = mem::size_of::<LogicalObjectDisk>() as u64;
        let mut results = alloc::vec::Vec::new();
        results
            .try_reserve(count)
            .map_err(|_| ExofsError::NoMemory)?;

        for i in 0..count {
            let offset = DiskOffset(
                base_offset
                    .0
                    .checked_add(i as u64 * disk_size)
                    .ok_or(ExofsError::Overflow)?,
            );
            let params = LoadParams::new(offset, verify, read_fn);
            let res = Self::load(&params)?;
            results.push(res);
        }
        Ok(results)
    }

    // ── Inline content verification ───────────────────────────────────────────

    /// Verifies that inline data matches the object's BlobId.
    ///
    /// HDR-03 / HASH-01: recomputes Blake3 and compares.
    fn verify_inline_content(obj: &LogicalObject) -> ExofsResult<()> {
        if let Some(inline) = obj.physical_ref.as_inline() {
            inline.validate()?;
            let computed = crate::fs::exofs::core::compute_blob_id(inline.as_slice());
            if computed != obj.blob_id {
                return Err(ExofsError::Corrupt);
            }
        }
        Ok(())
    }

    // ── Serialization ─────────────────────────────────────────────────────────

    /// Serializes a `LogicalObject` to its on-disk buffer for writing.
    ///
    /// Returns the 256 bytes with the computed checksum.
    pub fn serialize(obj_ref: &LogicalObjectRef) -> [u8; 256] {
        let obj = obj_ref.read();
        let disk = obj.to_disk();
        Self::disk_to_bytes(&disk)
    }
}

// ── LoaderStats ────────────────────────────────────────────────────────────────

/// Loader statistics.
#[derive(Default, Debug)]
pub struct LoaderStats {
    pub total_reads: u64,
    pub verify_failures: u64,
    pub inline_verified: u64,
    pub batch_reads: u64,
    pub cache_hits: u64,
}

impl LoaderStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_read(&mut self, from_cache: bool) {
        self.total_reads = self.total_reads.saturating_add(1);
        if from_cache {
            self.cache_hits = self.cache_hits.saturating_add(1);
        }
    }

    pub fn record_verify_failure(&mut self) {
        self.verify_failures = self.verify_failures.saturating_add(1);
    }
}

impl fmt::Display for LoaderStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "LoaderStats {{ reads: {}, verify_fail: {}, inline_ok: {}, \
             batch: {}, cache_hits: {} }}",
            self.total_reads,
            self.verify_failures,
            self.inline_verified,
            self.batch_reads,
            self.cache_hits,
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::objects::logical_object::LOGICAL_OBJECT_VERSION;

    fn make_disk() -> [u8; 256] {
        let mut d = LogicalObjectDisk {
            object_id: [1u8; 32],
            blob_id: [2u8; 32],
            epoch_create: 1,
            epoch_modify: 2,
            blob_offset: 0,
            data_size: 0,
            flags: 0,
            kind: 0,  // Blob
            class: 1, // Class1
            ref_count: 1,
            mode: 0o644,
            uid: 0,
            gid: 0,
            version: LOGICAL_OBJECT_VERSION,
            _pad0: [0; 3],
            generation: 0,
            _pad1: [0; 64],
            checksum: [0; 32],
            _pad2: [0; 32],
        };
        d.checksum = d.compute_checksum();
        ObjectLoader::disk_to_bytes(&d)
    }

    #[test]
    fn test_load_from_buf_ok() {
        let buf = make_disk();
        let obj_ref = ObjectLoader::load_from_buf(&buf, DiskOffset(0), false).test_unwrap();
        let obj = obj_ref.read();
        assert_eq!(obj.data_size, 0);
    }

    #[test]
    fn test_load_from_buf_corrupt() {
        let mut buf = make_disk();
        buf[50] ^= 0xFF; // Corruption.
        let res = ObjectLoader::load_from_buf(&buf, DiskOffset(0), false);
        assert!(res.is_err());
    }

    #[test]
    fn test_serialize_roundtrip() {
        let buf = make_disk();
        let obj_ref = ObjectLoader::load_from_buf(&buf, DiskOffset(0), false).test_unwrap();
        let out = ObjectLoader::serialize(&obj_ref);
        // Checksum must remain consistent.
        let obj2 = ObjectLoader::load_from_buf(&out, DiskOffset(0), false).test_unwrap();
        let o1 = obj_ref.read();
        let o2 = obj2.read();
        assert_eq!(o1.data_size, o2.data_size);
    }
}
