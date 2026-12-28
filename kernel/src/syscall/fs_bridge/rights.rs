//! # syscall/fs_bridge/rights.rs — Rights, owner and dates of a file, as programs see them
//!
//! The values live in `exofs::syscall::attributes`, which keeps them on the disk. Whoever may do what is only decided
//! here, for the POSIX calls and for those of ExoFS.

use super::path_ops::{check_fs_mutation_access, former, path_entry};
use super::{caller_has_root_creds, is_pseudo_blob, remove_blob_exec_policy, FsBridgeError, LinuxTimespec, PSEUDO_MEMFD_TAG, S_IFMT, S_IFREG, S_IFSOCK};
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::attributes::{self, Attributes, FileTime};
use crate::process::core::{pcb::Groups, pid::Pid, registry::PROCESS_REGISTRY};
use crate::security::capability::{files, places};
use crate::security::zero_trust::{ConfidentialityLevel, IntegrityLevel, SecurityLabel};

/// Type bits of `st_mode`, without the rights.
const TYPE_AND_RIGHTS: u32 = 0o177_777;

/// The rights of a file of the system image, that has none of its own: it belongs to `root`, and everybody may read it,
/// start it, and go through it.
pub const OF_THE_SYSTEM: u32 = 0o755;

fn rights_of(blob: &BlobId) -> Attributes {
    let mut rights = attributes::get(blob).or_else(|| former::rights_of_the_list(blob)).unwrap_or_default();
    if rights.mode == 0 {
        rights.mode = OF_THE_SYSTEM;
    }
    rights
}

/// Who asks: the program, not the server that works for it.
#[derive(Clone, Copy)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
    groups: Groups,
    is_root: bool,
    /// A server of the system.
    is_server: bool,
}

/// The first number of the users that are people.
const FIRST_PERSON: u32 = 1000;

/// What the system tells, and what it keeps for itself.
const SYSTEM: SecurityLabel = SecurityLabel::new(ConfidentialityLevel::Internal, IntegrityLevel::High);
const SYSTEM_SECRET: SecurityLabel = SecurityLabel::new(ConfidentialityLevel::Secret, IntegrityLevel::High);
/// Everything that people do, and the places where everybody writes.
const SESSION: SecurityLabel = SecurityLabel::user_default();

/// Nobody reads so high, and nobody trusts so little: a file that `exo_shield` has found dangerous. It can still be removed.
const QUARANTINE: SecurityLabel = SecurityLabel::new(ConfidentialityLevel::TopSecret, IntegrityLevel::Untrusted);

pub fn is_in_quarantine(blob: &BlobId) -> bool {
    attributes::get(blob).is_some_and(|rights| rights.label == QUARANTINE.encode())
}

/// Closes a file to everybody, as long as it is on the disk.
pub fn put_in_quarantine(blob: BlobId) {
    attributes::update(blob, |rights| {
        if rights.mode == 0 {
            rights.mode = S_IFREG | OF_THE_SYSTEM;
        }
        rights.label = QUARANTINE.encode();
    });
}

/// The administrator opens it again: its owner and its mode say its levels, as for any other file.
pub fn take_out_of_quarantine(blob: BlobId) {
    attributes::update(blob, |rights| {
        // Its owner may have changed them meanwhile.
        if rights.label == QUARANTINE.encode() {
            rights.label = 0;
        }
    });
}

/// The levels of a file. Those that it was created with, or else what its owner and its mode say.
fn label_of(rights: &Attributes) -> SecurityLabel {
    let is_for_all = rights.mode & attributes::OTHERS_WRITE != 0 && rights.mode & S_IFMT != S_IFREG;
    match rights.label {
        0 if rights.uid >= FIRST_PERSON || is_for_all => SESSION,
        0 if rights.mode & 0o005 == 0 => SYSTEM_SECRET,
        0 => SYSTEM,
        label => SecurityLabel::decode(label),
    }
}

impl Caller {
    pub fn of(pid: u32) -> Self {
        /// Of a process that is not there any more.
        const NOBODY: u32 = 65_534;
        let is_root = caller_has_root_creds(pid);
        match PROCESS_REGISTRY.find_by_pid(Pid(pid)).map(|pcb| pcb.get_creds()) {
            Some(creds) => {
                let is_server = pid > 1 && creds.euid < FIRST_PERSON && is_server(pid);
                Self { uid: creds.euid, gid: creds.egid, groups: creds.groups, is_root, is_server }
            }
            None if is_root => Self { uid: 0, gid: 0, groups: Groups::NONE, is_root, is_server: false },
            None => Self { uid: NOBODY, gid: NOBODY, groups: Groups::NONE, is_root, is_server: false },
        }
    }

    fn label(&self) -> SecurityLabel {
        if self.is_server { SYSTEM_SECRET } else { SESSION }
    }

    /// The mandatory rules, that no owner and no mode can lift: `chmod 777` on a secret gives it to nobody.
    ///
    /// Bell-LaPadula, for secrets: no read up, and no write down. Biba, for trust: no write up, so that the programs of a
    /// person never change what the system relies on. A server also never reads down: it does not take its orders from a file
    /// that a person has written, whatever link leads it there. Servers are the ones that may write down: they tell people
    /// what people may know. `init` starts everything, and is not judged.
    fn levels_allow(&self, rights: &Attributes, wanted: u32) -> bool {
        if rights.label == QUARANTINE.encode() {
            return wanted == 0;
        }
        if self.is_root {
            return true;
        }
        let (own, object) = (self.label(), label_of(rights));
        let reads = wanted & attributes::READ != 0;
        let writes = wanted & attributes::WRITE != 0;
        let is_door = rights.mode & S_IFMT == S_IFSOCK;
        let may_know = !(reads || wanted & attributes::ENTER != 0) || ConfidentialityLevel::can_read(own.confidentiality, object.confidentiality);
        let may_trust = !(self.is_server && reads) || IntegrityLevel::can_read(own.integrity, object.integrity);
        let may_tell = self.is_server || !writes || ConfidentialityLevel::can_write(own.confidentiality, object.confidentiality);
        // Whoever listens behind a socket judges what comes in.
        let may_change = !writes || is_door || IntegrityLevel::can_write(own.integrity, object.integrity);
        may_know && may_trust && may_tell && may_change
    }

    /// True if the rights of a file give all the `wanted` ones to this user, by one of their groups if need be.
    pub fn may(&self, rights: &Attributes, wanted: u32) -> bool {
        let gid = if self.groups.list().contains(&rights.gid) { rights.gid } else { self.gid };
        self.levels_allow(rights, wanted) && (self.is_root || rights.permits(self.uid, gid, wanted))
    }
}

/// The shell of the console and the desktop work for a person.
fn is_server(pid: u32) -> bool {
    use crate::security::{service_class_of, ServiceClass};
    !matches!(service_class_of(Pid(pid)), ServiceClass::Unknown | ServiceClass::Exosh | ServiceClass::ExoCompositor)
}

/// Whether this process runs for `user`, or for `root`.
pub fn is_user_or_root(pid: u32, user: u32) -> bool {
    let caller = Caller::of(pid);
    caller.is_root || caller.uid == user
}

/// Gives its first attributes to a file just created by `pid` at `path` (absolute, normalized).
pub fn set_up_new_file(blob: BlobId, mode: u32, pid: u32, path: &[u8]) {
    let caller = Caller::of(pid);
    // What a token has let somebody add to the system belongs to the system, not to them: they do not keep the right.
    let is_added = !caller.is_root && places::may_change(pid, path);
    let (uid, gid) = if is_added { (0, 0) } else { (caller.uid, caller.gid) };
    let mode = mode & TYPE_AND_RIGHTS;
    let label = match mode & 0o005 {
        _ if is_added => SYSTEM.encode(),
        0 if caller.is_server => SYSTEM_SECRET.encode(),
        // Of the others, the owner and the mode say enough.
        _ => 0,
    };
    let now = FileTime::now();
    attributes::update(blob, |a| *a = Attributes { mode, uid, gid, label, accessed: now, modified: now, more_names: 0 });
}

pub fn upsert_mode(blob: BlobId, mode: u32) {
    attributes::update(blob, |a| a.mode = mode & TYPE_AND_RIGHTS);
}

/// Called at every write in a file.
pub fn note_write(blob: BlobId) {
    if !is_pseudo_blob(&blob, PSEUDO_MEMFD_TAG) {
        attributes::note_write(blob);
    }
}

/// Mode given to a file, `None` if it still has the default one.
pub fn stored_mode(blob: &BlobId) -> Option<u32> {
    attributes::get(blob).map(|a| a.mode).filter(|&mode| mode != 0)
}

/// Only `init` gives a file to somebody: its levels follow its new owner.
pub fn set_owner(blob: BlobId, uid: u32, gid: u32) -> Result<(), FsBridgeError> {
    former::check_is_now(&blob)?;
    // -1: do not change it.
    attributes::update(blob, |a| {
        a.label = 0;
        a.uid = if uid == u32::MAX { a.uid } else { uid };
        a.gid = if gid == u32::MAX { a.gid } else { gid };
    });
    Ok(())
}

pub fn upsert_times(blob: BlobId, accessed: Option<LinuxTimespec>, modified: Option<LinuxTimespec>) {
    let time = |t: LinuxTimespec| FileTime { seconds: t.tv_sec, nanoseconds: t.tv_nsec as u32 };
    attributes::update(blob, |a| {
        a.accessed = accessed.map_or(a.accessed, time);
        a.modified = modified.map_or(a.modified, time);
    });
}

pub fn stored_times(blob: &BlobId) -> (LinuxTimespec, LinuxTimespec) {
    let time = |t: FileTime| LinuxTimespec { tv_sec: t.seconds, tv_nsec: t.nanoseconds.into() };
    attributes::get(blob).map(|a| (time(a.accessed), time(a.modified))).unwrap_or_default()
}

/// Forgets everything about a file that is gone.
pub fn forget_rights(blob: &BlobId) {
    attributes::forget(blob);
    remove_blob_exec_policy(blob);
}

/// Refuses to open an existing file this way to those who may not.
pub fn check_open(blob: &BlobId, read: bool, write: bool, pid: u32) -> Result<(), FsBridgeError> {
    if write {
        former::check_is_now(blob)?;
    }
    if may_open(blob, read, write, pid) { Ok(()) } else { Err(refuse(pid)) }
}

/// True if `pid` may use an existing file this way.
pub fn may_open(blob: &BlobId, read: bool, write: bool, pid: u32) -> bool {
    if write && former::is_former(blob) {
        return false;
    }
    let wanted = if read { attributes::READ } else { 0 } | if write { attributes::WRITE } else { 0 };
    Caller::of(pid).may(&rights_of(blob), wanted)
}

/// What `access` says of a file.
pub fn may_access(blob: &BlobId, is_directory: bool, wanted: u32, pid: u32) -> bool {
    let rights = rights_of(blob);
    let is_a_program = is_directory || rights.mode & 0o111 != 0;
    (wanted & attributes::ENTER == 0 || is_a_program) && Caller::of(pid).may(&rights, wanted)
}

/// Refuses to start the program `path` (absolute, without links) to those who may not. Even `root` only starts files
/// that are programs for somebody.
pub fn check_start(path: &[u8], blob: &BlobId, pid: u32) -> Result<(), FsBridgeError> {
    if super::is_noexec_mount_path(path) {
        return Err(refuse(pid));
    }
    let rights = rights_of(blob);
    let is_a_program = rights.mode & 0o111 != 0;
    if is_a_program && Caller::of(pid).may(&rights, attributes::ENTER) { Ok(()) } else { Err(refuse(pid)) }
}

/// Says no, and tells `exo_shield`: a program that goes from refusal to refusal is looking for something.
fn refuse(pid: u32) -> FsBridgeError {
    use crate::security::shield_feed::{file_refusal, file_refused, severity};
    file_refused(pid, file_refusal::PRIVATE, severity::LOW);
    FsBridgeError::PermDenied
}

/// Goes along a path for a program: only through the directories that it may enter.
pub struct Walker(u32, Caller);

impl Walker {
    pub fn new(pid: u32) -> Self {
        Self(pid, Caller::of(pid))
    }

    /// To be asked before a name is looked up in `directory`.
    pub fn enter(&self, directory: &BlobId) -> Result<(), FsBridgeError> {
        let may = self.1.is_root || self.1.may(&rights_of(directory), attributes::ENTER);
        if may { Ok(()) } else { Err(refuse(self.0)) }
    }
}

/// Refuses a change of the name `path` (normalized, without symbolic links), that is in `folder`, to those who may not
/// change the list of this folder. `removed`: the file or directory that loses this name.
pub fn check_name_change(path: &[u8], folder: &BlobId, removed: Option<&BlobId>, pid: u32) -> Result<(), FsBridgeError> {
    check_right_on_names(path, folder, removed, pid)?;
    files::check(pid, path, removed, if removed.is_some() { files::CHANGE } else { files::MAKE })
}

fn check_right_on_names(path: &[u8], folder: &BlobId, removed: Option<&BlobId>, pid: u32) -> Result<(), FsBridgeError> {
    former::check_is_now(folder)?;
    check_fs_mutation_access(path, pid)?;
    let caller = Caller::of(pid);
    if caller.is_root || places::may_change(pid, path) {
        return Ok(());
    }
    let rights = rights_of(folder);
    // As in `/tmp`: everybody adds names, and only removes those of their own files.
    let is_shared = rights.mode & attributes::STICKY != 0 && rights.uid != caller.uid;
    let is_theirs = |blob: &BlobId| rights_of(blob).uid == caller.uid;
    let may = caller.may(&rights, attributes::WRITE | attributes::ENTER) && (!is_shared || removed.is_none_or(is_theirs));
    if may { Ok(()) } else { Err(refuse(pid)) }
}

/// The directories where every user may write, on a disk that says nothing about them.
pub fn share_temporary_directories() {
    for path in [&b"/tmp"[..], b"/var/tmp"] {
        if let Ok((directory, _)) = path_entry(path) {
            if stored_mode(&directory).is_none() {
                upsert_mode(directory, attributes::S_IFDIR | attributes::STICKY | 0o777);
            }
        }
    }
}

/// Refuses a change of the content of the file `path` (normalized, without symbolic links).
pub fn check_content_change(path: &[u8], blob: &BlobId, pid: u32) -> Result<(), FsBridgeError> {
    former::check_is_now(blob)?;
    check_fs_mutation_access(path, pid)?;
    if places::may_change(pid, path) {
        return Ok(());
    }
    check_open(blob, false, true, pid)?;
    files::check(pid, path, Some(blob), files::CHANGE)
}

/// True if `pid` may change the rights or the dates of a file: its owner, and `init`.
pub fn may_change_rights(blob: &BlobId, pid: u32) -> bool {
    let caller = Caller::of(pid);
    !former::is_former(blob) && (caller.is_root || rights_of(blob).uid == caller.uid)
}

/// A file that programs of people may change.
pub fn is_of_people(file: &BlobId) -> bool {
    label_of(&rights_of(file)).integrity < IntegrityLevel::High
}

/// A program of the system image. One that the administrator has added (`set_up_new_file`) is kept from everybody like the
/// others, and nobody has said that it is good.
pub fn came_with_the_system(program: &BlobId) -> bool {
    let rights = rights_of(program);
    label_of(&rights).integrity >= IntegrityLevel::High && rights.label != SYSTEM.encode()
}

/// Called before the first instruction of a program: only those of the system keep the tokens of the administrator.
pub fn check_tokens_of(program: &BlobId, pid: u32) {
    if !came_with_the_system(program) {
        places::drop_from(pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use attributes::{ENTER, READ, WRITE};

    const PERSON: Caller = Caller { uid: 1000, gid: 1000, groups: Groups::NONE, is_root: false, is_server: false };
    const SERVER: Caller = Caller { uid: 20, gid: 20, groups: Groups::NONE, is_root: false, is_server: true };

    fn file(uid: u32, mode: u32) -> Attributes {
        Attributes { mode, uid, gid: uid, ..Attributes::default() }
    }

    /// Somebody has given a secret or a setting to everybody by mistake, or has been made to do it.
    #[test]
    fn no_mode_opens_what_the_levels_close() {
        let secret = Attributes { label: SYSTEM_SECRET.encode(), ..file(0, 0o100_777) };
        assert!(!PERSON.may(&secret, READ) && !PERSON.may(&secret, WRITE) && !PERSON.may(&secret, ENTER));
        assert!(SERVER.may(&secret, READ));
        let setting = file(0, 0o100_666);
        assert!(PERSON.may(&setting, READ) && !PERSON.may(&setting, WRITE));
        // Even if it is given to them: only the levels say what it is.
        let given = Attributes { label: SYSTEM_SECRET.encode(), ..file(1000, 0o100_600) };
        assert!(!PERSON.may(&given, READ) && !PERSON.may(&given, WRITE));
    }

    #[test]
    fn a_server_does_not_read_what_a_person_has_written() {
        for mode in [0o100_644, 0o100_666, 0o100_600] {
            assert!(!SERVER.may(&file(1000, mode), READ), "{mode:o}");
        }
        assert!(SERVER.may(&file(0, 0o100_644), READ) && SERVER.may(&file(20, 0o100_600), READ | WRITE));
        // Going through `/tmp` is not reading a file there.
        assert!(SERVER.may(&file(0, 0o041_777), ENTER) && !SERVER.may(&file(0, 0o041_777), READ));
    }

    #[test]
    fn people_live_as_before() {
        assert!(PERSON.may(&file(1000, 0o100_600), READ | WRITE) && !PERSON.may(&file(1001, 0o100_600), READ));
        assert!(PERSON.may(&file(0, 0o100_755), READ | ENTER) && PERSON.may(&file(0, 0o040_755), ENTER));
        assert!(PERSON.may(&file(0, 0o041_777), READ | WRITE | ENTER));
        assert!(!PERSON.may(&file(0, 0o040_700), ENTER) && !PERSON.may(&file(0, 0o100_600), READ));
        // The socket of a server, open to all.
        assert!(PERSON.may(&file(20, 0o140_777), WRITE) && !PERSON.may(&file(20, 0o140_700), WRITE));
    }

    #[test]
    fn levels_are_never_mistaken_for_none() {
        for label in [SYSTEM, SYSTEM_SECRET, SESSION] {
            assert_ne!(label.encode(), 0);
            assert_eq!(SecurityLabel::decode(label.encode()), label);
        }
    }
}
