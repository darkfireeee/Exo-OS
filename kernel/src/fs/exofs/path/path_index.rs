//! path_index.rs — The list of the names of a folder, as it is on the disk.
//!
//! ```text
//! header (148 bytes)
//! for each name: 44 bytes, then the name itself
//! ```
//!
//! A folder in use is changed in place (`cache/blob_cache/folder.rs`): the entry of a name that is gone stays in memory,
//! marked [`REMOVED`], until there are many of them. What is written on the disk has none.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::hash::Hasher;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use siphasher::sip::SipHasher24;

use crate::fs::exofs::core::{ExofsError, ExofsResult, ObjectId};

const MAGIC: [u8; 4] = 0x5049_4458u32.to_le_bytes();
const VERSION: [u8; 2] = 1u16.to_le_bytes();
pub(crate) const HEADER: usize = 148;
/// Where the header has the identifier of the parent folder, and how many names there are.
const PARENT_AT: usize = 8;
pub(crate) const COUNT_AT: usize = 40;
/// How many names a folder should have at most, for kernels that never were. Nobody reads it.
const SPLIT_AT: usize = 108;
const SPLIT: u32 = 192;

/// What is before each name: a number that nobody reads, the identifier, the length of the name, its kind, and a zero.
pub(crate) const ENTRY: usize = 44;
pub(crate) const OBJECT_AT: usize = 8;
const LENGTH_AT: usize = 40;
pub(crate) const KIND_AT: usize = 42;

/// Kind of an entry whose name is gone.
pub(crate) const REMOVED: u8 = 0xFF;

/// Longest name, in bytes.
pub const NAME_MAX: usize = 255;

/// Refuses what cannot be the name of a file: empty, too long, with a `/` or a zero, or not UTF-8.
pub fn check_name(name: &[u8]) -> ExofsResult<()> {
    if name.len() > NAME_MAX {
        return Err(ExofsError::PathTooLong);
    }
    if name.is_empty() || name.iter().any(|&byte| byte == b'/' || byte == 0) || core::str::from_utf8(name).is_err() {
        return Err(ExofsError::InvalidPathComponent);
    }
    Ok(())
}

// ── Hash of the names ─────────────────────────────────────────────────────────

static KEY_IS_READY: AtomicBool = AtomicBool::new(false);
static KEY: [AtomicU64; 2] = [AtomicU64::new(0xA5), AtomicU64::new(0xC3)];

/// Another key at each start: nobody can choose names that all fall in the same place.
fn key() -> [u64; 2] {
    if !KEY_IS_READY.load(Ordering::Acquire) {
        static BUSY: AtomicBool = AtomicBool::new(false);
        while BUSY.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        if !KEY_IS_READY.load(Ordering::Acquire) {
            #[cfg(target_os = "none")]
            for half in &KEY {
                let mut bytes = [0u8; 8];
                crate::security::rng_fill(&mut bytes);
                half.store(u64::from_le_bytes(bytes), Ordering::Relaxed);
            }
            KEY_IS_READY.store(true, Ordering::Release);
        }
        BUSY.store(false, Ordering::Release);
    }
    [KEY[0].load(Ordering::Relaxed), KEY[1].load(Ordering::Relaxed)]
}

/// SipHash-2-4. The same as long as the machine runs.
pub(crate) fn hash_of(name: &[u8]) -> u64 {
    let [first, second] = key();
    let mut hasher = SipHasher24::new_with_keys(first, second);
    hasher.write(name);
    hasher.finish()
}

// ── The bytes ─────────────────────────────────────────────────────────────────

/// What an entry says, without its name, which follows it.
#[derive(Clone, Copy)]
pub(crate) struct Entry {
    pub object: ObjectId,
    pub kind: u8,
    pub name_len: usize,
}

impl Entry {
    pub fn read(bytes: &[u8; ENTRY]) -> Self {
        let mut object = [0u8; 32];
        object.copy_from_slice(&bytes[OBJECT_AT..LENGTH_AT]);
        let name_len = usize::from(u16::from_le_bytes([bytes[LENGTH_AT], bytes[LENGTH_AT + 1]]));
        Self { object: ObjectId(object), kind: bytes[KIND_AT], name_len }
    }

    pub fn bytes(name: &[u8], object: &ObjectId, kind: u8) -> [u8; ENTRY] {
        let mut out = [0u8; ENTRY];
        out[..OBJECT_AT].copy_from_slice(&hash_of(name).to_le_bytes());
        out[OBJECT_AT..LENGTH_AT].copy_from_slice(&object.0);
        out[LENGTH_AT..KIND_AT].copy_from_slice(&(name.len() as u16).to_le_bytes());
        out[KIND_AT] = kind;
        out
    }

    /// With its name.
    pub fn size(&self) -> usize {
        ENTRY + self.name_len
    }
}

/// True if `prefix` (at least the first 6 bytes of a blob) starts a list of names.
pub fn is_directory_list(prefix: &[u8]) -> bool {
    prefix.len() >= 6 && prefix[..4] == MAGIC && prefix[4..6] == VERSION
}

/// How many names the header of a list says there are, if this is one.
pub(crate) fn count_in(header: &[u8]) -> Option<u32> {
    let count = header.get(COUNT_AT..HEADER)?;
    is_directory_list(header).then(|| u32::from_le_bytes([count[0], count[1], count[2], count[3]]))
}

fn entry_at(list: &[u8], at: usize) -> Option<Entry> {
    list.get(at..)?.first_chunk().map(Entry::read)
}

/// Calls `f(name, object id, kind)` for each name of a list.
pub(crate) fn for_each_raw_name(list: &[u8], mut f: impl FnMut(&[u8], ObjectId, u8)) -> ExofsResult<()> {
    let count = count_in(list).ok_or(ExofsError::InvalidMagic)?;
    let mut at = HEADER;
    let mut names = 0;
    while at < list.len() {
        let entry = entry_at(list, at).ok_or(ExofsError::CorruptedStructure)?;
        let name = list.get(at + ENTRY..at + entry.size()).ok_or(ExofsError::CorruptedStructure)?;
        if entry.kind != REMOVED {
            names += 1;
            f(name, entry.object, entry.kind);
        }
        at += entry.size();
    }
    if names == count { Ok(()) } else { Err(ExofsError::CorruptedStructure) }
}

/// Finds the names that a damaged list still has: `is_known` tells the identifiers of what
/// exists. An identifier has 32 bytes: one that is known is not there by chance.
pub fn salvage_names(list: &[u8], is_known: impl Fn(&ObjectId) -> bool) -> Vec<(&[u8], ObjectId, u8)> {
    let mut names = Vec::new();
    let mut at = HEADER;
    while let Some(entry) = entry_at(list, at) {
        let name = list.get(at + ENTRY..at + entry.size());
        match name.filter(|name| check_name(name).is_ok() && is_known(&entry.object)) {
            Some(name) if names.try_reserve(1).is_ok() => {
                names.push((name, entry.object, entry.kind));
                at += entry.size();
            }
            // The length of this entry may be wrong: the next one can start anywhere.
            _ => at += 1,
        }
    }
    names
}

// ── A list that is being made ─────────────────────────────────────────────────

/// A whole list of names, for what makes one: a new folder, or the repair of a damaged one.
pub struct PathIndex {
    parent: ObjectId,
    names: BTreeMap<Box<[u8]>, (ObjectId, u8)>,
}

impl PathIndex {
    pub const fn new(parent: ObjectId) -> Self {
        Self { parent, names: BTreeMap::new() }
    }

    /// Refuses a damaged list.
    pub fn from_bytes(list: &[u8]) -> ExofsResult<Self> {
        let mut result = Ok(());
        let mut parent = [0u8; 32];
        if let Some(bytes) = list.get(PARENT_AT..COUNT_AT) {
            parent.copy_from_slice(bytes);
        }
        let mut index = Self::new(ObjectId(parent));
        for_each_raw_name(list, |name, object, kind| {
            if result.is_ok() {
                result = index.insert(name, object, kind);
            }
        })?;
        result.map(|()| index).map_err(|_| ExofsError::CorruptedStructure)
    }

    pub fn serialize(&self) -> ExofsResult<Vec<u8>> {
        let size = self.names.keys().map(|name| ENTRY + name.len()).sum::<usize>() + HEADER;
        let mut out = Vec::new();
        out.try_reserve_exact(size).map_err(|_| ExofsError::NoMemory)?;
        out.resize(HEADER, 0);
        out[..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&VERSION);
        out[PARENT_AT..COUNT_AT].copy_from_slice(&self.parent.0);
        out[COUNT_AT..COUNT_AT + 4].copy_from_slice(&(self.names.len() as u32).to_le_bytes());
        out[SPLIT_AT..SPLIT_AT + 4].copy_from_slice(&SPLIT.to_le_bytes());
        for (name, (object, kind)) in &self.names {
            out.extend_from_slice(&Entry::bytes(name, object, *kind));
            out.extend_from_slice(name);
        }
        Ok(out)
    }

    pub fn lookup(&self, name: &[u8]) -> Option<(ObjectId, u8)> {
        self.names.get(name).copied()
    }

    /// Refuses a name that is there already.
    pub fn insert(&mut self, name: &[u8], object: ObjectId, kind: u8) -> ExofsResult<()> {
        check_name(name)?;
        if self.names.contains_key(name) {
            return Err(ExofsError::ObjectAlreadyExists);
        }
        self.names.insert(name.into(), (object, kind));
        Ok(())
    }

    pub fn entries(&self) -> impl Iterator<Item = (&[u8], ObjectId, u8)> {
        self.names.iter().map(|(name, &(object, kind))| (&name[..], object, kind))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(number: u8) -> ObjectId {
        ObjectId([number; 32])
    }

    #[test]
    fn what_a_name_can_be() {
        for name in [&b"hello"[..], b".", "é".as_bytes(), &[b'a'; NAME_MAX]] {
            assert_eq!(check_name(name), Ok(()));
        }
        for name in [&b""[..], b"a/b", b"a\0b", b"/", b"\xFF\xFE"] {
            assert_eq!(check_name(name), Err(ExofsError::InvalidPathComponent));
        }
        assert_eq!(check_name(&[b'a'; NAME_MAX + 1]), Err(ExofsError::PathTooLong));
    }

    #[test]
    fn a_list_is_read_as_it_was_written() {
        let mut index = PathIndex::new(object(9));
        for i in 0..5 {
            index.insert(&[b'a' + i], object(i), i % 2).unwrap();
        }
        assert_eq!(index.insert(b"a", object(1), 0), Err(ExofsError::ObjectAlreadyExists));
        let bytes = index.serialize().unwrap();
        let read = PathIndex::from_bytes(&bytes).unwrap();
        assert_eq!(read.entries().count(), 5);
        assert_eq!((read.lookup(b"c"), read.lookup(b"z")), (Some((object(2), 0)), None));
        assert_eq!(read.serialize().unwrap(), bytes);
    }

    #[test]
    fn a_damaged_list_is_refused() {
        let mut index = PathIndex::new(object(0));
        index.insert(b"name", object(1), 1).unwrap();
        let good = index.serialize().unwrap();
        let read = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = good.clone();
            change(&mut bytes);
            PathIndex::from_bytes(&bytes).map(|index| index.entries().count())
        };
        assert_eq!(read(&|_| ()), Ok(1));
        assert_eq!(read(&|list| list[0] ^= 1), Err(ExofsError::InvalidMagic));
        assert_eq!(read(&|list| list[4] = 99), Err(ExofsError::InvalidMagic));
        assert_eq!(read(&|list| list.truncate(HEADER - 1)), Err(ExofsError::InvalidMagic));
        assert_eq!(read(&|list| list[COUNT_AT] = 2), Err(ExofsError::CorruptedStructure));
        assert_eq!(read(&|list| list.truncate(HEADER + ENTRY - 1)), Err(ExofsError::CorruptedStructure));
        assert_eq!(read(&|list| list[HEADER + LENGTH_AT] = 5), Err(ExofsError::CorruptedStructure));
        assert_eq!(read(&|list| list[HEADER + ENTRY] = b'/'), Err(ExofsError::CorruptedStructure));
        // An entry of a name that is gone counts for nothing.
        assert_eq!(read(&|list| (list[HEADER + KIND_AT], list[COUNT_AT]) = (REMOVED, 0)), Ok(0));
    }

    #[test]
    fn a_hash_is_the_same_until_the_machine_stops() {
        assert_eq!(hash_of(b"hello"), hash_of(b"hello"));
        assert_ne!(hash_of(b"hello"), hash_of(b"world"));
    }
}
