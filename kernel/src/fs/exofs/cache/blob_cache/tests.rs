//! Unit tests of the cache.

use alloc::sync::Arc;
use alloc::vec::Vec;

use core::sync::atomic::AtomicU64;

use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::cache::BlobCache;
use super::entry::{
    ARC_HEADER_BYTES, BLOB_ALLOC_PAGE_BYTES, BLOB_CACHE_MAX_BYTES, BLOB_PAGE_SIZE, BlobEntry,
    MAX_CONTIGUOUS_BYTES, contiguous_buffer,
};
use super::folder::NameChange;
use super::snapshot::{BlobPageWriter, BlobPieces, BlobSnapshot};

fn blob(b: u8) -> BlobId {
    BlobId([b; 32])
}

#[test]
fn test_insert_and_get() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
    assert!(c.get(&blob(1)).is_some());
}

/// The pages made while reading the disk are those of the same content in one piece.
#[test]
fn test_page_writer_same_as_one_buffer() {
    let sizes = [0, 1, 4096, BLOB_PAGE_SIZE - 1, BLOB_PAGE_SIZE, BLOB_PAGE_SIZE + 1];
    let sizes = sizes.into_iter().chain([3 * BLOB_PAGE_SIZE, 5 * BLOB_PAGE_SIZE + 77]);
    for len in sizes {
        // The third page is a hole.
        let hole = 2 * BLOB_PAGE_SIZE..3 * BLOB_PAGE_SIZE;
        let data: Vec<u8> =
            (0..len).map(|i| if hole.contains(&i) { 0 } else { (i % 251) as u8 + 1 }).collect();
        for chunk in [1, 511, 4096, BLOB_PAGE_SIZE, 3 * BLOB_PAGE_SIZE + 5] {
            let mut writer = BlobPageWriter::new(len).test_unwrap();
            data.chunks(chunk).for_each(|c| writer.push(c).test_unwrap());
            let entry = writer.into_entry(0).test_unwrap();
            assert_eq!(entry.len, len);
            assert_eq!(entry.pages, BlobEntry::new(data.clone(), 0).test_unwrap().pages);
            assert!(!entry.dirty);
            let frozen = BlobSnapshot::of(blob(1), &entry).test_unwrap();
            assert_eq!(frozen.to_vec().test_unwrap(), data);
        }
    }
}

#[test]
fn test_contiguous_buffer_has_the_limit_of_the_kernel() {
    assert!(contiguous_buffer::<u8>(MAX_CONTIGUOUS_BYTES).is_ok());
    assert!(contiguous_buffer::<u8>(MAX_CONTIGUOUS_BYTES + 1).is_err());
    assert!(contiguous_buffer::<u64>(MAX_CONTIGUOUS_BYTES / 8 + 1).is_err());
}

/// Writes of every size and place, against a simple model.
#[test]
fn a_write_changes_its_bytes_and_no_other() {
    let mut entry = BlobEntry::new(Vec::new(), 0).test_unwrap();
    let (mut model, mut random): (Vec<u8>, u64) = (Vec::new(), 0x9E37_79B9_7F4A_7C15);
    for turn in 0..4000 {
        random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
        let edge = (random >> 40) as usize % 5 * BLOB_PAGE_SIZE;
        let offset = (edge + (random >> 20) as usize % 9).saturating_sub(4);
        let size = 1 + (random >> 8) as usize % [6, BLOB_PAGE_SIZE + 5, 3 * BLOB_PAGE_SIZE][turn % 3];
        // Zeros now and then: they leave holes.
        let bytes: Vec<u8> = (0..size).map(|i| if random & 3 == 0 { 0 } else { (i + turn) as u8 }).collect();
        // Somebody may be reading what was there, or saving it.
        let held = (random & 4 == 0).then(|| (BlobSnapshot::of(blob(1), &entry).test_unwrap(), model.clone()));
        if size <= BlobEntry::IN_PLACE && random & 8 == 0 {
            entry.write_in_place(offset, &bytes).test_unwrap();
        } else {
            entry.write_range(offset, &bytes).test_unwrap();
        }
        assert!(held.is_none_or(|(held, before)| held.to_vec().test_unwrap() == before));
        model.resize(model.len().max(offset + size), 0);
        model[offset..offset + size].copy_from_slice(&bytes);
        assert_eq!(entry.len, model.len());
        // A hole is never kept as a page of zeros.
        assert!(entry.pages.iter().flatten().all(|page| !BlobEntry::is_zero_slice(&page[..])));
        let from = (random >> 30) as usize % (model.len() + 10);
        let (pieces, want) = (BlobPieces::of(&entry, from, size), model.get(from..).unwrap_or(&[]));
        let mut got = Vec::new();
        assert!(pieces.each(|at, piece| {
            assert_eq!(at, got.len());
            got.extend_from_slice(piece);
            true
        }));
        assert_eq!(got, want[..want.len().min(size).min(BlobPieces::SIZE)]);
        if turn % 50 == 49 {
            assert_eq!(entry.to_vec().test_unwrap(), model);
            (entry, model) = (BlobEntry::new(Vec::new(), 0).test_unwrap(), Vec::new());
        }
    }
}

/// Writers of the same blob at the same time: each one adds to its own bytes, and none is lost.
#[test]
fn writers_together_lose_nothing() {
    const WRITERS: usize = 4;
    const TURNS: usize = 300;
    let cache = BlobCache::new_const();
    cache.insert(blob(1), Vec::new()).test_unwrap();
    std::thread::scope(|scope| {
        for who in 0..WRITERS {
            let cache = &cache;
            scope.spawn(move || {
                for turn in 0..TURNS {
                    // All in the same page.
                    cache.write_at(blob(1), (turn * WRITERS + who) * 2, &[who as u8 + 1; 2]).test_unwrap();
                    // At the end, wherever it is.
                    while cache.write_at_if(blob(1), 9000 + turn, &[7], |_| turn % 2 == 0).test_unwrap().is_some() != (turn % 2 == 0) {}
                }
            });
        }
    });
    let bytes = cache.read_at(&blob(1), 0, TURNS * WRITERS * 2).test_unwrap();
    assert!(bytes.chunks(2).enumerate().all(|(i, pair)| pair == [(i % WRITERS) as u8 + 1; 2]));
}

/// Two programs add lines to the same file: each line finds its own place.
#[test]
fn what_is_added_at_the_end_is_never_covered() {
    let cache = BlobCache::new_const();
    cache.insert(blob(1), Vec::new()).test_unwrap();
    std::thread::scope(|scope| {
        for who in 1..=3u8 {
            let cache = &cache;
            scope.spawn(move || {
                for _ in 0..400 {
                    let add = || {
                        let end = cache.len(&blob(1)).test_unwrap();
                        cache.write_at_if(blob(1), end, &[who; 7], |len| len == end).test_unwrap()
                    };
                    while add().is_none() {}
                }
            });
        }
    });
    let bytes = cache.read_at(&blob(1), 0, usize::MAX).test_unwrap();
    assert_eq!(bytes.len(), 3 * 400 * 7);
    assert!(bytes.chunks(7).all(|line| line == [line[0]; 7]));
}

/// A blob cut in the middle of a page, then extended: zeros after the cut.
#[test]
fn test_resize_leaves_no_old_bytes() {
    for keep in [1, BLOB_PAGE_SIZE - 1, BLOB_PAGE_SIZE, BLOB_PAGE_SIZE + 9] {
        let full = 2 * BLOB_PAGE_SIZE + 100;
        let mut entry = BlobEntry::new(alloc::vec![7u8; full], 0).test_unwrap();
        entry.resize(keep).test_unwrap();
        assert_eq!(entry.pages.len(), keep.div_ceil(BLOB_PAGE_SIZE));
        entry.resize(full).test_unwrap();
        let mut want = alloc::vec![7u8; keep];
        want.resize(full, 0);
        assert_eq!(entry.to_vec().test_unwrap(), want);
    }
}

#[test]
fn test_cache_is_smaller_on_a_small_machine() {
    let c = BlobCache::new_const();
    c.limit_to_memory(1 << 40);
    assert_eq!(c.max_bytes(), BLOB_CACHE_MAX_BYTES);
    c.limit_to_memory(4 * 10_000);
    assert_eq!(c.max_bytes(), 10_000);
    c.insert(blob(1), alloc::vec![1u8; 8_000]).test_unwrap();
    // A write that does not fit is refused, and the blob is as before.
    assert_eq!(c.write_at(blob(1), 8_000, &[2u8; 4_000]), Err(ExofsError::NoSpace));
    assert_eq!(c.len(&blob(1)), Some(8_000));
    assert_eq!(c.insert(blob(2), alloc::vec![1u8; 10_001]), Err(ExofsError::NoSpace));
}

/// Too large for one buffer is an error, not a missing blob: `content` would start again
/// for ever.
#[test]
fn test_blob_too_large_for_one_buffer_is_not_absent() {
    let c = BlobCache::new_const();
    c.insert(blob(1), Vec::new()).test_unwrap();
    c.resize(blob(1), MAX_CONTIGUOUS_BYTES + 1).test_unwrap();
    assert_eq!(c.get_checked(&blob(1)), Err(ExofsError::NoMemory));
    assert_eq!(c.get_checked(&blob(2)), Ok(None));
}

#[test]
fn test_page_payload_keeps_arc_allocation_within_4k() {
    assert_eq!(BLOB_PAGE_SIZE + ARC_HEADER_BYTES, BLOB_ALLOC_PAGE_BYTES);
}

#[test]
fn test_miss_increments_counter() {
    let c = BlobCache::new_const();
    assert!(c.get(&blob(42)).is_none());
    assert_eq!(c.misses(), 1);
}

#[test]
fn test_hit_increments_counter() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 32]).test_unwrap();
    c.get(&blob(1));
    assert_eq!(c.hits(), 1);
}

#[test]
fn test_get_reuses_arc_snapshot() {
    let c = BlobCache::new_const();
    c.insert(blob(11), b"snapshot".to_vec()).test_unwrap();
    let first = c.get(&blob(11)).test_unwrap();
    let second = c.get(&blob(11)).test_unwrap();
    assert!(Arc::ptr_eq(&first, &second));
}

#[test]
fn test_write_at_invalidates_arc_snapshot() {
    let c = BlobCache::new_const();
    c.insert(blob(12), b"abcdef".to_vec()).test_unwrap();
    let before = c.get(&blob(12)).test_unwrap();
    c.write_at(blob(12), 2, b"XY").test_unwrap();
    let after = c.get(&blob(12)).test_unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(&after[..], b"abXYef");
}

#[test]
fn test_invalidate_removes_entry() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 32]).test_unwrap();
    c.invalidate(&blob(1));
    assert!(c.get(&blob(1)).is_none());
}

#[test]
fn test_mark_dirty_and_clean() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 32]).test_unwrap();
    c.mark_dirty(&blob(1)).test_unwrap();
    assert_eq!(c.dirty_ids().len(), 1);
    assert!(c.is_dirty(&blob(1)));
    c.mark_clean(&blob(1)).test_unwrap();
    assert_eq!(c.dirty_ids().len(), 0);
    assert!(!c.is_dirty(&blob(1)));
}

#[test]
fn test_evict_n_skips_dirty_entries() {
    let c = BlobCache::new_const();
    c.insert(blob(21), alloc::vec![0u8; 64]).test_unwrap();
    c.mark_dirty(&blob(21)).test_unwrap();
    assert_eq!(c.evict_n(1), 0);
    assert!(c.contains(&blob(21)));
}

#[test]
fn test_mark_dirty_absent_returns_err() {
    let c = BlobCache::new_const();
    assert!(c.mark_dirty(&blob(99)).is_err());
}

#[test]
fn test_used_bytes_tracks_insertions() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 128]).test_unwrap();
    assert_eq!(c.used_bytes(), 128);
}

#[test]
fn test_used_bytes_decreases_on_invalidate() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 128]).test_unwrap();
    c.invalidate(&blob(1));
    assert_eq!(c.used_bytes(), 0);
}

#[test]
fn test_contains() {
    let c = BlobCache::new_const();
    assert!(!c.contains(&blob(5)));
    c.insert(blob(5), alloc::vec![0u8; 8]).test_unwrap();
    assert!(c.contains(&blob(5)));
}

#[test]
fn test_len_does_not_clone_blob() {
    let c = BlobCache::new_const();
    c.insert(blob(6), alloc::vec![0u8; 128]).test_unwrap();
    assert_eq!(c.len(&blob(6)), Some(128));
    assert_eq!(c.hits(), 0);
}

#[test]
fn test_read_at_returns_only_requested_range() {
    let c = BlobCache::new_const();
    c.insert(blob(7), b"abcdef".to_vec()).test_unwrap();
    let out = c.read_at(&blob(7), 2, 3).test_unwrap();
    assert_eq!(&out[..], b"cde");
}

#[test]
fn test_write_at_updates_existing_blob_in_place() {
    let c = BlobCache::new_const();
    c.insert(blob(8), b"abcdef".to_vec()).test_unwrap();
    c.write_at(blob(8), 2, b"XY").test_unwrap();
    let out = c.get(&blob(8)).test_unwrap();
    assert_eq!(&out[..], b"abXYef");
    assert_eq!(c.used_bytes(), 6);
}

#[test]
fn test_write_at_extends_sparse_blob() {
    let c = BlobCache::new_const();
    c.insert(blob(9), Vec::new()).test_unwrap();
    c.write_at(blob(9), 4, b"xy").test_unwrap();
    let out = c.get(&blob(9)).test_unwrap();
    assert_eq!(&out[..], b"\0\0\0\0xy");
    assert_eq!(c.used_bytes(), 6);
}

#[test]
fn test_write_at_never_creates_a_partial_blob() {
    let c = BlobCache::new_const();
    assert_eq!(c.write_at(blob(9), 4, b"xy"), Err(ExofsError::BlobNotFound));
    assert!(!c.contains(&blob(9)));
}

#[test]
fn test_insert_if_absent_keeps_newer_content() {
    let c = BlobCache::new_const();
    // Out of date when it arrives: refused.
    assert_eq!(c.insert_if_absent(blob(1), b"old".to_vec(), false, || false), Ok(false));
    assert!(!c.contains(&blob(1)));
    assert_eq!(c.insert_if_absent(blob(1), b"disk".to_vec(), false, || true), Ok(true));
    assert!(!c.is_dirty(&blob(1)));
    c.write_at(blob(1), 0, b"D").test_unwrap();
    // Already there: the changed content and its mark stay.
    assert_eq!(c.insert_if_absent(blob(1), b"disk".to_vec(), false, || true), Ok(true));
    assert_eq!(&c.get(&blob(1)).test_unwrap()[..], b"Disk");
    assert!(c.is_dirty(&blob(1)));
}

#[test]
fn test_mark_clean_if_only_for_the_saved_version() {
    let c = BlobCache::new_const();
    c.insert_dirty(blob(1), b"one".to_vec()).test_unwrap();
    let saved = c.snapshot(&blob(1)).test_unwrap().test_unwrap();
    c.write_at(blob(1), 0, b"O").test_unwrap();
    assert!(!c.mark_clean_if(&blob(1), saved.version()));
    assert!(c.is_dirty(&blob(1)));
    // The frozen content did not follow the change.
    assert_eq!(saved.to_vec().test_unwrap(), b"one");
    let saved = c.snapshot(&blob(1)).test_unwrap().test_unwrap();
    assert!(c.mark_clean_if(&blob(1), saved.version()));
    assert!(!c.is_dirty(&blob(1)) && !c.has_dirty());
}

#[test]
fn test_snapshot_dirty_takes_what_must_be_saved_only() {
    let c = BlobCache::new_const();
    let mut pipe = [0u8; 32];
    pipe[..4].copy_from_slice(&[0xF1, b'E', b'X', b'O']);
    assert!(BlobId(pipe).is_volatile());
    c.insert(blob(1), b"clean".to_vec()).test_unwrap();
    c.insert_dirty(blob(2), alloc::vec![7u8; 9000]).test_unwrap();
    c.insert_dirty(BlobId(pipe), b"in a pipe".to_vec()).test_unwrap();
    let (blobs, seen) = c.snapshot_dirty(|ids| Ok(ids.to_vec())).test_unwrap();
    assert_eq!(seen, [blob(2)]);
    assert_eq!(blobs.len(), 1);
    c.resize(blob(2), 1).test_unwrap();
    // Any part can be read, and what is past the end is zero.
    let mut part = [1u8; 6000];
    blobs[0].read_into(4096, &mut part);
    assert!(part[..9000 - 4096].iter().all(|&b| b == 7));
    assert!(part[9000 - 4096..].iter().all(|&b| b == 0));
    // An open pipe is never thrown away to make room.
    c.evict_n(3);
    assert!(c.contains(&BlobId(pipe)) && c.contains(&blob(2)) && !c.contains(&blob(1)));
}

#[test]
fn test_room_is_made_behind_entries_that_must_stay() {
    // The oldest entries are pipes and unsaved files: the cache must look further.
    let mut c = BlobCache::new_const();
    c.max_bytes = AtomicU64::new(1000);
    for i in 0..6u8 {
        let mut pipe = [0u8; 32];
        pipe[..5].copy_from_slice(&[0xF1, b'E', b'X', b'O', i]);
        c.insert(BlobId(pipe), alloc::vec![1u8; 10]).test_unwrap();
        c.insert_dirty(blob(i + 1), alloc::vec![2u8; 10]).test_unwrap();
    }
    for i in 0..88u8 {
        c.insert(blob(100 + i), alloc::vec![3u8; 10]).test_unwrap();
    }
    assert_eq!(c.used_bytes(), 1000);
    // Needs every one of the 88 saved entries.
    c.insert(blob(50), alloc::vec![4u8; 880]).test_unwrap();
    assert_eq!(c.n_entries(), 13);
    // Now nothing can leave except the last one.
    c.mark_dirty(&blob(50)).test_unwrap();
    assert_eq!(c.insert(blob(51), alloc::vec![5u8; 1]), Err(ExofsError::NoSpace));
    assert_eq!(c.used_bytes(), 1000);
}

#[test]
fn test_zero_writes_remain_sparse() {
    let c = BlobCache::new_const();
    let id = blob(13);
    let zeros = alloc::vec![0u8; 1024 * 1024];
    c.insert(id, Vec::new()).test_unwrap();

    let mut idx = 0usize;
    while idx < 8 {
        c.write_at(id, idx * 1024 * 1024, &zeros).test_unwrap();
        idx = idx.wrapping_add(1);
    }

    assert_eq!(c.len(&id), Some(8 * 1024 * 1024));
    let inner = c.inner.lock();
    let entry = inner.map.get(&id).unwrap();
    assert!(entry.pages.iter().all(|page| page.is_none()));
}

#[test]
fn test_resize_grow_remains_sparse() {
    let c = BlobCache::new_const();
    let id = blob(14);
    c.insert(id, Vec::new()).test_unwrap();
    c.resize(id, 128 * 1024 * 1024).test_unwrap();

    assert_eq!(c.len(&id), Some(128 * 1024 * 1024));
    let inner = c.inner.lock();
    let entry = inner.map.get(&id).unwrap();
    assert!(entry.pages.iter().all(|page| page.is_none()));
}

#[test]
fn test_write_at_handles_16_mib_without_contiguous_blob() {
    let c = BlobCache::new_const();
    let id = blob(10);
    let block = alloc::vec![0x5Au8; 1024 * 1024];
    c.insert(id, Vec::new()).test_unwrap();

    let mut idx = 0usize;
    while idx < 16 {
        c.write_at(id, idx * 1024 * 1024, &block).test_unwrap();
        idx += 1;
    }

    assert_eq!(c.len(&id), Some(16 * 1024 * 1024));
    let tail = c.read_at(&id, 15 * 1024 * 1024, 1024).test_unwrap();
    assert_eq!(tail.len(), 1024);
    assert!(tail.iter().all(|byte| *byte == 0x5A));
}

#[test]
fn test_flush_all_clean_succeeds() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
    c.flush_all().test_unwrap();
    assert_eq!(c.n_entries(), 0);
}

#[test]
fn test_flush_all_dirty_returns_err() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
    c.mark_dirty(&blob(1)).test_unwrap();
    assert!(c.flush_all().is_err());
    assert_eq!(c.n_entries(), 1);
}

#[test]
fn test_flush_all_force_clears_dirty() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
    c.mark_dirty(&blob(1)).test_unwrap();
    c.flush_all_force();
    assert_eq!(c.n_entries(), 0);
}

#[test]
fn test_hit_ratio_pct() {
    let c = BlobCache::new_const();
    c.insert(blob(1), alloc::vec![0u8; 16]).test_unwrap();
    c.get(&blob(1));
    c.get(&blob(1));
    c.get(&blob(2));
    assert_eq!(c.hit_ratio_pct(), 66);
}

// ── Folders ───────────────────────────────────────────────────────────────────

fn folder(cache: &BlobCache, names: usize) -> BlobId {
    use crate::fs::exofs::path::path_index::PathIndex;
    let id = BlobId([0x77; 32]);
    cache.insert(id, PathIndex::new(ObjectId([0; 32])).serialize().unwrap()).unwrap();
    for i in 0..names {
        give(cache, id, i, 1);
    }
    id
}

fn name(i: usize) -> Vec<u8> {
    alloc::format!("a name of some length, number {i}").into_bytes()
}

fn give(cache: &BlobCache, id: BlobId, i: usize, kind: u8) {
    cache.change_names(id, &[NameChange::Give(&name(i), ObjectId([i as u8; 32]), kind)]).unwrap();
}

/// What a save has frozen is what it writes, whatever is changed in place meanwhile.
#[test]
fn a_frozen_folder_does_not_change() {
    let cache = BlobCache::new_const();
    let id = folder(&cache, 300);
    let frozen = cache.snapshot(&id).unwrap().unwrap();
    let before = frozen.to_vec().unwrap();
    for i in 0..300 {
        match i % 3 {
            0 => cache.change_names(id, &[NameChange::Take(&name(i))]).unwrap(),
            1 => give(&cache, id, i, 2),
            _ => give(&cache, id, i + 1000, 1),
        }
    }
    assert!(frozen.to_vec().unwrap() == before);
    assert_eq!(cache.count_names(&id), Ok(300));
}

/// The names that are gone stay in the memory for a while, and never go to the disk.
#[test]
fn a_save_writes_only_the_names_that_are_there() {
    use crate::fs::exofs::path::path_index::{for_each_raw_name, PathIndex, REMOVED};
    let cache = BlobCache::new_const();
    let id = folder(&cache, 200);
    for i in (0..200).step_by(4) {
        cache.change_names(id, &[NameChange::Take(&name(i))]).unwrap();
    }
    let in_memory = cache.get(&id).unwrap();
    let mut seen = 0;
    for_each_raw_name(&in_memory, |_, _, _| seen += 1).unwrap();
    assert_eq!(seen, 150);
    let (saved, ()) = cache.snapshot_dirty(|_| Ok(())).unwrap();
    let saved = saved[0].to_vec().unwrap();
    assert!(saved.len() < in_memory.len());
    let index = PathIndex::from_bytes(&saved).unwrap();
    assert_eq!(index.entries().filter(|entry| entry.2 != REMOVED).count(), 150);
    assert_eq!(saved.len(), index.serialize().unwrap().len());
    // The save is the one of this version: the folder has nothing more to save.
    let version = cache.snapshot(&id).unwrap().unwrap().version();
    assert!(cache.mark_clean_if(&id, version));
    assert!(!cache.has_dirty());
}

/// Two changes in one step: both, or none.
#[test]
fn half_a_change_of_names_is_never_done() {
    let cache = BlobCache::new_const();
    let id = folder(&cache, 3);
    let object = ObjectId([9; 32]);
    let both = |taken: &[u8], given: &[u8]| cache.change_names(id, &[NameChange::Take(taken), NameChange::Give(given, object, 1)]);
    let version = || cache.snapshot(&id).unwrap().unwrap().version();
    let before = version();
    assert_eq!(both(b"nobody", b"new"), Err(ExofsError::ObjectNotFound));
    assert_eq!(both(&name(0), b"with/slash"), Err(ExofsError::InvalidPathComponent));
    assert_eq!(both(&name(0), &[b'x'; 256]), Err(ExofsError::PathTooLong));
    assert_eq!((version(), cache.count_names(&id)), (before, Ok(3)));
    assert_eq!(cache.find_name(&id, &name(0)), Ok(Some((ObjectId([0; 32]), 1))));
    // Onto a name that is there: the former one is replaced.
    assert_eq!(both(&name(0), &name(1)), Ok(()));
    assert_eq!((cache.count_names(&id), cache.find_name(&id, &name(1))), (Ok(2), Ok(Some((object, 1)))));
}

/// A temporary file made and removed for ever does not make its folder grow.
#[test]
fn a_folder_does_not_keep_the_room_of_what_is_gone() {
    let cache = BlobCache::new_const();
    let id = folder(&cache, 100);
    let size = cache.len(&id).unwrap();
    for i in 0..5000 {
        give(&cache, id, 1000 + i, 1);
        cache.change_names(id, &[NameChange::Take(&name(1000 + i))]).unwrap();
        assert!(cache.len(&id).unwrap() < size * 3 + 3 * 4096, "{i}");
    }
    assert_eq!(cache.count_names(&id), Ok(100));
    assert_eq!(cache.used_bytes(), cache.len(&id).unwrap() as u64);
}

/// The content of a file, or a damaged list, never becomes a folder nor stops the kernel.
#[test]
fn what_is_not_a_list_is_not_a_folder() {
    let cache = BlobCache::new_const();
    let good = cache.get(&folder(&cache, 40)).unwrap().to_vec();
    let id = BlobId([0x78; 32]);
    let mut random = 7u32;
    for turn in 0..3000 {
        let mut bytes = good.clone();
        random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        if turn % 10 == 0 {
            bytes.truncate(random as usize >> 8 & 0x7FF);
        } else {
            let at = random as usize >> 8 & 0x7FF;
            bytes[at] = random as u8;
        }
        cache.insert(id, bytes).unwrap();
        let _ = cache.find_name(&id, &name(3));
        let _ = cache.list_names(&id, 0, |_, _, _, _| true);
        let _ = cache.change_names(id, &[NameChange::Take(&name(4)), NameChange::Give(b"new", ObjectId([1; 32]), 1)]);
        let _ = cache.count_names(&id);
    }
    cache.insert(id, b"hello".to_vec()).unwrap();
    assert_eq!(cache.find_name(&id, b"hello"), Err(ExofsError::InvalidMagic));
    assert_eq!(cache.find_name(&BlobId([1; 32]), b"hello"), Err(ExofsError::BlobNotFound));
}
