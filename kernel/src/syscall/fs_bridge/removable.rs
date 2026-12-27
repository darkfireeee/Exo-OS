//! # syscall/fs_bridge/removable.rs — Files of sticks: `/mnt/usb`, `/mnt/usb2`…
//!
//! `usb_server` reads and writes them, and the kernel never relies on what a stick contains: it passes
//! paths, bytes and names, and counts what programs do with them (`security/activity`). A file is known by its path and by the number of its volume, so that a file
//! opened on a stick is never looked for on the next one.
//!
//! Nothing here can be executed, nor mapped in memory. The files belong to `root`; the others read them.

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::fd::{close_object_handle_with_cleanup, fd_table_flags, install_process_fd, process_has_fd_table};
use super::path_ops::{check_fs_mutation_access, resolve_path_with_symlinks};
use super::special::{is_pseudo_blob, next_pseudo_blob};
use super::types::{
    blocks_for_size, dirent_type_from_kind, errno_to_fs_error, exofs_to_bridge_error, inode_from_blob_id, statfs_snapshot,
    FsBridgeError, LinuxStat, LinuxStatFs, LinuxTimespec, DIRENT64_HEADER_SIZE, O_CLOEXEC, PATH_INDEX_KIND_DIR,
    PATH_INDEX_KIND_FILE, PSEUDO_REMOVABLE_TAG, STAT_BLOCK_SIZE, S_IFDIR, S_IFMT, S_IFREG,
};
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, ObjectFdEntry, OBJECT_TABLE};
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::activity;
use crate::security::capability::files;
use crate::syscall::server_window::{ServerWindow, WindowLock};
use crate::syscall::validation::copy_to_user;
use exo_abi::errno::{EIO, ENODEV};
use exo_wire::files::*;

/// Where the volumes are: in a directory of ExoFS, that has nothing with these names.
const PARENT: &[u8] = b"mnt";
const NAMES: [&[u8]; 4] = [b"usb", b"usb2", b"usb3", b"usb4"];

#[derive(Clone, Copy)]
struct Volume {
    number: u64,
    server: u32,
    window: ServerWindow,
}

static VOLUMES: SpinLock<[Option<Volume>; NAMES.len()]> = SpinLock::new([None; NAMES.len()]);
/// Volumes that are there: without any, no path costs anything more.
static COUNT: AtomicUsize = AtomicUsize::new(0);
static WINDOW: WindowLock = WindowLock::new();

/// A file or a directory of a volume, that may not exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    index: usize,
    volume: u64,
    /// From the root of the volume, without a `/` first. Empty: the root.
    path: Vec<u8>,
}

/// The files that are open. Their number is in the table of ExoFS, as for sockets.
static OPEN: SpinLock<Vec<(BlobId, Place, bool)>> = SpinLock::new(Vec::new());

fn change_volumes(change: impl FnOnce(&mut [Option<Volume>; NAMES.len()])) {
    let mut volumes = VOLUMES.lock();
    change(&mut volumes);
    COUNT.store(volumes.iter().flatten().count(), Ordering::Release);
}

/// `volume_set(number, window, size)`: the caller has a new volume. Without a window: it is gone.
/// Returns its place in [`NAMES`]. Only for `usb_server`.
pub fn volume_set(number: u64, window: u64, size: u64, pid: u32) -> Result<i64, FsBridgeError> {
    let class = crate::security::service_class_of(crate::process::core::pid::Pid(pid));
    if class != crate::security::ServiceClass::UsbServer {
        return Err(FsBridgeError::OpNotPermitted);
    }
    let mut result = Err(FsBridgeError::NoSpace);
    if window == 0 {
        change_volumes(|volumes| {
            for volume in volumes.iter_mut().filter(|volume| volume.is_some_and(|volume| (volume.number, volume.server) == (number, pid))) {
                *volume = None;
                result = Ok(0);
            }
        });
        return result;
    }
    if number == 0 || size != FILES_WINDOW_SIZE as u64 {
        return Err(FsBridgeError::Invalid);
    }
    let window = ServerWindow::new(pid, window, FILES_WINDOW_SIZE).filter(ServerWindow::is_ready).ok_or(FsBridgeError::Fault)?;
    change_volumes(|volumes| {
        if volumes.iter().flatten().any(|volume| volume.number == number) {
            result = Err(FsBridgeError::Exists);
        } else if let Some(index) = volumes.iter().position(Option::is_none) {
            volumes[index] = Some(Volume { number, server: pid, window });
            result = Ok(index as i64);
        }
    });
    result
}

/// `usb_server` starts again: it does not know the volumes of before.
pub fn server_started() {
    change_volumes(|volumes| *volumes = [None; NAMES.len()]);
}

/// The volume at `/<parent>/<name>`.
fn volume_named(parent: &[u8], name: &[u8]) -> Option<(usize, u64)> {
    if COUNT.load(Ordering::Acquire) == 0 || parent != PARENT {
        return None;
    }
    let index = NAMES.iter().position(|known| *known == name)?;
    VOLUMES.lock()[index].map(|volume| (index, volume.number))
}

/// True for a path that goes into a volume, or to its root: links stop there.
pub(super) fn is_mount_point(parent: &[u8], name: &[u8]) -> bool {
    volume_named(parent, name).is_some()
}

/// Names of the volumes, to be shown in the directory that has them.
pub(super) fn names_in(directory: &[u8]) -> impl Iterator<Item = &'static [u8]> {
    let is_parent = directory.strip_prefix(b"/") == Some(PARENT);
    let volumes = VOLUMES.lock().map(|volume| volume.is_some() && is_parent);
    NAMES.into_iter().zip(volumes).filter(|(_, is_there)| *is_there).map(|(name, _)| name)
}

/// What a path leads to, if it is on a volume.
pub(super) fn find(path: &[u8], follow: bool) -> Option<Place> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    let resolved = resolve_path_with_symlinks(path, follow, true).ok()?;
    let mut parts = resolved.strip_prefix(b"/")?.splitn(3, |&byte| byte == b'/');
    let (index, volume) = volume_named(parts.next()?, parts.next()?)?;
    let mut inside = Vec::new();
    inside.try_reserve_exact(resolved.len()).ok()?;
    inside.extend_from_slice(parts.next().unwrap_or_default());
    Some(Place { index, volume, path: inside })
}

impl Place {
    /// The path that programs use.
    pub(super) fn full_path(&self) -> Vec<u8> {
        let slash: &[u8] = if self.is_root() { b"" } else { b"/" };
        [b"/", PARENT, b"/", NAMES[self.index], slash, &self.path].concat()
    }

    fn is_root(&self) -> bool {
        self.path.is_empty()
    }
}

/// Questions and answers for one volume. The window is ours as long as this lives.
struct Talk {
    volume: Volume,
    _window: crate::syscall::server_window::WindowGuard<'static>,
}

/// The stick has been pulled out, or its server has died.
const GONE: FsBridgeError = FsBridgeError::Errno(ENODEV as i16);

impl Talk {
    fn with(number: u64) -> Result<Self, FsBridgeError> {
        let guard = WINDOW.lock().map_err(errno_to_fs_error)?;
        let volume = VOLUMES.lock().iter().flatten().find(|volume| volume.number == number).copied();
        Ok(Self { volume: volume.ok_or(GONE)?, _window: guard })
    }

    fn ask(&self, mut request: FilesRequest, path: &[u8], other: &[u8]) -> Result<FilesReply, FsBridgeError> {
        if path.len() + other.len() > FILES_PATH_ROOM {
            return Err(FsBridgeError::BadPath);
        }
        self.volume.window.write(0, path).map_err(|_| GONE)?;
        self.volume.window.write(path.len(), other).map_err(|_| GONE)?;
        request.volume = self.volume.number;
        request.now = (crate::scheduler::timer::clock::realtime_ns() / 1_000_000_000) as i64;
        (request.path, request.other) = (path.len() as u16, other.len() as u16);
        let endpoint = crate::ipc::endpoint::lookup_endpoint(b"usb_server").ok_or(GONE)?;
        // SAFETY: a structure of integers without padding, read as bytes.
        let bytes = unsafe { core::slice::from_raw_parts((&raw const request).cast::<u8>(), size_of::<FilesRequest>()) };
        let mut answer = [0u8; size_of::<FilesReply>()];
        let got = crate::ipc::rpc::call_raw_for_pids(endpoint, 0, self.volume.server, bytes, &mut answer).map_err(|_| GONE)?;
        if got != answer.len() {
            return Err(FsBridgeError::Errno(EIO as i16));
        }
        // SAFETY: as many bytes as the structure has, and any value of them is good.
        let reply = unsafe { answer.as_ptr().cast::<FilesReply>().read_unaligned() };
        if reply.status < 0 { Err(errno_to_fs_error(reply.status)) } else { Ok(reply) }
    }
}

fn ask(place: &Place, request: FilesRequest, other: &[u8]) -> Result<FilesReply, FsBridgeError> {
    Talk::with(place.volume)?.ask(request, &place.path, other)
}

fn question(operation: u32) -> FilesRequest {
    FilesRequest { operation, ..FilesRequest::default() }
}

/// Changing a stick is for whoever sits at the console, where it is plugged in, and for `root`. Not for a program that has
/// given up its rights.
fn check_change(pid: u32) -> Result<(), FsBridgeError> {
    check_fs_mutation_access(b"/mnt", pid)?;
    if super::rights::is_user_or_root(pid, crate::security::console_user()) { Ok(()) } else { Err(FsBridgeError::PermDenied) }
}

fn stat_of(place: &Place, about: &FilesReply) -> LinuxStat {
    let is_directory = about.flags & FILES_IS_DIRECTORY != 0;
    let rights = match (is_directory, about.flags & FILES_IS_READ_ONLY != 0) {
        (true, _) => S_IFDIR | 0o755,
        (false, true) => S_IFREG | 0o444,
        (false, false) => S_IFREG | 0o644,
    };
    let time = LinuxTimespec { tv_sec: about.modified, tv_nsec: 0 };
    LinuxStat {
        st_dev: 0x800 + place.index as u64,
        st_ino: about.id,
        st_nlink: 1,
        st_mode: rights,
        st_uid: crate::security::console_user(),
        st_gid: crate::security::console_user(),
        st_size: about.size as i64,
        st_blksize: STAT_BLOCK_SIZE,
        st_blocks: blocks_for_size(about.size),
        st_atim: time,
        st_mtim: time,
        st_ctim: time,
        ..LinuxStat::default()
    }
}

// ── Paths ────────────────────────────────────────────────────────────────────

pub(super) fn stat(place: &Place) -> Result<LinuxStat, FsBridgeError> {
    ask(place, question(FILES_STAT), b"").map(|about| stat_of(place, &about))
}

pub(super) fn access(place: &Place, mode: u32, pid: u32) -> Result<i64, FsBridgeError> {
    let stat = stat(place)?;
    let is_directory = stat.st_mode & S_IFMT == S_IFDIR;
    if mode & 1 != 0 && !is_directory || mode & 2 != 0 && stat.st_mode & 0o200 == 0 {
        return Err(FsBridgeError::PermDenied);
    }
    if mode & 2 != 0 {
        check_change(pid)?;
    }
    Ok(0)
}

pub(super) fn open(place: Place, flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    const O_DIRECTORY: u32 = 0x0001_0000;
    let kept = flags & !O_CLOEXEC;
    if !open_flags::validate(kept) {
        return Err(FsBridgeError::Invalid);
    }
    let (writes, creates) = (open_flags::can_write(kept), kept & open_flags::O_CREAT != 0);
    if writes || creates || kept & open_flags::O_TRUNC != 0 {
        check_change(pid)?;
    }
    let (about, is_new) = match ask(&place, question(FILES_STAT), b"") {
        Err(FsBridgeError::NotFound) if creates => {
            files::check(pid, &place.full_path(), None, files::MAKE)?;
            ask(&place, question(FILES_CREATE), b"")?;
            (FilesReply::default(), true)
        }
        about => (about?, false),
    };
    let is_directory = about.flags & FILES_IS_DIRECTORY != 0;
    if creates && !is_new && kept & open_flags::O_EXCL != 0 {
        return Err(FsBridgeError::Exists);
    }
    if is_directory && (writes || creates) {
        return Err(FsBridgeError::IsDir);
    }
    if !is_directory && flags & O_DIRECTORY != 0 {
        return Err(FsBridgeError::NotDir);
    }
    if writes && about.flags & FILES_IS_READ_ONLY != 0 {
        return Err(FsBridgeError::PermDenied);
    }
    if is_new {
        files::made(pid, &watch(&place));
    } else {
        let changes = writes || kept & open_flags::O_TRUNC != 0;
        files::check(pid, &place.full_path(), Some(&watch(&place)), files::wanted(open_flags::can_read(kept), changes))?;
    }
    let was = if is_directory { None } else { opening(&place, is_new, open_flags::can_read(kept), writes, pid) };
    if kept & open_flags::O_TRUNC != 0 && about.size != 0 {
        if !writes {
            return Err(FsBridgeError::Invalid);
        }
        ask(&place, question(FILES_SET_SIZE), b"")?;
    }
    let blob = next_pseudo_blob(PSEUDO_REMOVABLE_TAG);
    {
        let mut open = OPEN.lock();
        open.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
        open.push((blob, place, is_directory));
    }
    let handle = match OBJECT_TABLE.open(blob, kept, 0, 0, pid as u64) {
        Ok(handle) => handle,
        Err(error) => {
            closed(&blob);
            return Err(exofs_to_bridge_error(error));
        }
    };
    if let Some(was) = was {
        OBJECT_TABLE.set_was(handle, was.as_number()).map_err(exofs_to_bridge_error)?;
    }
    match install_process_fd(pid, handle as u64, fd_table_flags(flags, kept)) {
        Some(fd) => Ok(fd as i64),
        None if process_has_fd_table(pid) => {
            close_object_handle_with_cleanup(handle);
            Err(FsBridgeError::TooManyFds)
        }
        None => Ok(handle as i64),
    }
}

/// Nobody has this file open any more.
pub(super) fn closed(blob: &BlobId) {
    OPEN.lock().retain(|(open, ..)| open != blob);
}

pub(super) fn create_directory(place: &Place, pid: u32) -> Result<i64, FsBridgeError> {
    check_change(pid)?;
    files::check(pid, &place.full_path(), None, files::MAKE)?;
    ask(place, FilesRequest { offset: 1, ..question(FILES_CREATE) }, b"")?;
    files::made(pid, &watch(place));
    Ok(0)
}

pub(super) fn remove(place: &Place, is_directory: bool, pid: u32) -> Result<i64, FsBridgeError> {
    check_change(pid)?;
    if place.is_root() {
        return Err(FsBridgeError::Errno(exo_abi::errno::EBUSY as i16));
    }
    files::check(pid, &place.full_path(), Some(&watch(place)), files::CHANGE)?;
    if !is_directory {
        activity::removing(&place.full_path(), &watch(place), pid);
    }
    ask(place, FilesRequest { offset: is_directory.into(), ..question(FILES_REMOVE) }, b"")?;
    files::gone(&watch(place));
    Ok(0)
}

/// `None`: neither path is on a volume.
pub(super) fn rename(old: &[u8], new: &[u8], pid: u32) -> Option<Result<i64, FsBridgeError>> {
    Some(match (find(old, false), find(new, false)) {
        (None, None) => return None,
        (Some(old), Some(new)) if old.volume == new.volume => check_change(pid).and_then(|()| {
            if old.is_root() || new.is_root() {
                return Err(FsBridgeError::Errno(exo_abi::errno::EBUSY as i16));
            }
            let is_file = stat(&old)?.st_mode & S_IFMT == S_IFREG;
            let replaced = stat(&new).is_ok().then(|| watch(&new));
            files::check(pid, &old.full_path(), Some(&watch(&old)), files::CHANGE)?;
            files::check(pid, &new.full_path(), replaced.as_ref(), if replaced.is_some() { files::CHANGE } else { files::MAKE })?;
            if is_file {
                activity::renaming(&old.full_path(), &new.full_path(), &watch(&old), replaced.as_ref(), pid);
            }
            ask(&old, question(FILES_RENAME), &new.path)?;
            files::has_moved(pid, &watch(&old), &watch(&new));
            if is_file {
                activity::has_another_name(&watch(&old), &watch(&new), pid);
            }
            Ok(0)
        }),
        // Programs then copy it, and remove it.
        _ => Err(FsBridgeError::Errno(exo_abi::errno::EXDEV as i16)),
    })
}

/// These formats have no rights, no owner and no exact dates. Accepted, as Linux can be told to do:
/// programs that copy files would stop there.
pub(super) fn keep_rights(place: &Place) -> Result<i64, FsBridgeError> {
    stat(place).map(|_| 0)
}

pub(super) fn set_size(place: &Place, size: u64, pid: u32) -> Result<i64, FsBridgeError> {
    check_change(pid)?;
    files::check(pid, &place.full_path(), Some(&watch(place)), files::CHANGE)?;
    let was = opening(place, false, false, true, pid);
    let done = ask(place, FilesRequest { offset: size, ..question(FILES_SET_SIZE) }, b"").map(|_| 0);
    if let Some(was) = was {
        activity::closed(&watch(place), was, pid);
    }
    done
}

pub(super) fn space(place: &Place) -> Result<LinuxStatFs, FsBridgeError> {
    const MSDOS: u64 = 0x4D44;
    let space = ask(place, question(FILES_SPACE), b"")?;
    let block = STAT_BLOCK_SIZE as u64;
    let free = space.modified.max(0) as u64 / block;
    Ok(LinuxStatFs { f_type: MSDOS, f_blocks: space.size / block, f_bfree: free, f_bavail: free, f_files: 0, f_ffree: 0, f_fsid: [place.index as i32 + 1, 0], ..statfs_snapshot() })
}

/// Everything that programs have written is on the sticks.
pub(super) fn sync_all() -> Result<(), FsBridgeError> {
    let volumes = *VOLUMES.lock();
    let mut result = Ok(());
    for volume in volumes.iter().flatten() {
        let synced = Talk::with(volume.number).and_then(|talk| talk.ask(question(FILES_SYNC), b"", b""));
        result = result.and(synced.map(|_| ()));
    }
    result
}

// ── What programs do with them ───────────────────────────────────────────────

/// Files that `security/activity` may ask about, the last ones: it only has their number.
static WATCHED: SpinLock<Vec<(BlobId, Place)>> = SpinLock::new(Vec::new());

/// The number of a file, always the same one as long as it has this name. These volumes do not tell capital letters from others.
fn watch(place: &Place) -> BlobId {
    const MOST: usize = 512;
    let name = alloc::string::String::from_utf8_lossy(&place.path).to_uppercase();
    let hash = blake3::Hasher::new().update(&place.volume.to_le_bytes()).update(name.as_bytes()).finalize();
    let mut bytes = *hash.as_bytes();
    bytes[..4].copy_from_slice(&[PSEUDO_REMOVABLE_TAG, b'E', b'X', b'O']);
    let number = BlobId(bytes);
    let mut watched = WATCHED.lock();
    if !watched.iter().any(|(known, _)| *known == number) {
        if watched.len() >= MOST {
            watched.remove(0);
        }
        if watched.try_reserve(1).is_ok() {
            watched.push((number, place.clone()));
        }
    }
    number
}

fn watched(number: &BlobId) -> Option<Place> {
    WATCHED.lock().iter().find(|(known, _)| known == number).map(|(_, place)| place.clone())
}

fn opening(place: &Place, is_new: bool, reads: bool, writes: bool, pid: u32) -> Option<activity::shape::Shape> {
    let (path, number) = (place.full_path(), watch(place));
    let was = activity::opening(&path, (!is_new).then_some(&number), reads, writes, pid);
    if is_new {
        activity::made(&path, &number, pid);
    }
    was
}

/// Where a path leads, if it is on a volume, with what is there: its number, and whether it is a folder.
pub fn entry(path: &[u8]) -> Option<(Vec<u8>, Option<(BlobId, bool)>)> {
    let place = find(path, true)?;
    let there = stat(&place).ok().map(|stat| (watch(&place), stat.st_mode & S_IFMT == S_IFDIR));
    Some((place.full_path(), there))
}

/// True for a file of a stick, open or not.
pub fn is_on_a_stick(blob: &BlobId) -> bool {
    is_pseudo_blob(blob, PSEUDO_REMOVABLE_TAG)
}

/// The number that `watch` gives to an open file.
pub fn number_of(blob: &BlobId) -> Option<BlobId> {
    opened(blob).map(|(place, _)| watch(&place))
}

/// Whether somebody else than the descriptor that is being closed can write in it.
pub fn is_open(number: &BlobId) -> bool {
    let Some(place) = watched(number) else { return false };
    OPEN.lock().iter().filter(|(_, open, _)| *open == place).count() > 1
}

pub fn size_of_watched(number: &BlobId) -> Option<usize> {
    let stat = stat(&watched(number)?).ok()?;
    (stat.st_mode & S_IFMT == S_IFREG).then_some(stat.st_size as usize)
}

/// Some bytes of it, for the kernel itself.
pub fn read_watched(number: &BlobId, at: usize, count: usize) -> Option<Vec<u8>> {
    let place = watched(number)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(count).ok()?;
    while bytes.len() < count {
        let part = (count - bytes.len()).min(FILES_DATA_ROOM);
        let talk = Talk::with(place.volume).ok()?;
        let request = FilesRequest { offset: (at + bytes.len()) as u64, size: part as u32, ..question(FILES_READ) };
        let got = (talk.ask(request, &place.path, b"").ok()?.size as usize).min(part);
        if got == 0 {
            break;
        }
        let start = bytes.len();
        bytes.resize(start + got, 0);
        talk.volume.window.read(FILES_PATH_ROOM, &mut bytes[start..]).ok()?;
    }
    Some(bytes)
}

/// `path_ops::give_back`, on a stick: these volumes have neither owners nor levels.
pub(super) fn give_back(place: &Place, former: &BlobId, bytes: &[u8], is_theirs: impl Fn(&BlobId) -> bool) -> Result<bool, FsBridgeError> {
    let number = watch(place);
    match stat(place) {
        Ok(stat) if stat.st_mode & S_IFMT != S_IFREG || number != *former && !is_theirs(&number) => return Err(FsBridgeError::Exists),
        Ok(stat) if stat.st_size as usize == bytes.len() && read_watched(&number, 0, bytes.len()).as_deref() == Some(bytes) => return Ok(false),
        Ok(_) => ask(place, question(FILES_SET_SIZE), b"")?,
        Err(FsBridgeError::NotFound) => ask(place, question(FILES_CREATE), b"")?,
        Err(error) => return Err(error),
    };
    for (i, part) in bytes.chunks(FILES_DATA_ROOM).enumerate() {
        let talk = Talk::with(place.volume)?;
        talk.volume.window.write(FILES_PATH_ROOM, part).map_err(errno_to_fs_error)?;
        talk.ask(FilesRequest { offset: (i * FILES_DATA_ROOM) as u64, size: part.len() as u32, ..question(FILES_WRITE) }, &place.path, b"")?;
    }
    Ok(true)
}

// ── Open files ───────────────────────────────────────────────────────────────

/// The file of a volume that a descriptor leads to, and whether it is a directory.
pub(super) fn opened(blob: &BlobId) -> Option<(Place, bool)> {
    if !is_pseudo_blob(blob, PSEUDO_REMOVABLE_TAG) {
        return None;
    }
    OPEN.lock().iter().find(|(open, ..)| open == blob).map(|(_, place, is_directory)| (place.clone(), *is_directory))
}

/// `at`: read there, and leave the cursor where it is.
pub(super) fn read(place: &Place, handle: u32, entry: &ObjectFdEntry, to: u64, count: usize, at: Option<u64>) -> Result<i64, FsBridgeError> {
    if !entry.can_read() {
        return Err(FsBridgeError::BadFd);
    }
    let start = at.unwrap_or(entry.cursor);
    let mut done = 0;
    while done < count {
        let part = (count - done).min(FILES_DATA_ROOM);
        let talk = Talk::with(place.volume)?;
        let request = FilesRequest { offset: start.saturating_add(done as u64), size: part as u32, ..question(FILES_READ) };
        let got = match talk.ask(request, &place.path, b"") {
            Ok(reply) => (reply.size as usize).min(part),
            Err(_) if done > 0 => break,
            Err(error) => return Err(error),
        };
        talk.volume.window.read_to_user(FILES_PATH_ROOM, to.saturating_add(done as u64), got).map_err(errno_to_fs_error)?;
        done += got;
        if got < part {
            break;
        }
    }
    if at.is_none() {
        OBJECT_TABLE.advance_cursor(handle, done as u64).map_err(exofs_to_bridge_error)?;
    }
    Ok(done as i64)
}

pub(super) fn write(place: &Place, handle: u32, entry: &ObjectFdEntry, from: u64, count: usize, at: Option<u64>) -> Result<i64, FsBridgeError> {
    if !entry.can_write() {
        return Err(FsBridgeError::BadFd);
    }
    let start = match at {
        Some(at) => at,
        None if entry.flags & open_flags::O_APPEND != 0 => ask(place, question(FILES_STAT), b"")?.size,
        None => entry.cursor,
    };
    let mut done = 0;
    while done < count {
        let part = (count - done).min(FILES_DATA_ROOM);
        let talk = Talk::with(place.volume)?;
        talk.volume.window.write_from_user(FILES_PATH_ROOM, from.saturating_add(done as u64), part).map_err(errno_to_fs_error)?;
        let request = FilesRequest { offset: start.saturating_add(done as u64), size: part as u32, ..question(FILES_WRITE) };
        match talk.ask(request, &place.path, b"") {
            Ok(_) => done += part,
            Err(_) if done > 0 => break,
            Err(error) => return Err(error),
        }
    }
    if at.is_none() {
        OBJECT_TABLE.set_cursor(handle, start.saturating_add(done as u64)).map_err(exofs_to_bridge_error)?;
    }
    Ok(done as i64)
}

pub(super) fn sync(place: &Place) -> Result<i64, FsBridgeError> {
    ask(place, question(FILES_SYNC), b"").map(|_| 0)
}

/// Writes an entry of `getdents64` at `to`. `None`: it does not fit in `room`.
pub(super) fn put_name(to: u64, room: usize, name: &[u8], kind: u8, number: u64, next: u64) -> Result<Option<usize>, FsBridgeError> {
    let size = (DIRENT64_HEADER_SIZE + name.len() + 1).next_multiple_of(8);
    if size > room {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(|_| FsBridgeError::NoMemory)?;
    bytes.extend_from_slice(&number.to_le_bytes());
    bytes.extend_from_slice(&next.to_le_bytes());
    bytes.extend_from_slice(&(size as u16).to_le_bytes());
    bytes.push(dirent_type_from_kind(kind));
    bytes.extend_from_slice(name);
    bytes.resize(size, 0);
    copy_to_user(to as *mut u8, bytes.as_ptr(), size).map_err(|_| FsBridgeError::Fault)?;
    Ok(Some(size))
}

pub(super) fn list(place: &Place, handle: u32, entry: &ObjectFdEntry, to: u64, room: usize) -> Result<i64, FsBridgeError> {
    let (mut cursor, mut written) = (entry.cursor, 0);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(FILES_DATA_ROOM).map_err(|_| FsBridgeError::NoMemory)?;
    'all: loop {
        let names = {
            let talk = Talk::with(place.volume)?;
            let reply = talk.ask(FilesRequest { offset: cursor, ..question(FILES_LIST) }, &place.path, b"")?;
            bytes.resize((reply.size as usize).min(FILES_DATA_ROOM), 0);
            talk.volume.window.read(FILES_PATH_ROOM, &mut bytes).map_err(errno_to_fs_error)?;
            reply.names
        };
        if names == 0 {
            break;
        }
        let mut rest = &bytes[..];
        for _ in 0..names {
            let Some((&[flags, _, low, high], after)) = rest.split_first_chunk() else { break 'all };
            let Some((name, after)) = after.split_at_checked(u16::from_le_bytes([low, high]).into()) else { break 'all };
            // A name with `/` would lead somewhere else.
            let is_good = !name.is_empty() && !name.contains(&b'/') && !name.contains(&0) && name.len() <= 1024;
            if is_good {
                let kind = if u32::from(flags) & FILES_IS_DIRECTORY != 0 { PATH_INDEX_KIND_DIR } else { PATH_INDEX_KIND_FILE };
                let number = inode_from_blob_id(&BlobId::from_bytes_blake3(name));
                match put_name(to + written as u64, room - written, name, kind, number, cursor + 1)? {
                    Some(size) => written += size,
                    None if written == 0 => return Err(FsBridgeError::Invalid),
                    None => break 'all,
                }
            }
            (rest, cursor) = (after, cursor + 1);
        }
    }
    OBJECT_TABLE.set_cursor(handle, cursor).map_err(exofs_to_bridge_error)?;
    Ok(written as i64)
}

/// `stat` of an open file.
pub(super) fn stat_opened(blob: &BlobId) -> Option<Result<LinuxStat, FsBridgeError>> {
    opened(blob).map(|(place, _)| stat(&place))
}
