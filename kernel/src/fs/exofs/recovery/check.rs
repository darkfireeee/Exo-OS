//! check.rs — Looks for what is damaged on the disk, and repairs what can be.
//!
//! In turn: every directory from the root (names without a content, lists that cannot be read), every
//! content (its checksum), then the contents that no name leads to. A repair never deletes a
//! content: names found in a damaged list are kept, and what has lost its name goes to
//! `/lost+found`. A damaged file cannot be repaired: it is named, so that a copy can replace it.
//!
//! The work is done in steps: the other programs run between two of them.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::fmt::Write;

use crate::security::activity::on_disk;
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::object_id_from_blob_id;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::path::path_index::{for_each_raw_name, is_directory_list, salvage_names, PathIndex};
use crate::fs::exofs::store::{self, Store};
use crate::fs::exofs::syscall::saving::save_and_wait;
use crate::fs::exofs::syscall::{attributes, blob_names};
use crate::scheduler::sync::spinlock::SpinLock;

const KIND_DIRECTORY: u8 = 0;
const KIND_SYMLINK: u8 = 2;
/// Read in one step.
const STEP_BYTES: u64 = 4 * 1024 * 1024;
pub const LOST_AND_FOUND: &[u8] = b"/lost+found";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub contents: u64,
    pub bytes: u64,
    /// Files whose content is not the one that was saved.
    pub damaged: u64,
    /// Directory lists that could not be read as they were.
    pub damaged_lists: u64,
    /// Names that lead to nothing.
    pub empty_names: u64,
    /// Contents that no name leads to.
    pub lost: u64,
}

impl Totals {
    pub fn problems(&self) -> u64 {
        self.damaged + self.damaged_lists + self.empty_names + self.lost
    }
}

/// A check that is not finished.
pub struct Check {
    repair: bool,
    totals: Totals,
    /// Path of each content that has a name, and its kind.
    paths: BTreeMap<BlobId, (Vec<u8>, u8)>,
    /// How many names it has.
    names: BTreeMap<BlobId, u32>,
    contents: Vec<(BlobId, u64)>,
    next: usize,
}

/// One name of a directory, and the content that it leads to.
struct Name {
    name: Vec<u8>,
    object: ObjectId,
    kind: u8,
    content: Option<BlobId>,
}

fn copy_of(bytes: &[u8]) -> ExofsResult<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(bytes.len()).map_err(|_| ExofsError::NoMemory)?;
    out.extend_from_slice(bytes);
    Ok(out)
}

/// The content that a directory entry leads to. The native calls store a transformed identifier.
fn content_of(object: &ObjectId) -> Option<BlobId> {
    let blob = BlobId(object.0);
    let native = BlobId(object_id_from_blob_id(&blob).0);
    [blob, native].into_iter().find(|blob| {
        BLOB_CACHE.contains(blob) || store::has(blob) == Ok(true)
    })
}

fn join(folder: &[u8], name: &[u8]) -> ExofsResult<Vec<u8>> {
    let mut path = Vec::new();
    path.try_reserve_exact(folder.len() + 1 + name.len()).map_err(|_| ExofsError::NoMemory)?;
    path.extend_from_slice(folder);
    if !folder.ends_with(b"/") {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    Ok(path)
}

fn say(out: &mut Vec<u8>, what: &str, path: &[u8]) {
    // A name may hold anything: it must not write on the terminal of who reads this.
    let shown = path.iter().map(|&byte| if byte.is_ascii_graphic() || byte >= 0x80 || byte == b' ' { byte } else { b'?' });
    if out.try_reserve(what.len() + path.len() + 2).is_ok() {
        out.extend_from_slice(what.as_bytes());
        out.extend(shown);
        out.push(b'\n');
    }
}

struct Line<'a>(&'a mut Vec<u8>);

impl Write for Line<'_> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        self.0.try_reserve(text.len()).map_err(|_| core::fmt::Error)?;
        self.0.extend_from_slice(text.as_bytes());
        Ok(())
    }
}

impl Check {
    /// Checks every directory, and prepares the list of the contents.
    pub fn start(repair: bool, out: &mut Vec<u8>) -> ExofsResult<Self> {
        // What is only in memory would look absent.
        save_and_wait()?;
        let mut check = Self { repair, totals: Totals::default(), paths: BTreeMap::new(), names: BTreeMap::new(), contents: Vec::new(), next: 0 };
        {
            let _names = blob_names::lock_names();
            check.names.insert(blob_names::ROOT, 1);
            check.walk(blob_names::ROOT, copy_of(b"/")?, out)?;
            if repair {
                check.names.iter().for_each(|(blob, &count)| attributes::has_names(*blob, count));
            }
        }
        check.contents = Self::store()?.contents()?;
        Ok(check)
    }

    fn store() -> ExofsResult<alloc::sync::Arc<Store>> {
        store::mounted()?.ok_or(ExofsError::InvalidState)
    }

    /// Follows the names from `directory`.
    fn walk(&mut self, directory: BlobId, path: Vec<u8>, out: &mut Vec<u8>) -> ExofsResult<()> {
        let mut todo = Vec::new();
        todo.push((directory, path));
        while let Some((directory, path)) = todo.pop() {
            if self.paths.contains_key(&directory) {
                continue;
            }
            for name in self.directory(directory, &path, out)? {
                let Some(content) = name.content else { continue };
                *self.names.entry(content).or_insert(0) += 1;
                let child = join(&path, &name.name)?;
                if name.kind == KIND_DIRECTORY {
                    todo.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                    todo.push((content, child));
                } else {
                    self.paths.entry(content).or_insert((child, name.kind));
                }
            }
            self.paths.insert(directory, (path, KIND_DIRECTORY));
            store::pause();
        }
        Ok(())
    }

    /// The good names of a directory. With `repair`, its list is written again if some are not.
    fn directory(&mut self, directory: BlobId, path: &[u8], out: &mut Vec<u8>) -> ExofsResult<Vec<Name>> {
        let mut names = Vec::new();
        let mut add = |name: &[u8], object: ObjectId, kind: u8| -> ExofsResult<()> {
            names.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            names.push(Name { name: copy_of(name)?, content: content_of(&object), object, kind });
            Ok(())
        };
        let list = match blob_names::current_list(&directory) {
            Ok(list) => list,
            Err(ExofsError::NoMemory) => return Err(ExofsError::NoMemory),
            Err(_) => None,
        };
        let mut memory = Ok(());
        let is_good = list.as_ref().is_some_and(|list| {
            for_each_raw_name(list, |name, object, kind| {
                if memory.is_ok() {
                    memory = add(name, object, kind);
                }
            })
            .is_ok()
        });
        memory?;
        if !is_good {
            names.clear();
            self.totals.damaged_lists += 1;
            say(out, "damaged directory: ", path);
            let raw = Self::store()?.read_damaged(&directory)?;
            for (name, object, kind) in salvage_names(&raw, |object| content_of(object).is_some()) {
                names.push(Name { name: copy_of(name)?, content: content_of(&object), object, kind });
            }
            let _ = writeln!(Line(out), "  {} names found in it", names.len());
        }
        let mut is_changed = !is_good;
        for name in names.iter().filter(|name| name.content.is_none() && name.kind <= KIND_SYMLINK) {
            self.totals.empty_names += 1;
            is_changed = true;
            say(out, "name without a content: ", &join(path, &name.name)?);
        }
        if self.repair && is_changed {
            let mut index = PathIndex::new(ObjectId([0; 32]));
            for name in names.iter().filter(|name| name.content.is_some() || name.kind > KIND_SYMLINK) {
                match index.insert(&name.name, name.object, name.kind) {
                    // The same name twice in a damaged list: the first one is kept.
                    Ok(()) | Err(ExofsError::ObjectAlreadyExists) => {}
                    Err(error) => return Err(error),
                }
            }
            BLOB_CACHE.insert_dirty(directory, index.serialize()?)?;
        }
        Ok(names)
    }

    /// Goes on for a while. `Ok(true)` when everything has been seen.
    pub fn step(&mut self, out: &mut Vec<u8>) -> ExofsResult<bool> {
        let mut read = 0;
        let store = Self::store()?;
        while let Some(&(blob, size)) = self.contents.get(self.next) {
            if read >= STEP_BYTES {
                return Ok(false);
            }
            self.next += 1;
            read += size.max(4096);
            match store.verify(&blob) {
                Ok(true) => {
                    self.totals.contents += 1;
                    self.totals.bytes += size;
                }
                Ok(false) => {} // removed meanwhile
                Err(ExofsError::NoMemory) => return Err(ExofsError::NoMemory),
                Err(_) => match self.paths.get(&blob) {
                    // A list that has been written again is good now.
                    _ if BLOB_CACHE.is_dirty(&blob) => {}
                    Some((path, _)) => {
                        // Directories have been counted by `directory`.
                        let is_list = store.read_damaged(&blob).is_ok_and(|raw| is_directory_list(&raw));
                        if !is_list {
                            self.totals.damaged += 1;
                            say(out, "damaged file: ", path);
                        }
                    }
                    None => {
                        self.totals.damaged += 1;
                        say(out, "damaged content without a name", b"");
                    }
                },
            }
        }
        self.lost(out)?;
        if self.repair {
            save_and_wait()?;
        }
        self.summary(out);
        Ok(true)
    }

    /// Contents that no name leads to.
    fn lost(&mut self, out: &mut Vec<u8>) -> ExofsResult<()> {
        let _names = blob_names::lock_names();
        let mut lost: BTreeSet<BlobId> = BTreeSet::new();
        for &(blob, size) in &self.contents {
            let native = BlobId(object_id_from_blob_id(&blob).0);
            let is_named = self.paths.contains_key(&blob) || self.paths.contains_key(&native);
            let is_there = store::has(&blob)?;
            if is_named || !is_there || is_of_the_system(&blob) || blob_names::is_in_use(&blob) {
                continue;
            }
            if size == 0 {
                // A power cut between the content and its name: there is nothing in it.
                if self.repair {
                    blob_names::request_removal(blob);
                }
                continue;
            }
            lost.insert(blob);
        }
        // A new file may have been named since the names were read.
        let list: Vec<BlobId> = lost.iter().copied().collect();
        lost = match blob_names::without_name(&list) {
            Ok(nameless) => nameless.into_iter().collect(),
            // Without `repair`, a damaged directory hides some names.
            Err(ExofsError::NoMemory) => return Err(ExofsError::NoMemory),
            Err(_) => lost,
        };
        if lost.is_empty() {
            return Ok(());
        }
        // What is in a lost directory comes back with it.
        let mut inside: BTreeSet<BlobId> = BTreeSet::new();
        let mut folders: BTreeSet<BlobId> = BTreeSet::new();
        for blob in &lost {
            let list = Self::store()?.read_damaged(blob)?;
            // Nothing else tells what a content without a name was. A program's file has rights that say it is a
            // file; a folder of the image has none.
            if is_directory_list(&list) && !attributes::get(blob).is_some_and(|a| a.mode & crate::syscall::fs_bridge::S_IFMT == attributes::S_IFREG) {
                folders.insert(*blob);
                let _ = for_each_raw_name(&list, |_, object, _| {
                    if let Some(child) = content_of(&object).filter(|child| child != blob) {
                        inside.insert(child);
                    }
                });
            }
        }
        let mut index = PathIndex::new(ObjectId([0; 32]));
        for blob in lost.iter().filter(|blob| !inside.contains(blob)) {
            self.totals.lost += 1;
            let mut name = Vec::new();
            let _ = blob.0[..8].iter().try_for_each(|byte| write!(Line(&mut name), "{byte:02x}"));
            let path = join(LOST_AND_FOUND, &name)?;
            say(out, if self.repair { "without a name, now: " } else { "without a name: " }, if self.repair { &path } else { &name });
            index.insert(&name, ObjectId(blob.0), if folders.contains(blob) { KIND_DIRECTORY } else { 1 })?;
            if self.repair {
                attributes::has_names(*blob, 1);
            }
        }
        if self.repair && self.totals.lost != 0 {
            attach_lost(index)?;
        }
        Ok(())
    }

    fn summary(&self, out: &mut Vec<u8>) {
        let totals = &self.totals;
        let _ = writeln!(Line(out), "{} contents, {} KiB", totals.contents, totals.bytes / 1024);
        let _ = match (totals.problems(), self.repair) {
            (0, _) => writeln!(Line(out), "the disk is good"),
            (count, false) => writeln!(Line(out), "{count} problems: `exo disk repair` repairs what can be"),
            (_, true) if totals.damaged == 0 => writeln!(Line(out), "repaired"),
            (_, true) => writeln!(Line(out), "repaired, except {} damaged files: put a copy in their place", totals.damaged),
        };
    }

    #[cfg(test)]
    pub fn totals(&self) -> Totals {
        self.totals
    }
}

/// Contents that the file system keeps for itself.
fn is_of_the_system(blob: &BlobId) -> bool {
    on_disk::is_record(blob)
}

/// The files of the system image have no rights of their own, and everybody reads them.
const OF_THE_IMAGE: [&[u8]; 8] = [b"apps", b"bin", b"etc", b"lib", b"lib64", b"run", b"sbin", b"usr"];

/// The list of the rights is damaged: the files that have none any more, and that users may have written,
/// are kept for `root`. The first directories (`/home`, `/tmp`) stay as they are.
pub(crate) fn lock_files_without_rights() -> ExofsResult<()> {
    let check = Check::start(false, &mut Vec::new())?;
    for (blob, (path, kind)) in &check.paths {
        let mut parts = path.split(|&byte| byte == b'/').skip(1);
        let (Some(first), Some(_)) = (parts.next(), parts.next()) else {
            if *kind == KIND_DIRECTORY {
                continue;
            }
            attributes::lock(*blob, attributes::S_IFREG);
            continue;
        };
        if *kind != KIND_SYMLINK && !OF_THE_IMAGE.contains(&first) {
            attributes::lock(*blob, if *kind == KIND_DIRECTORY { attributes::S_IFDIR } else { attributes::S_IFREG });
        }
    }
    Ok(())
}

/// Adds the names of `found` to `/lost+found`, created if needed. The names are locked.
fn attach_lost(found: PathIndex) -> ExofsResult<()> {
    let name = &LOST_AND_FOUND[1..];
    let root = blob_names::ROOT;
    let list = blob_names::current_list(&root)?.ok_or(ExofsError::ObjectNotFound)?;
    let mut top = PathIndex::from_bytes(&list)?;
    let (folder, mut index) = match top.lookup(name) {
        Some((object, KIND_DIRECTORY)) => {
            let folder = content_of(&object).ok_or(ExofsError::ObjectNotFound)?;
            let list = blob_names::current_list(&folder)?.ok_or(ExofsError::ObjectNotFound)?;
            (folder, PathIndex::from_bytes(&list)?)
        }
        // A file has this name.
        Some(_) => return Err(ExofsError::ObjectAlreadyExists),
        None => (BlobId::from_bytes_blake3(LOST_AND_FOUND), PathIndex::new(ObjectId(root.0))),
    };
    for (name, object, kind) in found.entries() {
        match index.insert(name, object, kind) {
            Ok(()) | Err(ExofsError::ObjectAlreadyExists) => {}
            Err(error) => return Err(error),
        }
    }
    BLOB_CACHE.insert_dirty(folder, index.serialize()?)?;
    if top.lookup(name).is_none() {
        top.insert(name, ObjectId(folder.0), KIND_DIRECTORY)?;
        BLOB_CACHE.insert_dirty(root, top.serialize()?)?;
    }
    Ok(())
}

/// The check in progress: one at a time.
static CURRENT: SpinLock<Option<Check>> = SpinLock::new(None);
/// What the caller had no room for.
static UNREAD: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());

/// Same as [`run`], for a caller that takes at most `room` bytes at once.
pub fn next_text(start: Option<bool>, room: usize) -> ExofsResult<(Vec<u8>, bool)> {
    let mut text = core::mem::take(&mut *UNREAD.lock());
    if start.is_some() {
        text.clear();
        *CURRENT.lock() = None;
    }
    if text.is_empty() {
        run(start, &mut text)?;
    }
    let rest = if text.len() > room { copy_of(&text[room..])? } else { Vec::new() };
    text.truncate(room);
    let is_done = rest.is_empty() && CURRENT.lock().is_none();
    *UNREAD.lock() = rest;
    Ok((text, is_done))
}

/// Starts a check, or goes on with it. Adds what it finds to `out`, and returns `Ok(true)` at the end.
pub fn run(start: Option<bool>, out: &mut Vec<u8>) -> ExofsResult<bool> {
    let mut check = match start {
        Some(repair) => Check::start(repair, out)?,
        None => CURRENT.lock().take().ok_or(ExofsError::InvalidState)?,
    };
    let is_done = check.step(out)?;
    if !is_done {
        *CURRENT.lock() = Some(check);
    }
    Ok(is_done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::syscall::object_fd::open_flags;
    use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
    use crate::fs::exofs::tests::support::{install_mock_disk, reset_state, MockBlockDevice};
    use crate::syscall::fs_bridge::path_ops::resolution::path_entry;
    use crate::syscall::fs_bridge::{fs_close, fs_mkdir, fs_open, fs_read, fs_write};
    use alloc::sync::Arc;

    const BLOCK: usize = 4096;
    const PID: u32 = 7;

    fn content(i: usize) -> Vec<u8> {
        (0..700 * i + 1).map(|at| (at * 31 + i * 7) as u8).collect()
    }

    fn write(path: &str, bytes: &[u8]) {
        let flags = open_flags::O_CREAT | open_flags::O_TRUNC | open_flags::O_WRONLY;
        let fd = fs_open(path.as_bytes(), flags, 0o644, PID).unwrap() as u32;
        assert_eq!(fs_write(fd, bytes.as_ptr() as u64, bytes.len(), PID).unwrap(), bytes.len() as i64);
        fs_close(fd, PID).unwrap();
    }

    fn read(path: &str) -> Option<Vec<u8>> {
        let fd = fs_open(path.as_bytes(), open_flags::O_RDONLY, 0, PID).ok()? as u32;
        let mut out = alloc::vec![0; 64 * 1024];
        let size = fs_read(fd, out.as_mut_ptr() as u64, out.len(), PID);
        let _ = fs_close(fd, PID);
        out.truncate(usize::try_from(size.ok()?).ok()?);
        Some(out)
    }

    fn paths() -> Vec<alloc::string::String> {
        (0..24).map(|i| alloc::format!("/d{}/e{}/file{i}", i % 3, i % 2)).collect()
    }

    /// A disk with files in directories, saved.
    fn disk() -> Arc<MockBlockDevice> {
        let disk = install_mock_disk(BLOCK as u32, 8192);
        unsafe { crate::syscall::fs_bridge::fs_bridge_init() };
        boot_recovery_sequence().unwrap();
        for d in 0..3 {
            fs_mkdir(alloc::format!("/d{d}").as_bytes(), 0o755, PID).unwrap();
            for e in 0..2 {
                fs_mkdir(alloc::format!("/d{d}/e{e}").as_bytes(), 0o755, PID).unwrap();
            }
        }
        for (i, path) in paths().iter().enumerate() {
            write(path, &content(i));
            if i % 8 == 7 {
                save_and_wait().unwrap();
            }
        }
        save_and_wait().unwrap();
        disk
    }

    /// Starts again with only what the disk has.
    fn restart(disk: &Arc<MockBlockDevice>, bytes: &[u8]) -> ExofsResult<()> {
        let bytes = bytes.to_vec();
        reset_state();
        disk.restore_storage(&bytes);
        crate::fs::exofs::tests::support::use_disk(disk.clone());
        boot_recovery_sequence()
    }

    fn check(repair: bool) -> (Totals, alloc::string::String) {
        let mut out = Vec::new();
        let mut check = Check::start(repair, &mut out).unwrap();
        while !check.step(&mut out).unwrap() {}
        (check.totals(), alloc::string::String::from_utf8_lossy(&out).into_owned())
    }

    fn place(path: &str) -> usize {
        let blob = path_entry(path.as_bytes()).unwrap().0;
        Check::store().unwrap().first_block(&blob).unwrap() as usize * BLOCK
    }

    /// Good, or refused: never something else.
    fn good_files() -> usize {
        paths().iter().enumerate().filter(|(i, path)| match read(path) {
            Some(bytes) => {
                assert!(bytes == content(*i), "{path}: wrong content, {} bytes instead of {}", bytes.len(), content(*i).len());
                true
            }
            None => false,
        }).count()
    }

    #[test]
    fn a_good_disk_is_left_as_it_is() {
        let disk = disk();
        let before = disk.snapshot_storage();
        restart(&disk, &before).unwrap();
        let (totals, text) = check(false);
        assert_eq!(totals.problems(), 0, "{text}");
        assert!(totals.contents > 30 && text.contains("the disk is good"), "{text}");
        assert_eq!(good_files(), 24);
        reset_state();
    }

    #[test]
    fn a_damaged_file_is_named_and_a_repair_does_not_hide_it() {
        let disk = disk();
        let mut bytes = disk.snapshot_storage();
        bytes[place("/d1/e1/file7") + 100] ^= 4;
        restart(&disk, &bytes).unwrap();
        for repair in [false, true] {
            let (totals, text) = check(repair);
            assert_eq!((totals.damaged, totals.problems()), (1, 1), "{text}");
            assert!(text.contains("damaged file: /d1/e1/file7\n"), "{text}");
        }
        assert_eq!((good_files(), read("/d1/e1/file7")), (23, None));
        reset_state();
    }

    #[test]
    fn a_damaged_directory_gives_its_names_back() {
        let disk = disk();
        let bytes = disk.snapshot_storage();
        let list = place("/d0/e0");
        let blob = path_entry(b"/d0/e0").unwrap().0;
        let size = Check::store().unwrap().content(&blob).unwrap().0 as usize;
        // Everywhere in the list: its header, identifiers, lengths, names.
        for at in (0..size).step_by(3) {
            let mut bytes = bytes.clone();
            bytes[list + at] ^= 0x41;
            restart(&disk, &bytes).unwrap();
            let (totals, text) = check(false);
            assert!(totals.damaged_lists == 1 && text.contains("damaged directory: /d0/e0\n"), "{at}: {text}");
            let (_, text) = check(true);
            assert!(text.contains("repaired\n"), "{at}: {text}");
            // At most one name has changed: its content is then in /lost+found.
            let found = good_files();
            assert!(found >= 23, "{at}: {found} {text}");
            if text.contains("without a name, now: ") {
                assert_eq!(found, 23, "{at}: {text}");
            }
            let (totals, text) = check(false);
            assert_eq!(totals.problems(), 0, "{at}: {text}");
        }
        reset_state();
    }

    #[test]
    fn a_directory_that_is_gone_leaves_its_files_in_lost_and_found() {
        let disk = disk();
        let mut bytes = disk.snapshot_storage();
        let list = place("/d2");
        bytes[list..list + BLOCK].fill(0xA5);
        restart(&disk, &bytes).unwrap();
        let (totals, text) = check(true);
        assert_eq!((totals.damaged_lists, totals.lost), (1, 2), "the two directories inside: {text}");
        assert_eq!(good_files(), 16);
        let found: usize = text.lines().filter_map(|line| line.strip_prefix("without a name, now: ")).map(|folder| {
            (0..24).filter(|i| read(&alloc::format!("{folder}/file{i}")).is_some_and(|bytes| bytes == content(*i))).count()
        }).sum();
        assert_eq!(found, 8, "{text}");
        // And they stay after a restart.
        save_and_wait().unwrap();
        let bytes = disk.snapshot_storage();
        restart(&disk, &bytes).unwrap();
        assert_eq!(check(false).0.problems(), 0);
        reset_state();
    }

    /// A file that a program has made look like a list of names comes back as a file.
    #[test]
    fn a_lost_file_that_looks_like_a_list_is_not_a_folder() {
        let disk = disk();
        let mut list = PathIndex::new(ObjectId([0; 32]));
        let target = path_entry(b"/d0/e0/file0").unwrap().0;
        list.insert(b"door", ObjectId(target.0), 1).unwrap();
        let fake = list.serialize().unwrap();
        write("/d2/fake", &fake);
        save_and_wait().unwrap();
        let mut bytes = disk.snapshot_storage();
        let at = place("/d2");
        bytes[at..at + BLOCK].fill(0xA5);
        restart(&disk, &bytes).unwrap();
        let (totals, text) = check(true);
        assert_eq!(totals.lost, 3, "the two directories and the file: {text}");
        let found = text.lines().filter_map(|line| line.strip_prefix("without a name, now: ")).filter(|path| {
            path_entry(alloc::format!("{path}/door").as_bytes()).is_ok()
        });
        assert_eq!(found.count(), 0, "{text}");
        reset_state();
    }

    #[test]
    fn a_name_without_a_content_is_removed() {
        let disk = disk();
        let blob = path_entry(b"/d1/e0/file4").unwrap().0;
        BLOB_CACHE.invalidate(&blob);
        Check::store().unwrap().save(&store::Save { gone: &[blob], ..Default::default() }).unwrap();
        let (totals, text) = check(false);
        assert_eq!((totals.empty_names, totals.problems()), (1, 1), "{text}");
        assert!(text.contains("name without a content: /d1/e0/file4\n"), "{text}");
        check(true);
        assert_eq!(check(false).0.problems(), 0);
        assert!(path_entry(b"/d1/e0/file4").is_err());
        assert_eq!(good_files(), 23);
        drop(disk);
        reset_state();
    }

    /// The blocks of a checkpoint or of a log: where the store says what the disk has.
    fn lists(disk: &Arc<MockBlockDevice>) -> [Vec<usize>; 2] {
        Check::store().unwrap().tidy_now().unwrap();
        let places = Check::store().unwrap().list_places();
        assert!(places[0].iter().chain(&places[1]).all(|&place| place < disk.snapshot_storage().len() / BLOCK));
        places
    }

    /// One bad copy of anything is nothing. The other one is read, and nobody sees a difference.
    #[test]
    fn one_damaged_copy_of_the_lists_loses_nothing() {
        let disk = disk();
        let [first, second] = lists(&disk);
        let bytes = disk.snapshot_storage();
        for places in [&first, &second] {
            let mut bytes = bytes.clone();
            places.iter().for_each(|&place| bytes[place * BLOCK + 77] ^= 0x10);
            assert_eq!(restart(&disk, &bytes), Ok(()));
            assert_eq!(good_files(), 24);
            let (totals, text) = check(false);
            assert_eq!(totals.problems(), 0, "{text}");
        }
        reset_state();
    }

    /// Both copies of a part of the lists are lost. What it said is lost too, and nothing else: files whose names are still
    /// there, contents whose names are not, and nobody reads more than before.
    #[test]
    fn both_copies_damaged_and_private_files_stay_private() {
        use attributes::{get, READ, WRITE};
        let disk = disk();
        let blob = |path: &str| path_entry(path.as_bytes()).map(|entry| entry.0);
        fs_mkdir(b"/bin", 0o755, PID).unwrap();
        write("/bin/tool", b"of the image");
        attributes::forget(&blob("/bin/tool").unwrap());
        for (i, path) in paths().iter().enumerate() {
            let mode = 0o100_000 | if i % 2 == 0 { 0o600 } else { 0o664 };
            attributes::update(blob(path).unwrap(), |a| *a = attributes::Attributes { mode, uid: 1000 + i as u32, gid: 50, ..Default::default() });
        }
        save_and_wait().unwrap();
        let [first, second] = lists(&disk);
        let bytes = disk.snapshot_storage();
        let mut lost = 0;
        // The first block is a copy of the root.
        for index in 1..first.len() {
            let mut bytes = bytes.clone();
            bytes[first[index] * BLOCK + 500] ^= 0x3F;
            bytes[second[index] * BLOCK + 900] ^= 0x3F;
            assert_eq!(restart(&disk, &bytes), Ok(()));
            for (i, path) in paths().iter().enumerate() {
                let Ok(blob) = blob(path) else { continue };
                let rights = get(&blob).unwrap();
                let owner = 1000 + i as u32;
                if rights.uid == owner {
                    // Its record was not in the part that is lost.
                    assert_eq!(rights.mode & 0o7777, if i % 2 == 0 { 0o600 } else { 0o664 }, "{index} {path}");
                } else {
                    lost += 1;
                    assert!(!rights.permits(owner, 50, READ) && !rights.permits(owner + 1, 50, WRITE) && rights.permits(0, 0, READ | WRITE), "{index} {path}");
                }
            }
            good_files();
            // Repaired at the start: the next one finds nothing wrong, and new files do not take the place of the others.
            save_and_wait().unwrap();
            let before = good_files();
            write("/new", &content(20));
            save_and_wait().unwrap();
            let now = disk.snapshot_storage();
            restart(&disk, &now).unwrap();
            let (totals, text) = check(false);
            assert_eq!(totals.problems(), 0, "{index}: {text}");
            assert!(good_files() == before && read("/new").unwrap() == content(20), "{index}");
        }
        assert!(lost > 5, "{lost} records were lost");
        reset_state();
    }

    /// A file with two names loses its record, then a name: its content is still there under the other one.
    #[test]
    fn a_file_whose_names_nobody_counts_any_more_is_not_lost() {
        use crate::syscall::fs_bridge::{fs_link, fs_unlink};
        let disk = disk();
        fs_link(b"/d0/e0/file0", b"/d1/second", PID).unwrap();
        save_and_wait().unwrap();
        let blob = path_entry(b"/d1/second").unwrap().0;
        assert_eq!(attributes::names(&blob), Some(2));
        attributes::forget(&blob);
        attributes::lock(blob, attributes::S_IFREG);
        save_and_wait().unwrap();
        let bytes = disk.snapshot_storage();
        for is_repaired in [false, true] {
            restart(&disk, &bytes).unwrap();
            assert_eq!(attributes::names(&blob), None);
            if is_repaired {
                check(true);
                assert_eq!(attributes::names(&blob), Some(2));
            }
            fs_unlink(b"/d0/e0/file0", PID).unwrap();
            save_and_wait().unwrap();
            assert_eq!((read("/d1/second"), attributes::names(&blob)), (Some(content(0)), Some(1)));
            fs_unlink(b"/d1/second", PID).unwrap();
            save_and_wait().unwrap();
            assert_eq!(store::has(&blob), Ok(false));
        }
        reset_state();
    }

    /// It could be the disk of a newer system.
    #[test]
    fn a_disk_of_another_version_is_not_touched() {
        let disk = disk();
        let mut bytes = disk.snapshot_storage();
        // No root that this system knows, and a mark of another version.
        for place in 8..24 {
            bytes[place * BLOCK..][..8].copy_from_slice(b"EXOFS4RT");
        }
        for mark in [64, 128, 192] {
            bytes[mark * BLOCK + 72..][..8].copy_from_slice(b"EXOFS4MK");
        }
        for place in lists(&disk).iter().flatten() {
            bytes[place * BLOCK] ^= 1;
        }
        assert!(restart(&disk, &bytes).is_err());
        assert!(save_and_wait().is_err());
        assert!(disk.snapshot_storage() == bytes);
        reset_state();
    }
}
