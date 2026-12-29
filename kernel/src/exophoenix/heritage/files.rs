//! What files have that the disk has not: the last save of a kernel, made by the next one.

use alloc::vec::Vec;
use core::mem::ManuallyDrop;

use super::letter::{each_page, Reader, Writer};
use super::place;
use crate::arch::x86_64::terminal::debug_write;
use crate::exophoenix::spare;
use crate::fs::exofs::cache::blob_cache::{Frozen, BLOB_CACHE};
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::store::{self, Change, Page, Save, Store};
use crate::fs::exofs::syscall::attributes::{self, Attributes, FileTime};

// What comes next in the letter.
/// The number of the last save of the disk.
const DISK: u64 = 0x4449_534B;
/// A content, then its blocks.
const CONTENT: u64 = 0x434F_4E54;
/// The rights of a file.
const RIGHTS: u64 = 0x5249_4748;
/// It has none any more.
const NO_RIGHTS: u64 = 0x4E4F_5249;
const END: u64 = 0x454E_4421;

pub(super) enum Item {
    Disk(u64),
    Content { blob: BlobId, size: u64, kept: u64 },
    /// Of the content before. The address of its page, and its seal; `None` for zeros.
    Block(u64, Option<(u64, u64)>),
    Rights(BlobId, Option<Attributes>),
}

/// Reads the letter at `first`. `may_be`: whether one of its pages can be there. `false` if it is not whole, or if `see` says so.
pub(super) fn walk(first: u64, may_be: &dyn Fn(u64) -> bool, see: &mut dyn FnMut(Item) -> bool) -> bool {
    let Some(mut text) = Reader::new(first, may_be) else { return false };
    let mut read = || loop {
        let is_right = match text.next()? {
            DISK => see(Item::Disk(text.next()?)),
            CONTENT => {
                let (blob, size, kept) = (read_blob(&mut text)?, text.next()?, text.next()?);
                let mut is_right = see(Item::Content { blob, size, kept });
                for _ in 0..text.next()? {
                    let (number, page, seal) = (text.next()?, text.next()?, text.next()?);
                    is_right = is_right && see(Item::Block(number, (page != 0).then_some((page, seal))));
                    if !is_right {
                        break;
                    }
                }
                is_right
            }
            RIGHTS => {
                let (blob, attributes) = (read_blob(&mut text)?, read_attributes(&mut text)?);
                see(Item::Rights(blob, Some(attributes)))
            }
            NO_RIGHTS => see(Item::Rights(read_blob(&mut text)?, None)),
            END => return Some(true),
            _ => false,
        };
        if !is_right {
            return Some(false);
        }
    };
    read() == Some(true)
}

fn put_blob(text: &mut Writer, blob: &BlobId) -> Option<()> {
    blob.0.as_chunks().0.iter().try_for_each(|part| text.put(u64::from_le_bytes(*part)))
}

fn read_blob(text: &mut Reader) -> Option<BlobId> {
    let mut blob = BlobId::ZERO;
    for part in blob.0.as_chunks_mut().0 {
        *part = text.next()?.to_le_bytes();
    }
    Some(blob)
}

fn put_attributes(text: &mut Writer, of: &Attributes) -> Option<()> {
    let two = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
    let times = [of.accessed, of.modified].map(|time| [time.seconds as u64, u64::from(time.nanoseconds)]);
    let numbers = [two(of.mode, of.uid), two(of.gid, of.label.into()), u64::from(of.more_names as u32)];
    numbers.into_iter().chain(times.into_iter().flatten()).try_for_each(|word| text.put(word))
}

fn read_attributes(text: &mut Reader) -> Option<Attributes> {
    let mut two = || text.next().map(|word| ((word >> 32) as u32, word as u32));
    let ((mode, uid), (gid, label), (_, more_names)) = (two()?, two()?, two()?);
    let mut time = || Some(FileTime { seconds: text.next()? as i64, nanoseconds: text.next()? as u32 });
    let (accessed, modified) = (time()?, time()?);
    Some(Attributes { mode, uid, gid, label: label as u16, accessed, modified, more_names: more_names as i32 })
}

/// Writes all that the next save would. The address of the letter, `Ok(None)` if there is nothing to leave, and an error if there is
/// something that is lost.
// Not inline: the bench brings a fault there.
#[inline(never)]
pub(super) fn write() -> Result<Option<u64>, ()> {
    if spare::left() != 0 {
        // This kernel has not even come to the disk: the letter of the one before is still for the next one.
        return Ok(None);
    }
    let (contents, rights) = BLOB_CACHE.freeze_dirty(attributes::take_changed).map_err(|_| ())?;
    // Their pages belong to the next kernel.
    let contents = ManuallyDrop::new(contents);
    if contents.is_empty() && rights.is_empty() {
        return Ok(None);
    }
    let letter = letter_of(&contents, &rights);
    if letter.is_none() {
        debug_write("\n[ExoPhoenix] ce que les programmes ont écrit est perdu : aucun n'est gardé\n".as_bytes());
    }
    letter.map(Some).ok_or(())
}

/// `None` if there is no disk to save them on, or no memory.
fn letter_of(contents: &[Frozen], rights: &[(BlobId, Option<Attributes>)]) -> Option<u64> {
    let sequence = store::sequence()?;
    let mut text = Writer::new()?;
    [DISK, sequence].into_iter().try_for_each(|word| text.put(word))?;
    for content in contents {
        text.put(CONTENT)?;
        put_blob(&mut text, &content.id())?;
        [content.len as u64, content.kept, content.pages.len() as u64].into_iter().try_for_each(|word| text.put(word))?;
        for (number, page) in &content.pages {
            super::goes_on();
            let (at, seal) = page.as_ref().map_or((0, 0), |page| {
                let at = place::address_of(page.as_ptr());
                // SAFETY: a page of a file, that nobody changes any more.
                (at, unsafe { place::seal_of(at) })
            });
            [*number, at, seal].into_iter().try_for_each(|word| text.put(word))?;
        }
    }
    for (blob, attributes) in rights {
        text.put(if attributes.is_some() { RIGHTS } else { NO_RIGHTS })?;
        put_blob(&mut text, blob)?;
        attributes.as_ref().map_or(Some(()), |attributes| put_attributes(&mut text, attributes))?;
    }
    text.put(END)?;
    Some(text.finish())
}

#[derive(Default)]
struct LastSave {
    sequence: u64,
    changes: Vec<Change>,
    rights: Vec<(BlobId, Option<Attributes>)>,
}

/// `None` if a part of it is damaged, or if there is no memory: nothing of it is used.
fn read(first: u64) -> Option<LastSave> {
    let mut save = LastSave::default();
    let is_right = walk(first, &place::is_kept, &mut |item| {
        match item {
            Item::Disk(sequence) => save.sequence = sequence,
            Item::Content { blob, size, kept } => {
                if save.changes.try_reserve(1).is_err() {
                    return false;
                }
                save.changes.push(Change { blob, size, kept, blocks: Vec::new(), is_file: false });
            }
            Item::Block(number, page) => {
                let Some(change) = save.changes.last_mut() else { return false };
                if change.blocks.try_reserve(1).is_err() {
                    return false;
                }
                let page = match page.map(|(at, seal)| take_page(at, seal)) {
                    Some(None) => return false,
                    page => page.flatten(),
                };
                change.blocks.push((number, page));
            }
            Item::Rights(blob, attributes) => {
                if save.rights.try_reserve(1).is_err() {
                    return false;
                }
                save.rights.push((blob, attributes));
            }
        }
        true
    });
    is_right.then_some(save)
}

/// The page itself, not a copy. `None` if it is not what it was.
fn take_page(at: u64, seal: u64) -> Option<Page> {
    // SAFETY: a page that is kept for the letter (`memory.rs`), or that this function has already given: nobody changes it.
    if unsafe { place::seal_of(at) } != seal {
        return None;
    }
    if place::is_somebodys(at) {
        // SAFETY: a whole page, as the memory of the kernel gives them, that had no owner until now.
        unsafe { Page::of(place::at(at).cast()) }.ok()
    } else {
        // Two contents have the same one.
        // SAFETY: as above.
        Page::with(None, 0, unsafe { &*place::at(at).cast::<[u8; store::BLOCK]>() }).ok()
    }
}

/// How many saves the disk may have that the letter does not know: the one that was under way.
const UNDER_WAY: u64 = 2;

/// Makes the last save of the kernel before this one, if it has left one. Called as soon as the disk is known, before anybody reads
/// it.
pub fn save_on(store: &Store) {
    let first = spare::left();
    if first == 0 {
        return;
    }
    let result = read(first).ok_or(ExofsError::CorruptedStructure).and_then(|mut save| {
        // These changes are those of this disk, as it is now.
        if store.sequence().wrapping_sub(save.sequence) > UNDER_WAY {
            return Err(ExofsError::InvalidState);
        }
        save.rights.retain(|(blob, rights)| rights.is_some() || store.has_rights(blob));
        store.save(&Save { changes: &save.changes, gone: &[], rights: &save.rights })?;
        Ok(save.changes.len())
    });
    // Another fault before this line: the next kernel makes the same save once more, and that changes nothing.
    spare::leave(0);
    let_go(first);
    let text = match result {
        Ok(count) => alloc::format!("\n[ExoPhoenix] {count} contenus modifiés, repris du noyau précédent et enregistrés\n"),
        Err(error) => alloc::format!("\n[ExoPhoenix] ce que le noyau précédent n'avait pas enregistré est perdu : {error}\n"),
    };
    debug_write(text.as_bytes());
}

/// Gives back the pages of the letter, and those that it names and that nobody has taken.
fn let_go(first: u64) {
    let mut give_back = |page: u64| {
        if place::is_somebodys(page) {
            place::give_back(page);
        }
    };
    // As far as it can be read: at worst, a few pages are lost until the next start.
    let _is_whole = walk(first, &place::is_kept, &mut |item| {
        if let Item::Block(_, Some((page, _))) = item {
            give_back(page);
        }
        true
    }) && each_page(first, &place::is_kept, &mut give_back);
}
