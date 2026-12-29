//! The cache against a model: whatever leaves the memory, is saved or not, nobody sees another content than the last one.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::cache::BlobCache;
use super::entry::{contiguous_buffer, BlobEntry, Frozen, IN_PLACE, MAX_CONTIGUOUS_BYTES};
use super::folder::NameChange;
use super::pieces::BlobPieces;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::store::{Page, BLOCK};

fn blob(number: u8) -> BlobId {
    BlobId([number; 32])
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % limit
    }
}

/// What a store does for the cache, in the memory of the test.
#[derive(Default)]
struct Disk {
    contents: BTreeMap<BlobId, Vec<u8>>,
    reads: usize,
}

impl Disk {
    /// Only what the cache tells: the rest of a content is what the disk had, or zeros.
    fn save(&mut self, frozen: &Frozen) {
        let content = self.contents.entry(frozen.id()).or_default();
        content.resize(content.len().next_multiple_of(BLOCK), 0);
        content.truncate(frozen.kept as usize * BLOCK);
        content.resize(frozen.len.next_multiple_of(BLOCK), 0);
        for (index, page) in &frozen.pages {
            let at = *index as usize * BLOCK;
            content[at..at + BLOCK].copy_from_slice(page.as_ref().map_or(&[0; BLOCK], |page| &page[..]));
        }
        content.truncate(frozen.len);
    }

    fn page(&self, id: &BlobId, index: u64) -> Option<Page> {
        let bytes = self.contents[id].chunks(BLOCK).nth(index as usize).unwrap();
        bytes.iter().any(|&byte| byte != 0).then(|| Page::with(None, 0, bytes).unwrap())
    }

    /// `blob_load`, without the rest of the kernel.
    fn with<T>(&mut self, cache: &BlobCache, id: &BlobId, parts: &[(usize, usize)], mut act: impl FnMut() -> ExofsResult<T>) -> ExofsResult<T> {
        loop {
            match act() {
                Err(ExofsError::BlobNotFound) if self.contents.contains_key(id) => assert_eq!(cache.know(*id, self.contents[id].len(), || true), Ok(true)),
                Err(ExofsError::PagesAbsent) => {
                    for &(offset, count) in parts {
                        while let Some((first, count)) = cache.absent(id, offset, count) {
                            let pages = (first..first + count).map(|index| self.page(id, index)).collect();
                            self.reads += count as usize;
                            cache.give_pages(id, first, pages, || true)?;
                        }
                    }
                }
                result => return result,
            }
        }
    }
}

#[test]
fn nobody_sees_another_content_than_the_last_one() {
    const LARGEST: usize = 70 * BLOCK;
    let mut reads = 0;
    for seed in 1..=12u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let cache = BlobCache::new_const();
        cache.limit_to_memory(4 * 250 * BLOCK as u64);
        let mut disk = Disk::default();
        let mut model: BTreeMap<BlobId, Vec<u8>> = BTreeMap::new();
        for step in 0..1500 {
            let id = blob(1 + random.below(9) as u8);
            let Some(content) = model.get_mut(&id) else {
                let bytes: Vec<u8> = (0..random.below(LARGEST)).map(|i| if i / BLOCK % 3 == 1 { 0 } else { (i * 7 + step) as u8 }).collect();
                // Its number may be the one of a content that the disk still has.
                if cache.insert_dirty(id, bytes.clone()).is_ok() {
                    model.insert(id, bytes);
                }
                continue;
            };
            let at = random.below(LARGEST);
            match random.below(16) {
                0..=5 => {
                    let most = if random.below(3) == 0 { 6 * IN_PLACE } else { 2 * BLOCK };
                    let size = 1 + random.below(most);
                    let bytes: Vec<u8> = (0..size).map(|i| if step % 5 == 0 { 0 } else { (i + step) as u8 }).collect();
                    let ends = [(at, 1), (at + size, 1)];
                    match disk.with(&cache, &id, &ends, || cache.write_at(id, at, &bytes)) {
                        Ok(written) => {
                            assert_eq!(written, size);
                            content.resize(content.len().max(at + size), 0);
                            content[at..at + size].copy_from_slice(&bytes);
                        }
                        // Too much of it waits for a save.
                        Err(error) => assert_eq!(error, ExofsError::NoSpace),
                    }
                }
                6 | 7 => {
                    disk.with(&cache, &id, &[(at, 1)], || cache.resize(id, at)).unwrap();
                    content.resize(at, 0);
                }
                8..=11 => {
                    let count = 1 + random.below(BlobPieces::SIZE);
                    let read = disk.with(&cache, &id, &[(at, count)], || {
                        let mut out = Vec::new();
                        cache.pieces(&id, at, count)?.each(|place, bytes| {
                            assert_eq!(place, out.len());
                            out.extend_from_slice(bytes);
                            true
                        });
                        assert_eq!(cache.read_at(&id, at, count).as_ref(), Ok(&out));
                        Ok(out)
                    });
                    match read {
                        Ok(read) => assert!(read == content.get(at..content.len().min(at + count)).unwrap_or_default(), "seed {seed}, step {step}"),
                        Err(error) => assert_eq!(error, ExofsError::NoSpace),
                    }
                }
                12 => {
                    // Removed: the disk keeps it until a save takes it away, or for ever if there is none.
                    cache.invalidate(&id);
                    model.remove(&id);
                    if random.below(2) == 0 {
                        disk.contents.remove(&id);
                    }
                }
                13 => cache.forget_what_is_saved(),
                _ => {
                    let (saved, ()) = cache.freeze_dirty(|| Ok(())).unwrap();
                    let at_once = model.clone();
                    // Somebody goes on writing while the disk works.
                    let other = blob(1 + random.below(9) as u8);
                    if let Some(content) = model.get_mut(&other) {
                        let at = random.below(LARGEST);
                        if disk.with(&cache, &other, &[(at, 1), (at + 9, 1)], || cache.write_at(other, at, &[0xEE; 9])).is_ok() {
                            content.resize(content.len().max(at + 9), 0);
                            content[at..at + 9].fill(0xEE);
                        }
                        if random.below(3) == 0 {
                            disk.with(&cache, &other, &[(at / 2, 1)], || cache.resize(other, at / 2)).unwrap();
                            content.resize(at / 2, 0);
                        }
                    }
                    // The disk may refuse all of it.
                    if random.below(4) != 0 {
                        for frozen in &saved {
                            disk.save(frozen);
                            assert!(disk.contents[&frozen.id()] == at_once[&frozen.id()], "seed {seed}, step {step}: another content is saved");
                            cache.is_saved(frozen);
                        }
                    }
                }
            }
            assert!(cache.used_bytes() <= cache.max_bytes());
            assert_eq!(cache.has_dirty(), !cache.dirty_ids().is_empty());
        }
        let (saved, ()) = cache.freeze_dirty(|| Ok(())).unwrap();
        for frozen in &saved {
            disk.save(frozen);
            cache.is_saved(frozen);
        }
        assert!(!cache.has_dirty() && cache.unsaved().blocks == 0);
        cache.forget_what_is_saved();
        assert_eq!(cache.used_bytes(), 0, "all of it is on the disk");
        for (id, content) in &model {
            assert!(disk.contents[id] == *content, "seed {seed}: {id:?}");
        }
        reads += disk.reads;
    }
    assert!(reads > 1000, "{reads} pages were read from the disk");
}

/// Files much larger than the memory of the cache are read and changed with a few of their pages.
#[test]
fn a_file_larger_than_the_memory_is_used_piece_by_piece() {
    let cache = BlobCache::new_const();
    cache.limit_to_memory(4 * 64 * BLOCK as u64);
    let id = blob(1);
    let size = 1000 * BLOCK + 17;
    let content: Vec<u8> = (0..size).map(|i| (i / 5) as u8 | 1).collect();
    let mut disk = Disk::default();
    disk.contents.insert(id, content.clone());
    for at in (0..size).step_by(BLOCK) {
        let read = disk.with(&cache, &id, &[(at, 100)], || cache.read_at(&id, at, 100)).unwrap();
        assert!(read == content[at..size.min(at + 100)]);
        assert!(cache.used_bytes() <= cache.max_bytes());
    }
    // Each page once: what is read ahead is used before it leaves.
    assert_eq!(disk.reads, 1001);
    disk.with(&cache, &id, &[(500 * BLOCK + 3, 1), (500 * BLOCK + 8, 1)], || cache.write_at(id, 500 * BLOCK + 3, b"hello")).unwrap();
    let (saved, ()) = cache.freeze_dirty(|| Ok(())).unwrap();
    assert_eq!(saved[0].pages.len(), 1, "only the page that has changed is saved");
}

/// What nobody uses leaves first.
#[test]
fn a_page_in_use_stays_when_others_leave() {
    let cache = BlobCache::new_const();
    cache.limit_to_memory(4 * 100 * BLOCK as u64);
    let (used, other) = (blob(1), blob(2));
    let mut disk = Disk::default();
    disk.contents.insert(used, alloc::vec![1; 8 * BLOCK]);
    disk.contents.insert(other, alloc::vec![2; 2000 * BLOCK]);
    let read = |disk: &mut Disk, id: &BlobId, at: usize| drop(disk.with(&cache, id, &[(at, 1)], || cache.read_at(id, at, 1)).unwrap());
    (0..8).for_each(|page| read(&mut disk, &used, page * BLOCK));
    let mut again = 0;
    for page in 0..2000 {
        read(&mut disk, &other, page * BLOCK);
        let before = disk.reads;
        read(&mut disk, &used, page % 8 * BLOCK);
        again += disk.reads - before;
    }
    assert!(again < 200, "{again} reads of a file that is always in use");
}

#[test]
fn what_is_not_saved_never_leaves() {
    let cache = BlobCache::new_const();
    cache.limit_to_memory(4 * 50 * BLOCK as u64);
    cache.insert_dirty(blob(1), alloc::vec![1; 30 * BLOCK]).unwrap();
    // A pipe: it has no other place than the memory.
    let pipe = BlobId(core::array::from_fn(|i| if i < 4 { [9, b'E', b'X', b'O'][i] } else { 0 }));
    assert!(pipe.is_volatile());
    cache.insert(pipe, alloc::vec![7; 5 * BLOCK]).unwrap();
    for number in 2..40 {
        let _ = cache.insert_dirty(blob(number), alloc::vec![number; 3 * BLOCK]);
    }
    assert_eq!(cache.insert_dirty(blob(50), alloc::vec![5; 20 * BLOCK]), Err(ExofsError::NoSpace));
    cache.forget_what_is_saved();
    assert!(cache.get(&blob(1)).unwrap() == alloc::vec![1; 30 * BLOCK] && cache.get(&pipe).unwrap() == alloc::vec![7; 5 * BLOCK]);
    assert!(!cache.dirty_ids().contains(&pipe), "a pipe is never saved");
    // Once saved, they leave.
    let (saved, ()) = cache.freeze_dirty(|| Ok(())).unwrap();
    saved.iter().for_each(|frozen| cache.is_saved(frozen));
    assert_eq!(cache.insert_dirty(blob(50), alloc::vec![5; 20 * BLOCK]), Ok(()));
}

/// A page that was read from the disk never takes the place of a newer one.
#[test]
fn what_the_disk_gives_late_is_left_out() {
    let cache = BlobCache::new_const();
    let id = blob(1);
    assert_eq!(cache.know(id, 2 * BLOCK, || false), Ok(false));
    assert!(!cache.contains(&id));
    assert_eq!(cache.know(id, 2 * BLOCK, || true), Ok(true));
    assert_eq!(cache.get(&id), Err(ExofsError::PagesAbsent));
    cache.write_at(id, 0, &[5; BLOCK]).unwrap();
    let old = || (0..2).map(|_| Page::with(None, 0, &[1; BLOCK]).ok()).collect::<Vec<_>>();
    // It was saved elsewhere meanwhile: none of it is right any more.
    cache.give_pages(&id, 0, old(), || false).unwrap();
    assert_eq!(cache.get(&id), Err(ExofsError::PagesAbsent));
    cache.give_pages(&id, 0, old(), || true).unwrap();
    let content = cache.get(&id).unwrap();
    assert!(content[..BLOCK] == [5; BLOCK] && content[BLOCK..] == [1; BLOCK]);
    // Cut, then longer: the end is zeros, not what the disk has.
    cache.resize(id, BLOCK).unwrap();
    cache.resize(id, 2 * BLOCK).unwrap();
    cache.give_pages(&id, 0, old(), || true).unwrap();
    assert!(cache.get(&id).unwrap()[BLOCK..] == [0; BLOCK]);
    // Somebody else has removed it.
    cache.invalidate(&id);
    assert_eq!(cache.give_pages(&id, 0, old(), || true), Ok(()));
    assert!(!cache.contains(&id));
}

#[test]
fn test_contiguous_buffer_has_the_limit_of_the_kernel() {
    assert!(contiguous_buffer::<u8>(MAX_CONTIGUOUS_BYTES).is_ok());
    assert!(matches!(contiguous_buffer::<u8>(MAX_CONTIGUOUS_BYTES + 1), Err(ExofsError::NoMemory)));
    // Larger than one allocation: it has to be read piece by piece.
    let cache = BlobCache::new_const();
    let id = blob(1);
    cache.insert(id, alloc::vec::Vec::new()).unwrap();
    cache.resize(id, 2 * MAX_CONTIGUOUS_BYTES).unwrap();
    assert_eq!(cache.get(&id), Err(ExofsError::NoMemory));
    assert_eq!(cache.read_at(&id, MAX_CONTIGUOUS_BYTES, 100), Ok(alloc::vec![0; 100]));
}

/// Zeros take no room, whether they are written or added.
#[test]
fn zeros_take_no_room() {
    let cache = BlobCache::new_const();
    let id = blob(1);
    cache.insert(id, Vec::new()).unwrap();
    let empty = cache.used_bytes();
    cache.resize(id, 1 << 40).unwrap();
    cache.write_at(id, 1 << 30, &[0; 64 << 10]).unwrap();
    assert_eq!(cache.len(&id), Some(1 << 40));
    assert!(cache.used_bytes() - empty <= 17 * BLOCK as u64);
    assert_eq!(cache.read_at(&id, (1 << 40) - 10, 100), Ok(alloc::vec![0; 10]));
    assert!(BlobEntry::new(&[0; 5 * BLOCK], true).unwrap().all_pages().all(|(_, page)| page.is_none()));
}

/// What a reader holds is not changed under its eyes.
#[test]
fn a_reader_keeps_what_it_has_asked_for() {
    let cache = BlobCache::new_const();
    let id = blob(1);
    cache.insert_dirty(id, alloc::vec![1; 3 * BLOCK]).unwrap();
    let pieces = cache.pieces(&id, 100, 2 * BLOCK).unwrap();
    cache.write_at(id, 0, &[2; 5000]).unwrap();
    cache.write_at(id, 0, &alloc::vec![3; 3 * BLOCK]).unwrap();
    cache.resize(id, 10).unwrap();
    assert!(pieces.each(|_, bytes| bytes.iter().all(|&byte| byte == 1)));
    assert_eq!(cache.get(&id), Ok(alloc::vec![3; 10]));
}

#[test]
fn writers_together_lose_nothing() {
    use alloc::sync::Arc;
    let cache = Arc::new(BlobCache::new_const());
    let id = blob(1);
    cache.insert_dirty(id, Vec::new()).unwrap();
    // Large writes, whose bytes are copied without the lock, among small ones.
    const PART: usize = 3 * IN_PLACE + 100;
    let writers: Vec<_> = (0..4usize).map(|n| {
        let cache = cache.clone();
        std::thread::spawn(move || for turn in 0..40u8 {
            cache.write_at(id, n * PART, &alloc::vec![turn; PART]).unwrap();
            cache.write_at(id, n * PART + turn as usize, &[n as u8 + 100]).unwrap();
        })
    }).collect();
    writers.into_iter().for_each(|writer| writer.join().unwrap());
    let content = cache.get(&id).unwrap();
    for (n, part) in content.chunks(PART).enumerate() {
        assert!((0..PART).all(|i| part[i] == if i == 39 { n as u8 + 100 } else { 39 }), "writer {n}");
    }
}

/// Two programs that add to the same file at once: the second one finds the other end.
#[test]
fn what_is_added_at_the_end_is_never_covered() {
    use alloc::sync::Arc;
    let cache = Arc::new(BlobCache::new_const());
    let id = blob(1);
    cache.insert_dirty(id, Vec::new()).unwrap();
    let writers: Vec<_> = (0..4u8).map(|n| {
        let cache = cache.clone();
        std::thread::spawn(move || for turn in 0..200usize {
            let line = alloc::vec![n + 1; 10 + turn % 5 * 6000];
            loop {
                let end = cache.len(&id).unwrap();
                if cache.write_at_if(id, end, &line, |len| len == end).unwrap().is_some() {
                    break;
                }
            }
        })
    }).collect();
    writers.into_iter().for_each(|writer| writer.join().unwrap());
    let content = cache.get(&id).unwrap();
    let whole: usize = (0..200).map(|turn| 10 + turn % 5 * 6000).sum();
    assert_eq!(content.len(), 4 * whole);
    for n in 1..=4u8 {
        assert_eq!(content.iter().filter(|&&byte| byte == n).count(), whole);
    }
}

#[test]
fn a_write_never_creates_a_content() {
    let cache = BlobCache::new_const();
    assert_eq!(cache.write_at(blob(1), 5, b"hello"), Err(ExofsError::BlobNotFound));
    assert_eq!(cache.write_at(blob(1), 5, &[1; 2 * IN_PLACE]), Err(ExofsError::BlobNotFound));
    assert_eq!((cache.resize(blob(1), 5), cache.get(&blob(1))), (Err(ExofsError::BlobNotFound), Err(ExofsError::BlobNotFound)));
    assert!(!cache.contains(&blob(1)));
}

#[test]
fn a_newer_content_is_not_replaced() {
    let cache = BlobCache::new_const();
    assert_eq!(cache.insert_if_absent(blob(1), b"old".to_vec(), false, || false), Ok(false));
    assert!(!cache.contains(&blob(1)));
    cache.insert_dirty(blob(1), b"new".to_vec()).unwrap();
    assert_eq!(cache.insert_if_absent(blob(1), b"old".to_vec(), false, || true), Ok(true));
    assert_eq!(cache.know(blob(1), 100, || true), Ok(true));
    assert_eq!(cache.get(&blob(1)), Ok(b"new".to_vec()));
}

// ── Folders ───────────────────────────────────────────────────────────────────

fn folder(cache: &BlobCache, names: usize) -> BlobId {
    use crate::fs::exofs::path::path_index::PathIndex;
    let id = BlobId([0x77; 32]);
    cache.insert_dirty(id, PathIndex::new(ObjectId([0; 32])).serialize().unwrap()).unwrap();
    for i in 0..names {
        give(cache, id, i, 1);
    }
    id
}

fn name(i: usize) -> Vec<u8> {
    alloc::format!("a name of some length, number {i}").into_bytes()
}

/// As that of a pipe: nobody counts its names in the records of files.
fn object(i: usize) -> ObjectId {
    let mut id = [0; 32];
    id[..4].copy_from_slice(&[0, b'E', b'X', b'O']);
    id[4..12].copy_from_slice(&(i as u64 + 1).to_le_bytes());
    ObjectId(id)
}

fn give(cache: &BlobCache, id: BlobId, i: usize, kind: u8) {
    cache.change_names(&[(id, &[NameChange::Give(&name(i), object(i), kind)])]).unwrap();
}

/// What a save has frozen is what it writes, whatever is changed in place meanwhile.
#[test]
fn a_frozen_folder_does_not_change() {
    let cache = BlobCache::new_const();
    let id = folder(&cache, 300);
    let before = cache.get(&id).unwrap();
    let (frozen, ()) = cache.freeze_dirty(|| Ok(())).unwrap();
    for i in 0..300 {
        match i % 3 {
            0 => cache.change_names(&[(id, &[NameChange::Take(&name(i))])]).unwrap(),
            1 => give(&cache, id, i, 2),
            _ => give(&cache, id, i + 1000, 1),
        }
    }
    let mut disk = Disk::default();
    disk.save(&frozen[0]);
    assert!(disk.contents[&id] == before);
    assert_eq!(cache.count_names(&id), Ok(300));
    cache.is_saved(&frozen[0]);
    assert!(cache.is_dirty(&id), "what has changed since is not saved");
}

/// A name more in a large folder does not write its whole list.
#[test]
fn a_save_writes_the_pages_that_have_changed() {
    use crate::fs::exofs::path::path_index::{PathIndex, REMOVED};
    let cache = BlobCache::new_const();
    let id = folder(&cache, 5000);
    let mut disk = Disk::default();
    let mut save = |cache: &BlobCache| {
        let (frozen, ()) = cache.freeze_dirty(|| Ok(())).unwrap();
        disk.save(&frozen[0]);
        cache.is_saved(&frozen[0]);
        (frozen[0].pages.len(), disk.contents[&id].clone())
    };
    assert!(save(&cache).0 > 90);
    give(&cache, id, 6000, 1);
    cache.change_names(&[(id, &[NameChange::Take(&name(2500))])]).unwrap();
    let (pages, saved) = save(&cache);
    assert!(pages <= 4, "{pages} pages");
    let index = PathIndex::from_bytes(&saved).unwrap();
    assert_eq!(index.entries().filter(|entry| entry.2 != REMOVED).count(), 5000);
    assert!(index.lookup(&name(2500)).is_none() && index.lookup(&name(6000)).is_some());
    assert!(!cache.has_dirty());
}

/// A name that goes from a folder to another one is in one of them, never in both nor nowhere.
#[test]
fn a_name_moves_between_two_folders_in_one_step() {
    let cache = BlobCache::new_const();
    let from = folder(&cache, 5);
    let to = BlobId([0x79; 32]);
    let list = cache.get(&from).unwrap();
    cache.insert_dirty(to, list).unwrap();
    let move_name = |old: &[u8], new: &[u8]| cache.change_names(&[(from, &[NameChange::Take(old)]), (to, &[NameChange::Give(new, object(0), 1)])]);
    assert_eq!(move_name(b"nobody", b"new"), Err(ExofsError::ObjectNotFound));
    assert_eq!(move_name(&name(0), b"with/slash"), Err(ExofsError::InvalidPathComponent));
    assert_eq!((cache.count_names(&from), cache.count_names(&to)), (Ok(5), Ok(5)));
    assert_eq!(cache.change_names(&[(from, &[NameChange::Take(&name(0))]), (BlobId([1; 32]), &[NameChange::Give(b"new", object(0), 1)])]), Err(ExofsError::BlobNotFound));
    assert_eq!(cache.count_names(&from), Ok(5));
    assert_eq!(move_name(&name(0), b"new"), Ok(()));
    assert_eq!((cache.count_names(&from), cache.count_names(&to)), (Ok(4), Ok(6)));
    assert_eq!((cache.find_name(&from, &name(0)), cache.find_name(&to, b"new")), (Ok(None), Ok(Some((object(0), 1)))));
}

/// Two changes in one step: both, or none.
#[test]
fn half_a_change_of_names_is_never_done() {
    let cache = BlobCache::new_const();
    let id = folder(&cache, 3);
    let other = object(9);
    let both = |taken: &[u8], given: &[u8]| cache.change_names(&[(id, &[NameChange::Take(taken), NameChange::Give(given, other, 1)])]);
    let before = cache.get(&id);
    assert_eq!(both(b"nobody", b"new"), Err(ExofsError::ObjectNotFound));
    assert_eq!(both(&name(0), b"with/slash"), Err(ExofsError::InvalidPathComponent));
    assert_eq!(both(&name(0), &[b'x'; 256]), Err(ExofsError::PathTooLong));
    assert_eq!((cache.get(&id), cache.count_names(&id)), (before, Ok(3)));
    assert_eq!(cache.find_name(&id, &name(0)), Ok(Some((object(0), 1))));
    // Onto a name that is there: the former one is replaced.
    assert_eq!(both(&name(0), &name(1)), Ok(()));
    assert_eq!((cache.count_names(&id), cache.find_name(&id, &name(1))), (Ok(2), Ok(Some((other, 1)))));
}

/// A fault of the kernel at any step of a rename, onto a name that is there: nothing of it is done, and it can be done again.
#[test]
fn a_change_of_names_that_is_cut_is_taken_back() {
    use crate::fs::exofs::syscall::attributes;
    use super::undo::STEPS_LEFT;
    let file = |i: u8, cut: u32| ObjectId([i; 28].iter().copied().chain(cut.to_le_bytes()).collect::<Vec<_>>().try_into().unwrap());
    let mut cut = 0;
    loop {
        let cache = BlobCache::new_const();
        // The names are over the end of a page.
        let (from, to, onto) = (folder(&cache, 58), BlobId([0x79; 32]), name(3));
        let (moved, gone, more) = (file(0x51, cut), file(0x52, cut), file(0x53, cut));
        cache.change_names(&[(from, &[NameChange::Give(b"moved", moved, 1), NameChange::Give(&onto, gone, 1)])]).unwrap();
        cache.insert_dirty(to, cache.get(&from).unwrap()).unwrap();
        cache.change_names(&[(to, &[NameChange::Take(b"moved")])]).unwrap();
        attributes::has_names(BlobId(moved.0), 1);
        attributes::has_names(BlobId(gone.0), 2);
        attributes::has_names(BlobId(more.0), 1);
        let look = || {
            let list = |id: &BlobId| {
                let mut all = Vec::new();
                cache.list_names(id, 0, |_, name, object, kind| {
                    all.push((name.to_vec(), object, kind));
                    true
                }).unwrap();
                (all, cache.get(id).unwrap(), cache.count_names(id))
            };
            (list(&from), list(&to))
        };
        let before = look();
        let rename = || cache.change_names(&[(from, &[NameChange::Take(b"moved")]), (to, &[NameChange::Give(&onto, moved, 1), NameChange::Give(&[b'n'; 200], more, 1)])]);
        STEPS_LEFT.set(cut);
        let result = rename();
        STEPS_LEFT.set(u32::MAX);
        if result.is_err() {
            assert!(look() == before, "cut at {cut}");
            // Somebody looks for them, if nobody knows.
            for (file, names) in [(moved, 1), (gone, 2), (more, 1)] {
                assert!(attributes::names(&BlobId(file.0)).is_none_or(|told| told == names), "cut at {cut}");
                attributes::has_names(BlobId(file.0), names);
            }
            assert_eq!(rename(), Ok(()));
        }
        assert_eq!([moved, gone, more].map(|file| attributes::names(&BlobId(file.0))), [Some(1), Some(1), Some(2)]);
        let after = look();
        assert_eq!((after.0.2, after.1.2), (Ok(before.0.2.unwrap() - 1), Ok(before.1.2.unwrap() + 1)));
        assert_eq!((cache.find_name(&from, b"moved"), cache.find_name(&to, &onto)), (Ok(None), Ok(Some((moved, 1)))));
        // What a save would write is the same as well.
        let held = cache.inner.lock().held;
        cache.count_again();
        assert_eq!(cache.inner.lock().held, held);
        if result.is_ok() {
            break;
        }
        cut += 1;
    }
    // Every write of the two folders, and of what is told of the files.
    assert!(cut >= 9, "{cut}");
}

/// A temporary file made and removed for ever does not make its folder grow.
#[test]
fn a_folder_does_not_keep_the_room_of_what_is_gone() {
    let cache = BlobCache::new_const();
    let id = folder(&cache, 100);
    let size = cache.len(&id).unwrap();
    for i in 0..5000 {
        give(&cache, id, 1000 + i, 1);
        cache.change_names(&[(id, &[NameChange::Take(&name(1000 + i))])]).unwrap();
        assert!(cache.len(&id).unwrap() < size * 3 + 3 * 4096, "{i}");
    }
    assert_eq!(cache.count_names(&id), Ok(100));
    assert!(cache.used_bytes() <= cache.len(&id).unwrap() as u64 + 2 * BLOCK as u64);
}

/// The content of a file, or a damaged list, never becomes a folder nor stops the kernel.
#[test]
fn what_is_not_a_list_is_not_a_folder() {
    let cache = BlobCache::new_const();
    let good = cache.get(&folder(&cache, 40)).unwrap();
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
        let _ = cache.change_names(&[(id, &[NameChange::Take(&name(4)), NameChange::Give(b"new", object(1), 1)])]);
        let _ = cache.count_names(&id);
    }
    cache.insert(id, b"hello".to_vec()).unwrap();
    assert_eq!(cache.find_name(&id, b"hello"), Err(ExofsError::InvalidMagic));
    assert_eq!(cache.find_name(&BlobId([1; 32]), b"hello"), Err(ExofsError::BlobNotFound));
}

/// Whatever became of what is told of all the contents together, it is found again in the contents.
#[test]
fn the_counts_are_made_again() {
    let cache = BlobCache::new_const();
    cache.insert(blob(1), alloc::vec![1; 5 * BLOCK]).unwrap();
    cache.insert(blob(3), alloc::vec![3; BLOCK]).unwrap();
    cache.insert_dirty(blob(2), alloc::vec![2; 3 * BLOCK]).unwrap();
    cache.write_at(blob(1), BLOCK, &[9; 10]).unwrap();
    let counts = || {
        let inner = cache.inner.lock();
        (inner.held, inner.stuck, inner.cost, inner.unsaved.iter().copied().collect::<Vec<_>>())
    };
    let good = counts();
    assert_eq!((good.0, good.1, &good.3[..]), (9, 4, &[blob(1), blob(2)][..]));
    {
        let mut inner = cache.inner.lock();
        (inner.held, inner.stuck, inner.cost) = (u64::MAX, 0, 7);
        inner.unsaved = [blob(3)].into_iter().collect();
    }
    cache.count_again();
    assert_eq!(counts(), good);
    // Any high bit of one of them: the memory is not full for all that.
    for bit in [30, 48, 63] {
        for which in 0..3 {
            {
                let inner = &mut *cache.inner.lock();
                *[&mut inner.held, &mut inner.stuck, &mut inner.cost][which] ^= 1 << bit;
            }
            cache.write_at(blob(1), BLOCK, &[8; 10]).unwrap();
            cache.insert(blob(3), alloc::vec![3; BLOCK]).unwrap();
            cache.inner.lock().make_room(1, 32 * BLOCK as u64).unwrap();
            assert!((1..4).all(|i| cache.contains(&blob(i))), "bit {bit} of {which}: something had to leave");
            if which == 2 {
                cache.count_again();
            }
            assert_eq!(counts(), good, "bit {bit} of {which}");
        }
    }
}
