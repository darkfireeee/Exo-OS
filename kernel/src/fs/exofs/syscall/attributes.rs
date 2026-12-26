//! attributes.rs — Rights, owner and dates of the files.
//!
//! A directory entry has no room for them: they are kept in one list, in memory and in a system
//! blob. The list is saved in the same step as the names and the contents (see `epoch_commit`),
//! so that a power cut never leaves a file with the rights of another version.
//!
//! A file without an entry has the default rights and belongs to `root`: this is the case of the
//! files of the system image.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;

use super::object_store;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileTime {
    pub seconds: i64,
    pub nanoseconds: u32,
}

impl FileTime {
    pub fn now() -> Self {
        let ns = crate::scheduler::timer::clock::realtime_ns();
        Self { seconds: (ns / 1_000_000_000) as i64, nanoseconds: (ns % 1_000_000_000) as u32 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attributes {
    /// Type and rights, as in `st_mode`. 0: the default ones.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Its levels (`SecurityLabel::encode`), that no change of the mode lifts. 0: those that its owner and its mode give.
    pub label: u16,
    pub accessed: FileTime,
    pub modified: FileTime,
}

pub(crate) const S_IFDIR: u32 = 0o040_000;
pub(crate) const S_IFREG: u32 = 0o100_000;

pub const READ: u32 = 4;
pub const WRITE: u32 = 2;
/// For a directory: go through it.
pub const ENTER: u32 = 1;
/// In the mode of a directory: only the owner of a file removes its name.
pub const STICKY: u32 = 0o1000;
/// Everybody may write.
pub const OTHERS_WRITE: u32 = 0o002;

impl Attributes {
    /// True if this user has all the `wanted` rights. The owner is judged by the rights of the
    /// owner only, even if others have more.
    pub fn permits(&self, uid: u32, gid: u32, wanted: u32) -> bool {
        let shift = if uid == self.uid {
            6
        } else if gid == self.gid {
            3
        } else {
            0
        };
        self.mode >> shift & wanted == wanted
    }
}

/// Sorted by blob.
static TABLE: SpinLock<Vec<(BlobId, Attributes)>> = SpinLock::new(Vec::new());
/// Something changed since the last save.
static CHANGED: AtomicBool = AtomicBool::new(false);

const MAGIC: [u8; 8] = *b"EXOATTR1";
pub(crate) const RECORD: usize = 68;

/// System blob holding the list.
pub(crate) fn list_blob() -> BlobId {
    // Not a path: no file can have this identifier.
    BlobId::from_bytes_blake3(b"exofs:attributes")
}

/// True for the blob that holds the list.
pub(crate) fn is_record(blob: &BlobId) -> bool {
    *blob == list_blob()
}

pub fn get(blob: &BlobId) -> Option<Attributes> {
    let table = TABLE.lock();
    table.binary_search_by(|entry| entry.0.cmp(blob)).ok().map(|i| table[i].1)
}

/// Changes the attributes of a file, starting from the default ones if it has none. Without
/// memory left, the file keeps those it had.
pub fn update(blob: BlobId, change: impl FnOnce(&mut Attributes)) {
    let mut table = TABLE.lock();
    let at = table.binary_search_by(|entry| entry.0.cmp(&blob));
    let before = at.map_or_else(|_| Attributes::default(), |i| table[i].1);
    let mut after = before;
    change(&mut after);
    match at {
        Ok(_) if after == before => return,
        Ok(i) => table[i].1 = after,
        Err(i) if table.try_reserve(1).is_ok() => table.insert(i, (blob, after)),
        Err(_) => return,
    }
    CHANGED.store(true, Ordering::Release);
}

/// Called at every write in a file.
pub fn note_write(blob: BlobId) {
    let now = FileTime::now();
    update(blob, |attributes| attributes.modified = now);
}

pub fn forget(blob: &BlobId) {
    let mut table = TABLE.lock();
    if let Ok(i) = table.binary_search_by(|entry| entry.0.cmp(blob)) {
        table.remove(i);
        CHANGED.store(true, Ordering::Release);
    }
}

fn encode(table: &[(BlobId, Attributes)]) -> ExofsResult<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(MAGIC.len() + table.len() * RECORD).map_err(|_| ExofsError::NoMemory)?;
    out.extend_from_slice(&MAGIC);
    table.iter().for_each(|(blob, attributes)| encode_record(&mut out, blob, attributes));
    Ok(out)
}

/// Adds `RECORD` bytes.
pub(crate) fn encode_record(out: &mut Vec<u8>, blob: &BlobId, attributes: &Attributes) {
    out.extend_from_slice(&blob.0);
    // The high half of the mode has never been used: the kernels before labels ignore it.
    for number in [attributes.mode | u32::from(attributes.label) << 16, attributes.uid, attributes.gid] {
        out.extend_from_slice(&number.to_le_bytes());
    }
    for time in [attributes.accessed, attributes.modified] {
        out.extend_from_slice(&time.seconds.to_le_bytes());
        out.extend_from_slice(&time.nanoseconds.to_le_bytes());
    }
}

/// `record`: `RECORD` bytes.
pub(crate) fn decode_record(record: &[u8]) -> (BlobId, Attributes) {
    let mut blob = [0u8; 32];
    blob.copy_from_slice(&record[..32]);
    let word = |at: usize| u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]]);
    let time = |at: usize| FileTime {
        seconds: (u64::from(word(at)) | u64::from(word(at + 4)) << 32) as i64,
        nanoseconds: word(at + 8).min(999_999_999),
    };
    let attributes = Attributes {
        mode: word(32) & 0o177_777,
        uid: word(36),
        gid: word(40),
        label: (word(32) >> 16) as u16,
        accessed: time(44),
        modified: time(56),
    };
    (BlobId(blob), attributes)
}

fn decode(content: &[u8]) -> ExofsResult<Vec<(BlobId, Attributes)>> {
    let records = content.strip_prefix(&MAGIC).ok_or(ExofsError::InvalidMagic)?;
    if records.len() % RECORD != 0 {
        return Err(ExofsError::CorruptedStructure);
    }
    let mut table: Vec<(BlobId, Attributes)> = Vec::new();
    table.try_reserve_exact(records.len() / RECORD).map_err(|_| ExofsError::NoMemory)?;
    for record in records.chunks_exact(RECORD) {
        let (blob, attributes) = decode_record(record);
        if table.last().is_some_and(|last| last.0 >= blob) {
            return Err(ExofsError::CorruptedStructure);
        }
        table.push((blob, attributes));
    }
    Ok(table)
}

/// Called by a save before it freezes the content. If memory or room is missing, the next save
/// tries again: the content of the files matters more.
pub(crate) fn save_with_the_rest() {
    if !CHANGED.swap(false, Ordering::AcqRel) {
        return;
    }
    let content = encode(&TABLE.lock());
    let saved = content.and_then(|content| BLOB_CACHE.insert_dirty(list_blob(), content).map(drop));
    if saved.is_err() {
        CHANGED.store(true, Ordering::Release);
    }
}

/// Called at boot, once the catalogue is read. Entries of blobs that are not on the disk are
/// dropped: they were anonymous files, still open when the machine stopped.
///
/// `Ok(false)`: the list is damaged, or lost with the catalog. What can be read of it is kept for the
/// owners only; see [`lock`] for the files that it does not have any more.
pub(crate) fn restore(is_catalog_damaged: bool) -> ExofsResult<bool> {
    let on_disk = |blob: &BlobId| matches!(object_store::lookup_mapping(blob), Ok(Some(_)));
    let (mut table, is_good) = match object_store::load_blob_data_if_available(&list_blob()) {
        Ok(None) => (Vec::new(), !is_catalog_damaged),
        Err(ExofsError::NoMemory) => return Err(ExofsError::NoMemory),
        found => match found.map(|content| decode(content.as_deref().unwrap_or_default())) {
            Ok(Ok(table)) => (table, true),
            _ => (decode_damaged(&object_store::load_damaged(&list_blob())?)?, false),
        },
    };
    table.retain(|entry| on_disk(&entry.0));
    *TABLE.lock() = table;
    CHANGED.store(!is_good, Ordering::Release);
    Ok(is_good)
}

/// The records of a damaged list, without any right for others: nothing proves that they had some.
fn decode_damaged(content: &[u8]) -> ExofsResult<Vec<(BlobId, Attributes)>> {
    let mut table: Vec<(BlobId, Attributes)> = Vec::new();
    for record in content.get(MAGIC.len()..).unwrap_or_default().chunks_exact(RECORD) {
        let (blob, mut attributes) = decode_record(record);
        attributes.mode &= !0o7_077;
        if let Err(at) = table.binary_search_by(|entry| entry.0.cmp(&blob)) {
            table.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            table.insert(at, (blob, attributes));
        }
    }
    Ok(table)
}

/// Gives a file that has no attributes to `root` alone. `mode` is its type.
pub(crate) fn lock(blob: BlobId, mode: u32) {
    update(blob, |attributes| {
        if attributes.mode == 0 {
            *attributes = Attributes { mode: mode | if mode == S_IFDIR { 0o700 } else { 0o600 }, ..Attributes::default() };
        }
    });
}

#[cfg(test)]
pub(crate) fn forget_all() {
    TABLE.lock().clear();
    CHANGED.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_is_judged_by_the_rights_of_the_owner() {
        let of = |mode| Attributes { mode, uid: 1000, gid: 100, ..Default::default() };
        // A private file.
        assert!(of(0o600).permits(1000, 100, READ | WRITE));
        assert!(!of(0o600).permits(1001, 100, READ));
        assert!(!of(0o600).permits(1001, 101, READ));
        // Shared with the group, for reading.
        assert!(of(0o640).permits(1001, 100, READ) && !of(0o640).permits(1001, 100, WRITE));
        // Closed to its owner, although open to the others.
        assert!(!of(0o007).permits(1000, 101, READ) && of(0o007).permits(1001, 101, READ | WRITE));
    }

    #[test]
    fn a_damaged_list_is_refused() {
        let entry = |n: u8| {
            let time = FileTime { seconds: -5 + i64::from(n), nanoseconds: 999_999_999 };
            (BlobId([n; 32]), Attributes { mode: 0o100_640, uid: n.into(), gid: 7, label: 0x0303 * u16::from(n % 2), accessed: time, modified: time })
        };
        let table = [entry(1), entry(2), entry(9)];
        let content = encode(&table).expect("encode");
        assert_eq!(decode(&content).expect("decode"), table);
        for end in 0..content.len() {
            // Cut between two records, it is a shorter list; anywhere else, nonsense.
            let whole = end >= 8 && (end - 8) % RECORD == 0;
            assert_eq!(decode(&content[..end]).is_ok(), whole, "cut at {end}");
        }
        // The same file twice: which rights are the good ones would be a matter of chance.
        assert!(decode(&encode(&[entry(2), entry(2)]).expect("encode")).is_err());
        assert!(decode(&encode(&[entry(2), entry(1)]).expect("encode")).is_err());
    }
}
