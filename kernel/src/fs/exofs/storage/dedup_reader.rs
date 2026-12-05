// kernel/src/fs/exofs/storage/dedup_reader.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Deduplication on Read — ExoFS
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// DedupReader resolves a BlobId to its disk offset to enable reading
// a deduplicated blob. It maintains a cache of recent resolutions
// to avoid querying the main index every time.
//
// Rules:
// - HDR-03   : BlobId is verified before any read.
// - OOM-02   : try_reserve before every allocation.

use crate::fs::exofs::core::blob_id::verify_blob_id;
use crate::fs::exofs::core::{BlobId, DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::dedup_writer::{DedupEntry, DedupWriter};
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// ResolveResult — result of resolving a BlobId
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ResolveResult {
    pub blob_id: BlobId,
    pub offset: DiskOffset,
    pub size: u64,
    pub cached: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// ResolutionCache — lightweight LRU cache of BlobId->offset resolutions
// ─────────────────────────────────────────────────────────────────────────────

const RESOLVE_CACHE_CAP: usize = 64;

struct CacheEntry {
    blob_id: BlobId,
    offset: DiskOffset,
    size: u64,
    tick: u64,
}

struct ResolutionCache {
    entries: Vec<CacheEntry>,
    tick: u64,
}

impl ResolutionCache {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            tick: 0,
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn lookup(&mut self, id: &BlobId) -> Option<ResolveResult> {
        let tick = self.next_tick();
        for e in &mut self.entries {
            if e.blob_id == *id {
                e.tick = tick;
                return Some(ResolveResult {
                    blob_id: *id,
                    offset: e.offset,
                    size: e.size,
                    cached: true,
                });
            }
        }
        None
    }

    fn insert(&mut self, id: BlobId, offset: DiskOffset, size: u64) -> ExofsResult<()> {
        let tick = self.next_tick();
        // LRU eviction if full.
        if self.entries.len() >= RESOLVE_CACHE_CAP {
            if let Some(lru_idx) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.tick)
                .map(|(i, _)| i)
            {
                self.entries.swap_remove(lru_idx);
            }
        }
        self.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.entries.push(CacheEntry {
            blob_id: id,
            offset,
            size,
            tick,
        });
        Ok(())
    }

    fn invalidate(&mut self, id: &BlobId) {
        if let Some(pos) = self.entries.iter().position(|e| e.blob_id == *id) {
            self.entries.swap_remove(pos);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
    fn len(&self) -> usize {
        self.entries.len()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DedupReader
// ─────────────────────────────────────────────────────────────────────────────

use crate::scheduler::sync::spinlock::SpinLock;

pub struct DedupReader {
    cache: SpinLock<ResolutionCache>,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    verify_errors: AtomicU64,
}

impl DedupReader {
    pub fn new() -> Self {
        Self {
            cache: SpinLock::new(ResolutionCache::new()),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            verify_errors: AtomicU64::new(0),
        }
    }

    /// Resolves a BlobId to its offset via the DedupWriter index.
    pub fn resolve(&self, blob_id: &BlobId, index: &DedupWriter) -> ExofsResult<ResolveResult> {
        // 1. Check the cache.
        {
            let mut cache = self.cache.lock();
            if let Some(r) = cache.lookup(blob_id) {
                drop(cache);
                self.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(r);
            }
        }

        // 2. Query the index.
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
        let entry = index.lookup_by_id(blob_id).ok_or(ExofsError::NotFound)?;
        let result = ResolveResult {
            blob_id: entry.blob_id,
            offset: entry.offset,
            size: entry.size,
            cached: false,
        };
        let mut cache = self.cache.lock();
        cache.insert(entry.blob_id, entry.offset, entry.size)?;
        Ok(result)
    }

    /// Resolves from a known entry (after reading the superblock or tree).
    pub fn resolve_from_entry(&self, entry: &DedupEntry) -> ExofsResult<ResolveResult> {
        let r = ResolveResult {
            blob_id: entry.blob_id,
            offset: entry.offset,
            size: entry.size,
            cached: false,
        };
        // Store in cache.
        let mut cache = self.cache.lock();
        let _ = cache.insert(entry.blob_id, entry.offset, entry.size);
        Ok(r)
    }

    /// Reads a deduplicated blob and verifies its integrity.
    ///
    /// HDR-03: BlobId is verified AFTER reading.
    pub fn read_and_verify(
        &self,
        blob_id: &BlobId,
        offset: DiskOffset,
        size: u64,
        read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
    ) -> ExofsResult<Vec<u8>> {
        let sz = size as usize;
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve(sz).map_err(|_| ExofsError::NoMemory)?;
        buf.resize(sz, 0u8);

        let n = read_fn(offset, &mut buf)?;
        STORAGE_STATS.add_read(n as u64);

        // HDR-03: verify integrity via BlobId.
        if !verify_blob_id(blob_id, &buf[..n]) {
            self.verify_errors.fetch_add(1, Ordering::Relaxed);
            STORAGE_STATS.inc_io_error();
            return Err(ExofsError::ChecksumMismatch);
        }

        buf.truncate(n);
        Ok(buf)
    }

    /// Invalidates an entry from the resolution cache.
    pub fn invalidate(&self, blob_id: &BlobId) {
        self.cache.lock().invalidate(blob_id);
    }

    pub fn invalidate_all(&self) {
        self.cache.lock().clear();
    }

    pub fn cache_hit_count(&self) -> u64 {
        self.cache_hits.load(Ordering::Relaxed)
    }
    pub fn cache_miss_count(&self) -> u64 {
        self.cache_misses.load(Ordering::Relaxed)
    }
    pub fn verify_error_count(&self) -> u64 {
        self.verify_errors.load(Ordering::Relaxed)
    }
    pub fn cache_size(&self) -> usize {
        self.cache.lock().len()
    }

    pub fn cache_hit_rate_pct(&self) -> u64 {
        let h = self.cache_hit_count();
        let m = self.cache_miss_count();
        let t = h.saturating_add(m);
        if t == 0 {
            0
        } else {
            h * 100 / t
        }
    }
}

impl Default for DedupReader {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DedupReadPipeline — complete read pipeline with deduplication
// ─────────────────────────────────────────────────────────────────────────────

pub struct DedupReadPipeline<'a> {
    reader: &'a DedupReader,
    #[allow(dead_code)]
    writer: &'a DedupWriter,
}

impl<'a> DedupReadPipeline<'a> {
    pub fn new(reader: &'a DedupReader, writer: &'a DedupWriter) -> Self {
        Self { reader, writer }
    }

    /// Reads a blob by BlobId. Queries the index then reads from disk.
    pub fn read_blob(
        &self,
        blob_id: &BlobId,
        read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
    ) -> ExofsResult<Vec<u8>> {
        let resolved = self.reader.resolve(blob_id, self.writer)?;
        self.reader
            .read_and_verify(blob_id, resolved.offset, resolved.size, read_fn)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::blob_id::compute_blob_id;

    fn mock_read(buf: Vec<u8>) -> impl Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize> {
        move |_off, out| {
            let n = out.len().min(buf.len());
            out[..n].copy_from_slice(&buf[..n]);
            Ok(n)
        }
    }

    #[test]
    fn test_resolve_not_found_without_index() {
        let reader = DedupReader::new();
        let writer = DedupWriter::new();
        let id = compute_blob_id(b"test");
        let r = reader.resolve(&id, &writer);
        assert!(r.is_err());
    }

    #[test]
    fn test_resolve_hits_writer_index_and_caches_entry() {
        let reader = DedupReader::new();
        let writer = DedupWriter::new();
        let data = b"writer indexed blob";
        let id = compute_blob_id(data);
        writer
            .register(id, DiskOffset(12288), data.len() as u64)
            .test_unwrap();

        let resolved = reader.resolve(&id, &writer).test_unwrap();
        assert_eq!(resolved.offset, DiskOffset(12288));
        assert!(!resolved.cached);
        assert_eq!(reader.cache_size(), 1);
    }

    #[test]
    fn test_resolve_from_entry() {
        let reader = DedupReader::new();
        let data = b"dedup blob data";
        let id = compute_blob_id(data);
        let entry = DedupEntry::new(id, DiskOffset(4096), data.len() as u64);
        let r = reader.resolve_from_entry(&entry).test_unwrap();
        assert_eq!(r.offset, DiskOffset(4096));
        assert_eq!(reader.cache_size(), 1);
    }

    #[test]
    fn test_read_and_verify_ok() {
        let reader = DedupReader::new();
        let data = b"verified blob content";
        let id = compute_blob_id(data);
        let buf = data.to_vec();
        let rfn = mock_read(buf);
        let result = reader.read_and_verify(&id, DiskOffset(0), data.len() as u64, &rfn);
        assert!(result.is_ok());
        assert_eq!(result.test_unwrap(), data);
    }

    #[test]
    fn test_cache_invalidate() {
        let reader = DedupReader::new();
        let data = b"cache test data";
        let id = compute_blob_id(data);
        let entry = DedupEntry::new(id, DiskOffset(0), data.len() as u64);
        reader.resolve_from_entry(&entry).test_unwrap();
        assert_eq!(reader.cache_size(), 1);
        reader.invalidate(&id);
        assert_eq!(reader.cache_size(), 0);
    }

    #[test]
    fn test_pipeline_reads_blob_via_writer_index() {
        let reader = DedupReader::new();
        let writer = DedupWriter::new();
        let data = b"pipeline dedup payload";
        let id = compute_blob_id(data);
        writer
            .register(id, DiskOffset(4096), data.len() as u64)
            .test_unwrap();
        let pipeline = DedupReadPipeline::new(&reader, &writer);
        let result = pipeline
            .read_blob(&id, &mock_read(data.to_vec()))
            .test_unwrap();
        assert_eq!(result, data);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DedupReadStats — global read report
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Default, Debug, Clone, Copy)]
pub struct DedupReadStats {
    pub total_reads: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub verify_errors: u64,
    pub bytes_served: u64,
}

impl DedupReadStats {
    pub fn cache_hit_pct(&self) -> u64 {
        let t = self.cache_hits.saturating_add(self.cache_misses);
        if t == 0 {
            0
        } else {
            self.cache_hits * 100 / t
        }
    }

    pub fn error_pct(&self) -> u64 {
        if self.total_reads == 0 {
            0
        } else {
            self.verify_errors * 100 / self.total_reads
        }
    }
}

impl DedupReader {
    pub fn stats(&self) -> DedupReadStats {
        DedupReadStats {
            total_reads: self
                .cache_hit_count()
                .saturating_add(self.cache_miss_count()),
            cache_hits: self.cache_hit_count(),
            cache_misses: self.cache_miss_count(),
            verify_errors: self.verify_error_count(),
            bytes_served: 0, // Updated only with additional counters.
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// verify_blob_integrity — independent verification of a blob
// ─────────────────────────────────────────────────────────────────────────────

/// Verifies the integrity of an in-memory blob against its BlobId.
pub fn verify_blob_integrity(data: &[u8], blob_id: &BlobId) -> bool {
    verify_blob_id(blob_id, data)
}

/// Resolves and reads a blob in a single call.
pub fn resolve_and_read(
    blob_id: &BlobId,
    entry: &crate::fs::exofs::storage::dedup_writer::DedupEntry,
    reader: &DedupReader,
    read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
) -> ExofsResult<Vec<u8>> {
    reader.read_and_verify(blob_id, entry.offset, entry.size, read_fn)
}

// ─────────────────────────────────────────────────────────────────────────────
// MultiDedupReader — reads multiple deduplicated blobs in batch
// ─────────────────────────────────────────────────────────────────────────────

pub struct MultiDedupRead {
    pub blob_id: BlobId,
    pub data: Vec<u8>,
    pub ok: bool,
}

pub fn read_blobs_batch(
    items: &[(BlobId, DiskOffset, u64)],
    reader: &DedupReader,
    read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
) -> ExofsResult<Vec<MultiDedupRead>> {
    let mut results: Vec<MultiDedupRead> = Vec::new();
    results
        .try_reserve(items.len())
        .map_err(|_| ExofsError::NoMemory)?;

    for (blob_id, offset, size) in items {
        match reader.read_and_verify(blob_id, *offset, *size, read_fn) {
            Ok(data) => {
                results.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                results.push(MultiDedupRead {
                    blob_id: *blob_id,
                    data,
                    ok: true,
                });
            }
            Err(_) => {
                results.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                results.push(MultiDedupRead {
                    blob_id: *blob_id,
                    data: Vec::new(),
                    ok: false,
                });
            }
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests_extra {
    use super::*;
    use crate::fs::exofs::core::blob_id::compute_blob_id;

    #[test]
    fn test_verify_blob_integrity_ok() {
        let data = b"integrity check data";
        let blob_id = compute_blob_id(data);
        assert!(verify_blob_integrity(data, &blob_id));
    }

    #[test]
    fn test_verify_blob_integrity_fail() {
        let data = b"integrity check data";
        let blob_id = compute_blob_id(data);
        let corrupt = b"corrupted data XXXX!";
        assert!(!verify_blob_integrity(corrupt, &blob_id));
    }

    #[test]
    fn test_stats_snapshot() {
        let reader = DedupReader::new();
        let stats = reader.stats();
        assert_eq!(stats.total_reads, 0);
    }
}
