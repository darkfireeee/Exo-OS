//! Files that `exo_shield` looks at (`servers/exo_shield/src/rules.rs`), and what becomes of those that it finds dangerous.
//!
//! A file that a program has written waits here until the server has read it. A program that does not come from the system
//! only starts once it was looked at. A dangerous file is closed to everybody by its levels, kept with it on the disk: it can
//! still be removed, and given back by whoever has the password of the administrator.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::stories::{now_ns, secret_of, size_of_file, wake_the_shield};
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::syscall::fs_bridge::{self, rights, FsBridgeError};

const PATH: usize = 88;
/// More than what programs write between two looks. Beyond that, a file is only looked at if it is started, or asked for.
const MOST: usize = 128;
/// A larger file is only read up to there.
const LARGEST: u64 = 64 << 20;

struct Waiting {
    number: u32,
    blob: BlobId,
    /// Who has written it, or wants to start it.
    pid: u32,
    path: [u8; PATH],
    is_closed: bool,
    is_given: bool,
    /// The content that was given last: see `BlobCache::version`.
    given: Option<u64>,
    /// The administrator says that it is not what it looks like.
    is_forgiven: bool,
}

static WAITING: SpinLock<Vec<Waiting>> = SpinLock::new(Vec::new());
/// Programs that nothing was found in, until they change.
static CLEAN: [AtomicU64; 1024] = [const { AtomicU64::new(0) }; 1024];

fn place_of(blob: &BlobId) -> (&'static AtomicU64, u64) {
    let secret = secret_of(blob) | 1;
    (&CLEAN[(secret >> 1) as usize % CLEAN.len()], secret)
}

/// Its content is going to change.
pub fn forget(blob: &BlobId) {
    let (place, secret) = place_of(blob);
    // Another one may have the place.
    let _was_there = place.compare_exchange(secret, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok();
}

/// Whether it was looked at, and nothing has changed since.
pub fn is_clean(blob: &BlobId) -> bool {
    let (place, secret) = place_of(blob);
    place.load(Ordering::Acquire) == secret
}

/// Whether somebody may still change it, through a file that is open or through their memory.
pub fn is_being_written(blob: &BlobId) -> bool {
    // In this order: an area of memory is made from a file that is open.
    OBJECT_TABLE.is_open_to_write(blob) || fs_bridge::is_written_in_memory(blob)
}

/// The end of a path: it says more than its beginning.
fn shortened(path: &[u8]) -> [u8; PATH] {
    let mut out = [0; PATH];
    let end = &path[path.len().saturating_sub(PATH)..];
    out[..end.len()].copy_from_slice(end);
    out
}

fn add(path: &[u8], blob: &BlobId, pid: u32, is_closed: bool, is_forgiven: bool) -> bool {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let mut waiting = WAITING.lock();
    if let Some(known) = waiting.iter_mut().find(|file| file.blob == *blob) {
        (known.is_closed, known.is_given, known.is_forgiven) = (is_closed, false, is_forgiven);
        return true;
    }
    if waiting.len() >= MOST {
        // One that is still open may stay so for ever.
        let Some(place) = waiting.iter().position(|file| !file.is_closed) else { return false };
        waiting.remove(place);
    }
    if waiting.try_reserve(1).is_err() {
        return false;
    }
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    waiting.push(Waiting { number, blob: *blob, pid, path: shortened(path), is_closed, is_given: false, given: None, is_forgiven });
    true
}

/// A program is about to write in it.
pub fn written(path: &[u8], blob: &BlobId, pid: u32) {
    // Nothing on a stick can be executed. What is copied from it is looked at once it is here.
    if !crate::syscall::fs_bridge::removable::is_on_a_stick(blob) {
        // In this order: an answer about what it was before does not come after this.
        add(path, blob, pid, false, false);
        forget(blob);
    }
}

/// One of those that could write in it has left.
///
/// As long as others can, the same content is not read twice: each child of a program closes all its files when it ends. The
/// last one always counts: something may have come through the memory.
pub fn closed(blob: &BlobId) {
    let is_the_last = !is_being_written(blob);
    let now = BLOB_CACHE.version(blob);
    if let Some(file) = WAITING.lock().iter_mut().find(|file| file.blob == *blob) {
        if is_the_last || now.is_none() || file.given != now {
            (file.is_closed, file.is_given) = (true, false);
        }
    }
}

pub fn removed(blob: &BlobId) {
    WAITING.lock().retain(|file| file.blob != *blob);
}

/// What is known of a program that does not come from the system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Known {
    /// Nothing was found in it.
    Clean,
    /// Nobody looks at anything: this system was made without `exo_shield`.
    Nothing,
    /// It is dangerous, or nobody could say in time.
    Refused,
    /// Somebody may still change it.
    BeingWritten,
}

/// Whether a program that does not come from the system may start. Waits until it was looked at.
pub fn may_start(path: &[u8], blob: &BlobId, pid: u32) -> Known {
    /// Enough to read the largest one.
    const LONGEST_WAIT_MS: u64 = 3000;
    if is_clean(blob) {
        return Known::Clean;
    }
    if is_being_written(blob) {
        return Known::BeingWritten;
    }
    if rights::is_in_quarantine(blob) {
        return Known::Refused;
    }
    add(path, blob, pid, true, false);
    if !wake_the_shield() {
        return Known::Nothing;
    }
    let end = now_ns() + LONGEST_WAIT_MS * 1_000_000;
    while now_ns() < end {
        if is_clean(blob) {
            return Known::Clean;
        }
        if rights::is_in_quarantine(blob) || !crate::scheduler::timer::sleep::sleep_ns(1_000_000) {
            return Known::Refused;
        }
    }
    Known::Refused
}

/// `init` has asked for the password of the administrator: the file at `path` is dangerous for `exo_shield` and not for them.
/// It is opened once the server has kept what it holds: with one more letter, it is dangerous again.
pub fn forgive(path: &[u8], pid: u32) -> Result<(), FsBridgeError> {
    // Its own name, and not where a link leads: this is what the person has read.
    let (blob, _) = fs_bridge::path_entry(path)?;
    if !rights::is_in_quarantine(&blob) {
        return Err(FsBridgeError::Invalid);
    }
    // Whoever has opened it before it was closed to everybody would change it after the answer.
    if is_being_written(&blob) {
        return Err(FsBridgeError::TextBusy);
    }
    let is_asked = add(path, &blob, pid, true, true) && wake_the_shield();
    is_asked.then_some(()).ok_or(FsBridgeError::WouldBlock)
}

/// A person asks what is in the file `fd` of the process `pid`. Its number.
pub fn ask(pid: u32, fd: u32) -> Option<u32> {
    let blob = crate::syscall::fs_bridge::file_of(pid, fd)?;
    let is_added = add(b"", &blob, pid, true, false);
    let mut waiting = WAITING.lock();
    let file = waiting.iter_mut().find(|file| is_added && file.blob == blob)?;
    file.is_given = true;
    Some(file.number)
}

// ── What `exo_shield` asks and answers ───────────────────────────────────────

/// One file to look at, as the server reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offered {
    pub number: u32,
    pub pid: u32,
    pub size: u64,
    /// Not 0: see [`forgive`].
    pub is_forgiven: u64,
    pub path: [u8; PATH],
}

/// The next file, `None` if there is none.
pub fn next() -> Option<Offered> {
    let mut waiting = WAITING.lock();
    let file = waiting.iter_mut().find(|file| file.is_closed && !file.is_given)?;
    // Taken before it is read: what changes meanwhile is something else.
    (file.is_given, file.given) = (true, BLOB_CACHE.version(&file.blob));
    let (number, pid, path, blob, is_forgiven) = (file.number, file.pid, file.path, file.blob, file.is_forgiven.into());
    drop(waiting);
    Some(Offered { number, pid, is_forgiven, size: (size_of_file(&blob).unwrap_or(0) as u64).min(LARGEST), path })
}

fn blob_of(number: u32) -> Option<BlobId> {
    WAITING.lock().iter().find(|file| file.number == number).map(|file| file.blob)
}

/// A piece of a file that was offered.
pub fn read(number: u32, at: u64, count: usize) -> Option<Vec<u8>> {
    let blob = blob_of(number)?;
    crate::syscall::fs_bridge::file_ops::read_with_memory(&blob, usize::try_from(at).ok()?, count).ok()
}

/// The server has read it all.
pub fn judged(number: u32, is_dangerous: bool) -> bool {
    let Some(blob) = blob_of(number) else { return false };
    // Asked before the list is closed: whoever opens it after this takes back what was given.
    let may_change = is_being_written(&blob);
    let mut waiting = WAITING.lock();
    // Written again in the meantime: it comes back.
    let Some(place) = waiting.iter().position(|file| file.number == number && file.is_given) else { return false };
    if may_change && !is_dangerous {
        // This says nothing of what will be there: it is read again when the last one who writes in it leaves.
        let file = &mut waiting[place];
        (file.is_closed, file.is_given, file.is_forgiven) = (false, false, false);
        return true;
    }
    let file = waiting.remove(place);
    if is_dangerous {
        drop(waiting);
        rights::put_in_quarantine(file.blob);
        return true;
    }
    // With the list closed: `written` adds the file to it, and only then says that it has changed.
    let (place, secret) = place_of(&file.blob);
    place.store(secret, Ordering::Release);
    drop(waiting);
    if file.is_forgiven {
        rights::take_out_of_quarantine(file.blob);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(i: u32) -> BlobId {
        BlobId(*blake3::hash(&[b"waiting", &i.to_le_bytes()[..]].concat()).as_bytes())
    }

    static ONE_AT_A_TIME: spin::Mutex<()> = spin::Mutex::new(());

    fn started() -> spin::MutexGuard<'static, ()> {
        let guard = ONE_AT_A_TIME.lock();
        WAITING.lock().clear();
        guard
    }

    #[test]
    fn a_file_is_offered_once_it_is_closed() {
        let _guard = started();
        written(b"/home/a", &blob(1), 70);
        assert_eq!(next(), None);
        closed(&blob(1));
        let offered = next().expect("closed");
        assert_eq!((offered.pid, &offered.path[..8]), (70, &b"/home/a\0"[..]));
        assert_eq!(next(), None);
        // Written again while it is read: what was read says nothing any more.
        written(b"/home/a", &blob(1), 70);
        assert!(!judged(offered.number, false) && !is_clean(&blob(1)));
        closed(&blob(1));
        let again = next().expect("again");
        assert!(judged(again.number, false) && is_clean(&blob(1)));
        assert!(!judged(again.number, false));
        forget(&blob(1));
        assert!(!is_clean(&blob(1)));
    }

    /// The first one to close it has written nothing yet, and the second one writes after the look.
    #[test]
    fn a_file_is_only_known_once_nobody_can_write_in_it() {
        use crate::fs::exofs::syscall::object_fd::open_flags::O_RDWR;
        let _guard = started();
        let file = blob(7000);
        written(b"/home/a", &file, 70);
        let second = OBJECT_TABLE.open(file, O_RDWR, 0, 0, 0).expect("open");
        assert_eq!(may_start(b"/home/a", &file, 70), Known::BeingWritten);
        closed(&file);
        let early = next().expect("the first one has left");
        assert!(judged(early.number, false) && !is_clean(&file));
        assert_eq!(next(), None, "it would be read again and again");
        assert!(OBJECT_TABLE.close(second));
        closed(&file);
        let late = next().expect("the last one has left");
        assert!(judged(late.number, false) && is_clean(&file));
        assert_eq!(may_start(b"/home/a", &file, 70), Known::Clean);
        // What is found is found, whoever still writes.
        written(b"/home/a", &file, 70);
        let third = OBJECT_TABLE.open(file, O_RDWR, 0, 0, 0).expect("open");
        closed(&file);
        let bad = next().expect("again");
        assert!(judged(bad.number, true) && rights::is_in_quarantine(&file) && !is_clean(&file));
        assert!(OBJECT_TABLE.close(third));
        assert_eq!(may_start(b"/home/a", &file, 70), Known::Refused);
    }

    /// A program that writes a file starts others again and again, and each of them has the file open until it ends.
    #[test]
    fn the_same_content_is_not_read_for_each_child() {
        use crate::fs::exofs::syscall::object_fd::open_flags::O_RDWR;
        let _guard = started();
        let file = blob(7002);
        BLOB_CACHE.insert_dirty(file, b"first".to_vec()).expect("insert");
        written(b"/home/a", &file, 70);
        let parent = OBJECT_TABLE.open(file, O_RDWR, 0, 0, 0).expect("open");
        let child_ends = || {
            let child = OBJECT_TABLE.open(file, O_RDWR, 0, 0, 0).expect("open");
            assert!(OBJECT_TABLE.close(child));
            closed(&file);
            next()
        };
        let first = child_ends().expect("nobody has read it");
        // While it is read, and after.
        assert_eq!(child_ends(), None);
        assert!(judged(first.number, false));
        assert_eq!(child_ends(), None);
        BLOB_CACHE.write_at(file, 0, b"other").expect("write");
        let second = child_ends().expect("it has changed");
        // Changed after it was given: it is read once more, even if the answer comes first.
        BLOB_CACHE.write_at(file, 0, b"third").expect("write");
        assert!(judged(second.number, false));
        let third = child_ends().expect("it has changed again");
        assert!(judged(third.number, false) && !is_clean(&file));
        assert!(OBJECT_TABLE.close(parent));
        closed(&file);
        assert!(judged(next().expect("the last one has left").number, false) && is_clean(&file));
        BLOB_CACHE.invalidate(&file);
    }

    #[test]
    fn the_administrator_opens_what_was_read_and_nothing_else() {
        let _guard = started();
        let file = blob(7001);
        rights::put_in_quarantine(file);
        // Somebody asks for another look: nobody has forgiven anything.
        assert!(add(b"/home/b", &file, 71, true, false));
        let asked = next().expect("asked");
        assert_eq!(asked.is_forgiven, 0);
        assert!(judged(asked.number, false) && rights::is_in_quarantine(&file));
        // Forgiven, then written before the answer: what the administrator has seen is not there any more.
        assert!(add(b"/home/b", &file, 1, true, true));
        let forgiven = next().expect("forgiven");
        assert_eq!(forgiven.is_forgiven, 1);
        written(b"/home/b", &file, 71);
        assert!(!judged(forgiven.number, false) && rights::is_in_quarantine(&file));
        closed(&file);
        let again = next().expect("written");
        assert_eq!(again.is_forgiven, 0);
        assert!(judged(again.number, false) && rights::is_in_quarantine(&file));
        // Dangerous all the same.
        assert!(add(b"/home/b", &file, 1, true, true));
        assert!(judged(next().expect("forgiven").number, true) && rights::is_in_quarantine(&file));
        assert!(add(b"/home/b", &file, 1, true, true));
        assert!(judged(next().expect("forgiven").number, false) && !rights::is_in_quarantine(&file));
    }

    #[test]
    fn a_crowd_of_open_files_does_not_keep_the_others_out() {
        let _guard = started();
        for i in 0..1000 {
            written(b"/home/open", &blob(i), 70);
        }
        assert!(add(b"/home/bad", &blob(5000), 71, true, false));
        assert_eq!(next().map(|file| file.pid), Some(71));
        assert_eq!(WAITING.lock().len(), MOST);
        WAITING.lock().clear();
    }

    #[test]
    fn a_long_path_keeps_its_end() {
        let path = [&b"/home/user/"[..], &[b'x'; 200], b"/evil.sh"].concat();
        assert!(shortened(&path).ends_with(b"/evil.sh"));
    }
}
