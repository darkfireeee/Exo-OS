//! attributes.rs — Rights, owner, dates and number of names of the files.
//!
//! A directory entry has no room for them: they are in memory, and the store has a record for each file. What has changed is
//! saved in the same step as the names and the contents (see `saving`), so that a power cut never leaves a file with the
//! rights of another version.
//!
//! A file without a record has the default rights, one name, and belongs to `root`: this is the case of the files of the
//! system image.

use crate::memory::utils::map::{Map, Set};
use alloc::vec::Vec;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::store::Store;
use crate::fs::exofs::syscall::blob_names;
use crate::scheduler::sync::spinlock::SpinLock;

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
    /// How many names it has, less one: only [`name_given`] and [`name_taken`] change it.
    pub more_names: i32,
}

/// Its last name was taken: it is there as long as somebody has it open.
const NO_NAME: i32 = -1;
/// The record was lost with a part of the disk: only the folders know.
pub(crate) const NOBODY_KNOWS: i32 = i32::MAX;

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

struct Table {
    all: Map<BlobId, Attributes>,
    /// Those that are not on the disk yet as they are here.
    changed: Set<BlobId>,
    /// Those of a save that is not over. They stay here if it fails, or if a fault of the kernel cuts it short.
    saving: Set<BlobId>,
    /// One that is in `changed`: whoever writes a file writes it again and again.
    last_changed: BlobId,
}

impl Table {
    const fn new() -> Self {
        Self { all: Map::new(), changed: Set::new(), saving: Set::new(), last_changed: BlobId::ZERO }
    }
}

static TABLE: SpinLock<Table> = SpinLock::new(Table::new());

/// What a save writes. `None`: a file has no record any more.
pub(crate) type Changed = Vec<(BlobId, Option<Attributes>)>;

const MAGIC: [u8; 8] = *b"EXOATTR1";
pub(crate) const RECORD: usize = 68;

pub fn get(blob: &BlobId) -> Option<Attributes> {
    TABLE.lock().all.get(blob).copied()
}

/// Changes the attributes of a file, starting from the default ones if it has none.
pub fn update(blob: BlobId, change: impl FnOnce(&mut Attributes)) {
    change_record(blob, |attributes| {
        let more_names = attributes.more_names;
        change(attributes);
        // The rights of a file may be given to another one, or given back. Its names are not.
        attributes.more_names = more_names;
    });
}

/// The rights of a former version (`syscall/fs_bridge/path_ops/former.rs`): they are never saved, and nobody changes them.
pub(crate) fn lend(former: BlobId, rights: Attributes) {
    TABLE.lock().all.insert(former, rights);
}

pub(crate) fn take_back(former: &BlobId) {
    TABLE.lock().all.remove(former);
}

fn change_record(blob: BlobId, change: impl FnOnce(&mut Attributes)) {
    if crate::fs::exofs::store::point_of(&blob).is_some() {
        return;
    }
    let mut table = TABLE.lock();
    let is_changed = if let Some(attributes) = table.all.get_mut(&blob) {
        let before = *attributes;
        change(attributes);
        *attributes != before
    } else {
        let mut attributes = Attributes::default();
        change(&mut attributes);
        table.all.insert(blob, attributes);
        true
    };
    // What pipes and sockets are is never saved.
    if is_changed && table.last_changed != blob && !blob.is_volatile() {
        table.changed.insert(blob);
        table.last_changed = blob;
    }
}

/// Called at every write in a file.
pub fn note_write(blob: BlobId) {
    let now = FileTime::now();
    update(blob, |attributes| attributes.modified = now);
}

pub fn forget(blob: &BlobId) {
    let mut table = TABLE.lock();
    if table.all.remove(blob).is_some() && !blob.is_volatile() {
        table.changed.insert(*blob);
    }
}

/// The disk does not have this file any more, nor its record.
pub(crate) fn is_gone(blob: &BlobId) {
    let mut table = TABLE.lock();
    table.all.remove(blob);
    table.changed.remove(blob);
    table.last_changed = BlobId::ZERO;
}

// ── Names ─────────────────────────────────────────────────────────────────────

/// A file that had a name has one more. Called in the same step as the change of the folder.
pub(crate) fn name_given(blob: BlobId) {
    change_record(blob, |attributes| attributes.more_names = attributes.more_names.saturating_add(1));
}

/// A name of this file was taken. Called in the same step as the change of the folder.
pub(crate) fn name_taken(blob: BlobId) {
    change_record(blob, |attributes| {
        if attributes.more_names != NOBODY_KNOWS {
            attributes.more_names = (attributes.more_names - 1).max(NO_NAME);
        }
    });
}

/// Something has stopped who was counting them.
pub(crate) fn nobody_knows_names(blob: BlobId) {
    if get(&blob).is_some() {
        change_record(blob, |attributes| attributes.more_names = NOBODY_KNOWS);
    }
}

/// How many names a file has. `None`: nobody knows, and they have to be looked for.
pub(crate) fn names(blob: &BlobId) -> Option<u32> {
    match get(blob).unwrap_or_default().more_names {
        NOBODY_KNOWS => None,
        more => u32::try_from(more + 1).ok(),
    }
}

/// False once it has lost its last one. A content without a record is not a file, or not one any more.
pub(crate) fn may_have_a_name(blob: &BlobId) -> bool {
    get(blob).is_some_and(|attributes| attributes.more_names != NO_NAME)
}

/// They were looked for: this is how many there are.
pub(crate) fn has_names(blob: BlobId, count: u32) {
    if names(&blob) != Some(count) {
        change_record(blob, |attributes| attributes.more_names = i32::try_from(count).unwrap_or(NOBODY_KNOWS - 1).saturating_sub(1));
    }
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
        more_names: 0,
    };
    (BlobId(blob), attributes)
}

// ── The disk ──────────────────────────────────────────────────────────────────

/// What has to be saved. The next save has it as well, until [`are_saved`].
pub(crate) fn take_changed() -> ExofsResult<Changed> {
    let table = &mut *TABLE.lock();
    let mut out = Vec::new();
    out.try_reserve_exact(table.changed.len() + table.saving.len()).map_err(|_| ExofsError::NoMemory)?;
    table.last_changed = BlobId::ZERO;
    // In this order: what is in both is saved once more, and what is in none never is.
    table.saving.extend(table.changed.iter().copied());
    table.changed.clear();
    out.extend(table.saving.iter().map(|blob| (*blob, table.all.get(blob).copied())));
    Ok(out)
}

/// The disk has all that [`take_changed`] has given.
pub(crate) fn are_saved() {
    TABLE.lock().saving.clear();
}

pub(crate) fn has_changed() -> bool {
    let table = TABLE.lock();
    !table.changed.is_empty() || !table.saving.is_empty()
}

/// Called at boot. Files that had lost their last name were still open when the machine stopped: nobody needs them now.
pub(crate) fn restore(store: &Store) {
    let (all, gone): (Vec<_>, Vec<_>) = store.rights().into_iter().partition(|(blob, _)| store.has(blob));
    all.iter().filter(|(_, attributes)| attributes.more_names == NO_NAME).for_each(|(blob, _)| blob_names::request_removal(*blob));
    let mut table = TABLE.lock();
    table.all = all.into_iter().collect();
    table.last_changed = BlobId::ZERO;
    table.changed = gone.into_iter().map(|(blob, _)| blob).collect();
    table.saving.clear();
}

// ── The list of the system before this one ────────────────────────────────────

/// Content that held the list.
pub(crate) fn old_list_blob() -> BlobId {
    // Not a path: no file can have this identifier.
    BlobId::from_bytes_blake3(b"exofs:attributes")
}

/// `None` if it is damaged.
pub(crate) fn decode_old_list(content: &[u8]) -> Option<Vec<(BlobId, Attributes)>> {
    let records = content.strip_prefix(&MAGIC)?;
    let mut table: Vec<(BlobId, Attributes)> = Vec::new();
    table.try_reserve_exact(records.len() / RECORD).ok()?;
    table.extend(records.chunks_exact(RECORD).map(decode_record));
    let is_good = records.len() % RECORD == 0 && table.is_sorted_by(|a, b| a.0 < b.0);
    is_good.then_some(table)
}

/// The records of a damaged list, without any right for others: nothing proves that they had some.
pub(crate) fn decode_damaged_list(content: &[u8]) -> ExofsResult<Vec<(BlobId, Attributes)>> {
    let mut table: Map<BlobId, Attributes> = Map::new();
    for record in content.get(MAGIC.len()..).unwrap_or_default().chunks_exact(RECORD) {
        let (blob, mut attributes) = decode_record(record);
        attributes.mode &= !0o7_077;
        table.get_or_insert_with(blob, || attributes);
    }
    Ok(table.into_iter().collect())
}

/// The record of this file is lost: nobody knows how many names it has, and it is for `root` alone. `mode` is its type.
pub(crate) fn lock(blob: BlobId, mode: u32) {
    if get(&blob).is_none() {
        change_record(blob, |attributes| attributes.more_names = NOBODY_KNOWS);
    }
    update(blob, |attributes| {
        if attributes.mode == 0 {
            *attributes = Attributes { mode: mode | if mode == S_IFDIR { 0o700 } else { 0o600 }, ..Attributes::default() };
        }
    });
}

#[cfg(test)]
pub(crate) fn forget_all() {
    *TABLE.lock() = Table::new();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(table: &[(BlobId, Attributes)]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        table.iter().for_each(|(blob, attributes)| encode_record(&mut out, blob, attributes));
        out
    }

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
            (BlobId([n; 32]), Attributes { mode: 0o100_640, uid: n.into(), gid: 7, label: 0x0303 * u16::from(n % 2), accessed: time, modified: time, more_names: 0 })
        };
        let table = [entry(1), entry(2), entry(9)];
        let content = encode(&table);
        assert_eq!(decode_old_list(&content).expect("decode"), table);
        for end in 0..content.len() {
            // Cut between two records, it is a shorter list; anywhere else, nonsense.
            let whole = end >= 8 && (end - 8) % RECORD == 0;
            assert_eq!(decode_old_list(&content[..end]).is_some(), whole, "cut at {end}");
        }
        // The same file twice: which rights are the good ones would be a matter of chance.
        assert!(decode_old_list(&encode(&[entry(2), entry(2)])).is_none());
        assert!(decode_old_list(&encode(&[entry(2), entry(1)])).is_none());
    }

    #[test]
    fn names_are_counted_whatever_happens_to_the_rights() {
        let blob = BlobId([0x5A; 32]);
        forget(&blob);
        assert_eq!(names(&blob), Some(1));
        name_given(blob);
        // Everything about the file is written again.
        update(blob, |attributes| *attributes = Attributes { mode: 0o100_600, ..Attributes::default() });
        assert_eq!((names(&blob), get(&blob).map(|attributes| attributes.mode)), (Some(2), Some(0o100_600)));
        name_taken(blob);
        assert_eq!(names(&blob), Some(1));
        name_taken(blob);
        name_taken(blob);
        assert_eq!(names(&blob), Some(0));
        forget(&blob);
        // Lost: one name more or less does not tell how many there are.
        lock(blob, S_IFREG);
        name_given(blob);
        name_taken(blob);
        assert_eq!(names(&blob), None);
        has_names(blob, 3);
        assert_eq!(names(&blob), Some(3));
        forget(&blob);
    }
}
