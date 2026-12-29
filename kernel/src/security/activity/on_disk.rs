//! The copies of `before.rs` on the disk: a machine that stops does not decide in the place of a person.
//!
//! A save writes all that has changed in one step. Without this, it would write what an attack has made of the files, and what
//! they were before would leave with the memory. So the copies of lost files go in the same save as the loss: after a power
//! cut, either the files are good, or the copies are there. After a start, each command that was held waits for the person as
//! before, without any process.
//!
//! No name leads to these contents: no program reads them. What is on a stick is written by another way, and is not here.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::before::Before;
use super::stories::{self, Story};
use crate::process::core::pcb::PROCESS_NAME_LEN as NAME;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::store;
use crate::fs::exofs::syscall::{attributes, blob_names};
use crate::scheduler::sync::spinlock::SpinLock;
use crate::syscall::fs_bridge::removable::is_on_a_stick;

const LIST: [u8; 8] = *b"EXOHELD1";
const COPY: [u8; 8] = *b"EXOCOPY1";
/// Name, code, damage, 1 if it was held, why, and how many files.
const STORY: usize = NAME + 32 + 4 + 1 + 1 + 2;
/// The copy, what the file was, what has taken its place, and 1 if somebody else has written there since.
const FILE: usize = 3 * 32 + 1;
/// A program that has only spoiled a file or two when the machine stops was most likely doing its work.
const FEW: u64 = 3;
/// Numbers of commands of before the start: no process has them.
const FIRST_NUMBER: u32 = 1_000_000;
/// The copies never take the last part of a disk.
const PART_LEFT: u64 = 8;

/// Something is lost, or was, since the last save.
static IS_WORTH_IT: AtomicBool = AtomicBool::new(false);
/// The list as it was last written, and the copies that are in it.
static WRITTEN: SpinLock<(Vec<u8>, Vec<BlobId>)> = SpinLock::new((Vec::new(), Vec::new()));

pub(super) fn there_is_something_to_save() {
    IS_WORTH_IT.store(true, Ordering::Release);
}

pub(crate) fn list_blob() -> BlobId {
    // Not a path: no file can have this identifier.
    BlobId::from_bytes_blake3(b"exofs:held")
}

/// True for what is written here: the check of the disk does not call it lost.
pub(crate) fn is_record(blob: &BlobId) -> bool {
    *blob == list_blob() || WRITTEN.lock().1.contains(blob)
}

fn new_copy() -> BlobId {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    // Another one at each start: those of before may still be there.
    let secret = stories::secret_of(&BlobId::from_bytes_blake3(&number.to_le_bytes()));
    let mut hasher = blake3::Hasher::new();
    hasher.update(&COPY).update(&secret.to_le_bytes()).update(&number.to_le_bytes()).update(&stories::now_ns().to_le_bytes());
    BlobId(*hasher.finalize().as_bytes())
}

fn encode(before: &Before) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(COPY.len() + 3 + attributes::RECORD + before.path.len() + before.bytes.len()).ok()?;
    out.extend_from_slice(&COPY);
    out.extend_from_slice(&u16::try_from(before.path.len()).ok()?.to_le_bytes());
    out.push(before.rights.is_some().into());
    attributes::encode_record(&mut out, &before.blob, &before.rights.unwrap_or_default());
    out.extend_from_slice(&before.path);
    out.extend_from_slice(&before.bytes);
    Some(out)
}

/// The path, the rights and the content. `None`: it is damaged.
fn decode(content: &[u8]) -> Option<(Vec<u8>, Option<attributes::Attributes>, Vec<u8>)> {
    let rest = content.strip_prefix(&COPY)?;
    let (size, rest) = rest.split_at_checked(2)?;
    let (has_rights, rest) = rest.split_first()?;
    let (record, rest) = rest.split_at_checked(attributes::RECORD)?;
    let (path, bytes) = rest.split_at_checked(usize::from(u16::from_le_bytes([size[0], size[1]])))?;
    let own = |bytes: &[u8]| {
        let mut out = Vec::new();
        out.try_reserve_exact(bytes.len()).ok()?;
        out.extend_from_slice(bytes);
        Some(out)
    };
    let rights = (*has_rights == 1).then(|| attributes::decode_record(record).1);
    (path.first() == Some(&b'/')).then_some((own(path)?, rights, own(bytes)?))
}

fn has_room_for(size: u64) -> bool {
    let Ok(Some(store)) = store::mounted() else { return false };
    let room = store.room();
    room.for_files(BLOB_CACHE.unsaved()).saturating_sub(size / store::BLOCK as u64 + 1) > room.total / PART_LEFT
}

fn is_worth_a_copy(before: &Before, is_held: bool) -> bool {
    (before.is_lost || is_held) && !is_on_a_stick(&before.blob)
}

/// Writes the copies of one command that are not on the disk yet. One at a time: nothing is held while it is written.
fn write_copies(story: &Story, is_held: bool) {
    loop {
        let next = story.kept.with_all(|files| {
            let before = files.iter_mut().find(|before| before.saved.is_none() && is_worth_a_copy(before, is_held))?;
            let copy = new_copy();
            before.saved = Some(copy);
            Some((copy, encode(before)))
        });
        let Some((copy, content)) = next else { return };
        let is_written = content.is_some_and(|content| has_room_for(content.len() as u64) && BLOB_CACHE.insert_dirty(copy, content).is_ok());
        if !is_written {
            // It stays in memory, and the next save tries again.
            story.kept.with_all(|files| files.iter_mut().filter(|before| before.saved == Some(copy)).for_each(|before| before.saved = None));
            return;
        }
    }
}

/// What the list says of one command. Nothing if none of its files is on the disk.
fn describe(story: &Story, is_held: bool, out: &mut Vec<u8>, copies: &mut Vec<BlobId>) {
    story.kept.with_all(|files| {
        let saved = files.iter().filter_map(|before| before.saved.map(|copy| (copy, before)));
        let count = saved.clone().count().min(usize::from(u16::MAX));
        if count == 0 || out.try_reserve(STORY + count * FILE).is_err() || copies.try_reserve(count).is_err() {
            return;
        }
        let (name, code, why) = story.for_the_disk();
        out.extend_from_slice(&name);
        out.extend_from_slice(&code);
        out.extend_from_slice(&u32::try_from(story.damage()).unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(&[is_held.into(), why]);
        out.extend_from_slice(&(count as u16).to_le_bytes());
        for (copy, before) in saved.take(count) {
            [copy, before.blob, before.theirs.unwrap_or(BlobId::ZERO)].iter().for_each(|blob| out.extend_from_slice(&blob.0));
            out.push(before.is_newer.into());
            copies.push(copy);
        }
    });
}

/// Called by a save before it freezes the content, and again after: more may have been lost meanwhile. `true`: there is
/// something new to save.
pub(crate) fn before_a_save() -> bool {
    if !IS_WORTH_IT.load(Ordering::Acquire) {
        return false;
    }
    let (mut list, mut copies) = (Vec::new(), Vec::new());
    if list.try_reserve(LIST.len()).is_err() {
        return false;
    }
    list.extend_from_slice(&LIST);
    let all = stories::that_have_lost_something();
    for (story, is_held) in &all {
        write_copies(story, *is_held);
        describe(story, *is_held, &mut list, &mut copies);
    }
    let written = WRITTEN.lock();
    if copies.is_empty() && written.1.is_empty() {
        // Nothing before, and nothing now. A loss that comes in between says so again.
        if all.is_empty() {
            IS_WORTH_IT.store(false, Ordering::Release);
        }
        return false;
    }
    if written.0 == list {
        return false;
    }
    drop(written);
    let is_written = copy_of(&list).is_some_and(|content| BLOB_CACHE.insert_dirty(list_blob(), content).is_ok());
    if !is_written {
        return false;
    }
    let old = core::mem::replace(&mut *WRITTEN.lock(), (list, copies));
    let written = WRITTEN.lock();
    // In the same save as the answer of the person: the list does not lead to them any more.
    old.1.iter().filter(|copy| !written.1.contains(copy)).for_each(|copy| blob_names::request_removal(*copy));
    true
}

fn copy_of(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(bytes.len()).ok()?;
    out.extend_from_slice(bytes);
    Some(out)
}

struct Told {
    name: [u8; NAME],
    code: [u8; 32],
    damage: u64,
    was_held: bool,
    why: u8,
    files: Vec<([BlobId; 3], bool)>,
}

fn parse(list: &[u8]) -> Vec<Told> {
    let mut all = Vec::new();
    let mut rest = list.strip_prefix(&LIST).unwrap_or_default();
    while let Some((about, next)) = rest.split_at_checked(STORY) {
        let count = usize::from(u16::from_le_bytes([about[STORY - 2], about[STORY - 1]]));
        let Some((files, next)) = next.split_at_checked(count * FILE) else { break };
        let blob = |bytes: &[u8]| {
            let mut blob = [0; 32];
            blob.copy_from_slice(bytes);
            BlobId(blob)
        };
        let mut told = Told {
            name: core::array::from_fn(|i| about[i]),
            code: core::array::from_fn(|i| about[NAME + i]),
            damage: u32::from_le_bytes(core::array::from_fn(|i| about[NAME + 32 + i])).into(),
            was_held: about[NAME + 36] == 1,
            why: about[NAME + 37],
            files: Vec::new(),
        };
        if all.try_reserve(1).is_err() || told.files.try_reserve_exact(count).is_err() {
            break;
        }
        told.files.extend(files.chunks_exact(FILE).map(|file| ([blob(&file[..32]), blob(&file[32..64]), blob(&file[64..96])], file[96] != 0)));
        all.push(told);
        rest = next;
    }
    all
}

/// The copies that a list of a disk leads to.
pub(crate) fn copies_in(list: Option<Vec<u8>>) -> Vec<BlobId> {
    let mut copies: Vec<BlobId> = parse(&list.unwrap_or_default()).iter().flat_map(|told| told.files.iter().map(|([copy, ..], _)| *copy)).collect();
    if !copies.is_empty() {
        copies.push(list_blob());
    }
    copies
}

/// Called at boot, once the names and the rights are there.
pub(crate) fn restore() {
    let Ok(Some(list)) = store::saved_content(&list_blob()) else { return };
    let mut number = FIRST_NUMBER;
    for told in parse(&list) {
        if !told.was_held && told.damage < FEW {
            told.files.iter().for_each(|([copy, ..], _)| blob_names::request_removal(*copy));
            continue;
        }
        let mut files = Vec::new();
        for ([copy, former, theirs], is_newer) in told.files {
            let content = store::saved_content(&copy);
            let Some((path, rights, bytes)) = content.ok().flatten().and_then(|content| decode(&content)) else { continue };
            if files.try_reserve(1).is_ok() {
                files.push(Before::from_disk(path, former, rights, bytes, (theirs != BlobId::ZERO).then_some(theirs), is_newer, copy));
            }
        }
        if !files.is_empty() && stories::is_there_again(number, told.name, told.code, told.why, files) {
            number += 1;
        }
    }
    *WRITTEN.lock() = (Vec::new(), parse(&list).iter().flat_map(|told| told.files.iter().map(|([copy, ..], _)| *copy)).collect());
    there_is_something_to_save();
}

/// The command number `rank` that waits for a person: its number, and why it was held (0: it was still running when the
/// machine stopped). `exo_shield` asks when it starts.
pub fn waiting(rank: usize) -> Option<(u32, u8)> {
    stories::held(rank).map(|story| (story.pid, story.for_the_disk().2))
}

/// The machine has stopped.
#[cfg(test)]
pub(crate) fn forget_all() {
    stories::forget_those_held();
    *WRITTEN.lock() = (Vec::new(), Vec::new());
}

pub(super) fn all_of(stories: Vec<Arc<Story>>, is_held: bool, out: &mut Vec<(Arc<Story>, bool)>) {
    if out.try_reserve(stories.len()).is_ok() {
        out.extend(stories.into_iter().map(|story| (story, is_held)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn before(path: &[u8], bytes: &[u8]) -> Before {
        Before::from_disk(path.into(), BlobId([7; 32]), None, bytes.into(), None, false, BlobId([8; 32]))
    }

    #[test]
    fn a_copy_is_read_as_it_was_written_and_a_damaged_one_is_refused() {
        let mut one = before(b"/home/u/a", b"content");
        one.rights = Some(attributes::Attributes { mode: 0o100_640, uid: 1000, gid: 1000, ..Default::default() });
        let content = encode(&one).unwrap();
        let (path, rights, bytes) = decode(&content).unwrap();
        assert_eq!((&path[..], rights, &bytes[..]), (&b"/home/u/a"[..], one.rights, &b"content"[..]));
        let header = content.len() - b"content".len();
        assert!((0..header).all(|size| decode(&content[..size]).is_none()));
        assert!(decode(&encode(&before(b"home", b"x")).unwrap()).is_none(), "no path");
        assert!(decode(&encode(&before(b"/e", b"")).unwrap()).unwrap().1.is_none());
    }

    #[test]
    fn a_list_that_is_cut_or_wrong_only_loses_its_end() {
        let mut list = LIST.to_vec();
        for (i, count) in [2u16, 0, 3].into_iter().enumerate() {
            list.extend_from_slice(&[b'a' + i as u8; NAME]);
            list.extend_from_slice(&[i as u8; 32]);
            list.extend_from_slice(&9u32.to_le_bytes());
            list.extend_from_slice(&[1, 12]);
            list.extend_from_slice(&count.to_le_bytes());
            list.resize(list.len() + usize::from(count) * FILE, 0x55);
        }
        let all = parse(&list);
        assert_eq!(all.iter().map(|told| (told.name[0], told.files.len(), told.damage, told.was_held, told.why)).collect::<Vec<_>>(), [(b'a', 2, 9, true, 12), (b'b', 0, 9, true, 12), (b'c', 3, 9, true, 12)]);
        for size in 0..list.len() {
            assert!(parse(&list[..size]).len() < 3);
        }
        assert!(parse(b"").is_empty() && parse(&[0xFF; 9000]).is_empty());
    }
}
