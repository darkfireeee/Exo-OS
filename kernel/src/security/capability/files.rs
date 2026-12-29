//! What a program may do with the files of people: a token for each file, or each folder, that it was given.
//!
//! A person has every right on their files, and each program that they started had them all too. It now has none at first.
//! Naming a file on the command line gives it: a program that did not come with the system may read what is there, and make
//! what is not. The shell gives the commands of the system what their names mean: `rm a` may remove `a`, and nothing else.
//! For all the rest, the program waits, and the person is asked (`questions.rs`).
//!
//! The list belongs to the program and to all that it starts. It only gets shorter on the way: a program gives to another one
//! at most what it has. The shell of the console, the desktop and the servers have no list: they are what a person works
//! with, or have their own rights.
//!
//! This comes after the rights of the owner and the levels (`fs_bridge/rights.rs`), and takes nothing from them.

use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

mod kept;

pub use kept::{take_back, to_be_kept};

use super::questions;
use super::rights::Rights;
use crate::fs::exofs::core::types::BlobId;
use crate::process::core::{pcb::ProcessControlBlock, pid::Pid, registry::PROCESS_REGISTRY};
use crate::scheduler::sync::spinlock::SpinLock;
use crate::syscall::fs_bridge::{self, removable, FsBridgeError};

pub const READ: Rights = Rights::READ;
/// Its content, its name and its rights; for a folder, all that is in it.
pub const CHANGE: Rights = Rights::WRITE;
/// Only a new file: nothing that is there is touched. For a folder: new files in it.
pub const MAKE: Rights = Rights::FILE_MAKE;

pub const NAME: usize = crate::process::core::pcb::PROCESS_NAME_LEN;

/// A name on the command line, or an answer of a person.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Token {
    /// Absolute, normalized, without symbolic links.
    path: Vec<u8>,
    is_folder: bool,
    rights: Rights,
}

/// Whether `path` is this folder, or something in it.
fn is_in(path: &[u8], folder: &[u8]) -> bool {
    folder == b"/" || path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
}

impl Token {
    fn opens(&self, path: &[u8], wanted: Rights) -> bool {
        // Whoever may change a folder may add something to it.
        let rights = if self.rights.contains(CHANGE) { self.rights.union(MAKE) } else { self.rights };
        rights.contains(wanted) && (self.path == path || self.is_folder && is_in(path, &self.path))
    }
}

const TOKENS: usize = 256;
/// Room that a program cannot take: what a person says has its place.
const ANSWERS: usize = 256;
/// Files that a program has made are its own.
const MADE: usize = 1 << 16;

#[derive(Default)]
struct State {
    tokens: Vec<Token>,
    made: BTreeSet<u64>,
    /// What a person has said no to.
    refused: Vec<Vec<u8>>,
    /// The program has started: nothing is added but by a person.
    is_sealed: bool,
    /// Never asks: a program that has closed itself in.
    is_silent: bool,
    /// What the program is, for the answers that a person gives for ever: see `then`. Zeros: a command of the system.
    code: [u8; 32],
    /// The last file or script that is in `code`.
    last: [u8; 32],
    name: [u8; NAME],
}

pub struct Files {
    state: SpinLock<State>,
    /// The list of who has started this one: what a person gives here is given there.
    from: Option<Arc<Files>>,
    /// It has all that `from` has: nobody has said less.
    has_the_same: bool,
    /// How many there are before this one.
    depth: usize,
}

/// A script that starts a script, and so on. Whoever goes further has nothing at all, and asks nobody.
const DEEPEST: usize = 32;

/// What a program is that was started by another one: neither of them alone. An answer for a script is not for the program
/// that somebody has put in the place of one that it starts.
pub fn then(first: [u8; 32], next: [u8; 32]) -> [u8; 32] {
    if first == [0; 32] {
        return next;
    }
    let mut both = blake3::Hasher::new();
    both.update(&first).update(&next);
    *both.finalize().as_bytes()
}

/// After that many, a program does not bother anybody any more.
const MOST_REFUSALS: usize = 3;

/// How many lists there are. Without any, nobody looks for one.
static LIMITED: AtomicUsize = AtomicUsize::new(0);

impl Drop for Files {
    fn drop(&mut self) {
        LIMITED.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Files {
    fn new(from: Option<Arc<Self>>) -> Self {
        let mut state = State::default();
        if let Some(from) = &from {
            let from = from.state.lock();
            (state.code, state.last, state.name, state.is_silent) = (from.code, from.last, from.name, from.is_silent);
        }
        LIMITED.fetch_add(1, Ordering::AcqRel);
        let depth = from.as_ref().map_or(0, |from| from.depth + 1);
        Self { state: SpinLock::new(state), from, has_the_same: false, depth }
    }

    /// The list of a program that `from` starts and that has the same files.
    fn next(from: Arc<Self>) -> Self {
        if from.depth >= DEEPEST {
            let nothing = Self::new(None);
            let (code, last) = {
                let state = from.state.lock();
                (state.code, state.last)
            };
            {
                let mut state = nothing.state.lock();
                (state.is_silent, state.code, state.last) = (true, code, last);
            }
            return nothing;
        }
        let mut files = Self::new(Some(from));
        files.has_the_same = true;
        files
    }

    /// Those whose rights this one has.
    fn sources(&self) -> impl Iterator<Item = &Self> {
        core::iter::successors(Some(self), |files| files.from.as_deref().filter(|_| files.has_the_same))
    }

    fn chain(&self) -> impl Iterator<Item = &Self> {
        core::iter::successors(Some(self), |files| files.from.as_deref())
    }

    /// The rights that no token gives, of those that are wanted. `file`: what is there, if something is.
    fn missing(&self, path: &[u8], file: Option<&BlobId>, wanted: Rights) -> Rights {
        let mut missing = wanted;
        for files in self.sources() {
            let state = files.state.lock();
            if file.is_some_and(|file| state.made.contains(&number_of(file))) {
                return Rights::NONE;
            }
            let is_missing = |right: &Rights| missing.contains(*right) && !state.tokens.iter().any(|token| token.opens(path, *right));
            missing = [READ, CHANGE, MAKE].into_iter().filter(is_missing).fold(Rights::NONE, Rights::union);
            if missing.is_empty() {
                break;
            }
        }
        missing
    }

    /// All that is in a folder: a token for the whole of it, and not for one file.
    fn has_folder(&self, path: &[u8], folder: &BlobId, wanted: Rights) -> bool {
        self.sources().any(|files| {
            let state = files.state.lock();
            state.made.contains(&number_of(folder)) || state.tokens.iter().any(|token| token.is_folder && token.opens(path, wanted))
        })
    }

    fn has_made(&self, file: &BlobId) -> bool {
        self.sources().any(|files| files.state.lock().made.contains(&number_of(file)))
    }

    /// What it may read, it only reads. What is not there yet, it may still make.
    fn only_reads(&self) {
        for token in &mut self.state.lock().tokens {
            token.rights = if token.rights.contains(READ) { READ } else { token.rights.intersect(MAKE) };
        }
    }

    /// This is what the program is, from now on.
    fn becomes(&self, code: [u8; 32], path: &[u8]) {
        let mut state = self.state.lock();
        if state.last != code {
            (state.code, state.last) = (then(state.code, code), code);
        }
        state.name = name_of(path);
    }

    fn has(&self, path: &[u8], file: Option<&BlobId>, wanted: Rights) -> bool {
        self.missing(path, file, wanted).is_empty()
    }

    fn give(&self, path: &[u8], is_folder: bool, rights: Rights) -> bool {
        self.give_up_to(TOKENS, path, is_folder, rights)
    }

    fn give_up_to(&self, most: usize, path: &[u8], is_folder: bool, rights: Rights) -> bool {
        let mut state = self.state.lock();
        let token = Token { path: path.into(), is_folder, rights };
        if state.tokens.contains(&token) {
            return true;
        }
        let has_room = state.tokens.len() < most && state.tokens.try_reserve(1).is_ok();
        if has_room {
            state.tokens.push(token);
        }
        has_room
    }

    /// The answer of a person, for this program and for whoever has started it. `false`: the program does not have the file, and
    /// asking again would change nothing.
    pub fn answer(&self, path: &[u8], is_folder: bool, rights: Rights, is_yes: bool) -> bool {
        let mut has_it = is_yes;
        for files in self.chain() {
            if is_yes {
                has_it &= files.give_up_to(TOKENS + ANSWERS, path, is_folder, rights) || !core::ptr::eq(files, self);
            } else {
                let mut state = files.state.lock();
                if state.refused.len() < MOST_REFUSALS && state.refused.try_reserve(1).is_ok() {
                    state.refused.push(path.into());
                }
            }
        }
        has_it
    }

    pub fn code_and_name(&self) -> ([u8; 32], [u8; NAME]) {
        let state = self.state.lock();
        (state.code, state.name)
    }

    /// Whether a person may be asked about this path: not twice, and not without end.
    fn may_ask(&self, path: &[u8]) -> bool {
        let accepts = |files: &Self| {
            let state = files.state.lock();
            !state.is_silent && state.refused.len() < MOST_REFUSALS && !state.refused.iter().any(|refused| is_in(path, refused))
        };
        self.state.lock().is_sealed && self.chain().all(accepts)
    }
}

/// The same number for the same file, that nobody can choose: see `security/activity`.
fn number_of(file: &BlobId) -> u64 {
    crate::security::activity::secret_of(file)
}

fn files_of(pid: u32) -> Option<Arc<Files>> {
    PROCESS_REGISTRY.find_by_pid(Pid(pid))?.given_files.lock().clone()
}

/// A program that has a list and did not come with the system: it is kept away from the other programs too.
pub fn is_a_stranger(pid: u32) -> bool {
    files_of(pid).is_some_and(|files| files.state.lock().code != [0; 32])
}

/// Whether a file belongs to people. The levels say who reads those of the system, and nobody changes them.
fn is_of_people(file: &BlobId) -> bool {
    removable::is_on_a_stick(file) || fs_bridge::is_of_people(file)
}

/// Asked at each door of the files, once the rights of the owner and the levels have said yes. `path`: absolute, normalized,
/// without symbolic links. `file`: what is there, `None` for what is about to be made. The names must be locked.
pub fn check(pid: u32, path: &[u8], file: Option<&BlobId>, wanted: Rights) -> Result<(), FsBridgeError> {
    let Some(files) = files_of(pid) else { return Ok(()) };
    if file.is_some_and(|file| !is_of_people(file)) {
        return Ok(());
    }
    let missing = files.missing(path, file, wanted);
    if missing.is_empty() {
        return Ok(());
    }
    if file.is_none() && (is_scratch(path) || is_in_own_folder(&files, path)) {
        return Ok(());
    }
    if files.may_ask(path) {
        fs_bridge::only_alone()?;
    }
    if files.may_ask(path) && questions::ask(pid, &files, path, file.is_some() && is_a_folder_at(path), missing) {
        return Err(FsBridgeError::Errno(questions::ASKED as i16));
    }
    crate::security::shield_feed::file_refused(pid, crate::security::shield_feed::file_refusal::PRIVATE, crate::security::shield_feed::severity::LOW);
    Err(FsBridgeError::PermDenied)
}

pub fn wanted(reads: bool, changes: bool) -> Rights {
    let right = |is_wanted: bool, right: Rights| if is_wanted { right } else { Rights::NONE };
    right(reads, READ).union(right(changes, CHANGE))
}

/// Same as `check` for a file that is already open, whose path nobody knows any more: whoever may write in it may change the
/// rest.
pub fn may_change_opened(pid: u32, file: &BlobId, can_write: bool) -> bool {
    can_write || files_of(pid).is_none_or(|files| files.has_made(file))
}

/// What is at a path, on a stick too: its number, and whether it is a folder.
fn entry_at(path: &[u8]) -> Option<(BlobId, bool)> {
    if let Some((_, there)) = removable::entry(path) {
        return there;
    }
    fs_bridge::path_entry(path).ok().map(|(file, kind)| (file, kind == fs_bridge::PATH_INDEX_KIND_DIR))
}

fn is_a_folder_at(path: &[u8]) -> bool {
    entry_at(path).is_some_and(|(_, is_folder)| is_folder)
}

/// Where every program leaves what it only needs for a while. What others have left there is not for it.
fn is_scratch(path: &[u8]) -> bool {
    [&b"/tmp"[..], b"/var/tmp"].into_iter().any(|folder| path.len() > folder.len() && is_in(path, folder))
        && matches!(fs_bridge::split_path(path).0, b"/tmp" | b"/var/tmp")
}

fn is_in_own_folder(files: &Files, path: &[u8]) -> bool {
    entry_at(fs_bridge::split_path(path).0).is_some_and(|(folder, _)| files.has_made(&folder))
}

/// A program has made a file or a folder: it does what it wants with it, and so does whoever has started the program.
pub fn made(pid: u32, file: &BlobId) {
    let Some(files) = files_of(pid) else { return };
    let number = number_of(file);
    for files in files.chain() {
        let mut state = files.state.lock();
        if state.made.len() < MADE {
            state.made.insert(number);
        }
    }
}

/// The file is gone, whoever has removed it. Another one may get its number, with what a person writes in it: it does not
/// belong to the program that had made the first one.
pub fn gone(file: &BlobId) {
    if LIMITED.load(Ordering::Acquire) == 0 {
        return;
    }
    let number = number_of(file);
    PROCESS_REGISTRY.for_each(|pcb| {
        if let Some(files) = pcb.given_files.lock().as_deref() {
            files.chain().for_each(|files| {
                files.state.lock().made.remove(&number);
            });
        }
    });
}

/// On a stick, a file is known by its name: it has another number.
pub fn has_moved(pid: u32, old: &BlobId, new: &BlobId) {
    let was_its_own = files_of(pid).is_some_and(|files| files.has_made(old));
    gone(old);
    gone(new);
    if was_its_own {
        made(pid, new);
    }
}

// ── What the shell and `execve` tell ─────────────────────────────────────────

/// This process closes itself in: from now on, it only has what it says next, until it starts a program.
pub fn begin(pcb: &ProcessControlBlock, is_silent: bool) -> bool {
    let mut own = pcb.given_files.lock();
    if own.as_ref().is_some_and(|files| !files.state.lock().is_sealed) {
        // Twice: the first list was not finished.
        return false;
    }
    if own.as_ref().is_some_and(|files| files.depth >= DEEPEST) {
        return false;
    }
    let files = Files::new(own.take());
    files.state.lock().is_silent |= is_silent;
    *own = Some(Arc::new(files));
    true
}

/// One more file of the list, as long as no program has started with it. At most what the one before had.
pub fn add(pcb: &ProcessControlBlock, path: &[u8], is_folder: bool, rights: Rights) -> bool {
    let Some(files) = pcb.given_files.lock().clone() else { return false };
    if files.state.lock().is_sealed {
        return false;
    }
    let there = entry_at(path);
    let is_folder = is_folder && there.is_some_and(|(_, is_folder)| is_folder);
    let there = there.map(|(file, _)| file);
    let may_give = files.from.as_ref().is_none_or(|from| match (&there, is_folder) {
        (Some(folder), true) => from.has_folder(path, folder, rights),
        // A script that has made a folder makes another one in it: `mkdir` does it in its place.
        (None, _) if rights == MAKE && (is_scratch(path) || is_in_own_folder(from, path)) => true,
        _ => from.has(path, there.as_ref(), rights),
    });
    may_give && files.give(path, is_folder, rights)
}

/// The commands come from this script, whatever reads it.
pub fn is_a_script(pcb: &ProcessControlBlock, code: [u8; 32], path: &[u8]) -> bool {
    let Some(files) = pcb.given_files.lock().clone() else { return false };
    if files.state.lock().is_sealed {
        return false;
    }
    files.becomes(code, path);
    crate::security::activity::now_runs(pcb, code, Some(name_of(path)));
    true
}

/// The list is complete: the shell goes on with the commands of a script.
pub fn seal(pcb: &ProcessControlBlock) -> bool {
    pcb.given_files.lock().as_ref().map(|files| files.state.lock().is_sealed = true).is_some()
}

/// A program is about to start, with these arguments. One that did not come with the system, and that a person starts, gets
/// what the arguments name: nobody has to remember to ask for it.
pub fn starting(pcb: &ProcessControlBlock, program: &[u8], arguments: &[&str], code: [u8; 32], is_a_stranger: bool) {
    if is_a_stranger {
        crate::security::activity::now_runs(pcb, code, None);
    }
    let own = pcb.given_files.lock().clone();
    if let Some(files) = own {
        let was_sealed = core::mem::replace(&mut files.state.lock().is_sealed, true);
        if !is_a_stranger {
            // A command of the system does what the program or the script that has started it says.
            let mut state = files.state.lock();
            if state.code == [0; 32] {
                state.name = name_of(program);
            }
        } else if !was_sealed {
            // The shell has said what a command of the system with this name would do.
            files.only_reads();
            files.becomes(code, program);
        } else if files.state.lock().last != code {
            // `env program`, or a program that starts another one: it has the same files, and is something else.
            let next = Files::next(files);
            next.becomes(code, program);
            next.state.lock().is_sealed = true;
            *pcb.given_files.lock() = Some(Arc::new(next));
        }
        return;
    }
    const FIRST_PERSON: u32 = 1000;
    let is_a_person = pcb.get_creds().euid >= FIRST_PERSON;
    if !is_a_stranger || !is_a_person || !begin(pcb, false) {
        return;
    }
    for argument in arguments.iter().skip(1) {
        // `--output=file` names a file too.
        for path in [Some(*argument), argument.split_once('=').map(|(_, value)| value)].into_iter().flatten() {
            if let Some((path, _)) = resolved(path.as_bytes()) {
                add(pcb, &path, true, READ);
            } else if let Some(path) = new_name(path.as_bytes()) {
                add(pcb, &path, false, MAKE);
            }
        }
    }
    let own = pcb.given_files.lock().clone();
    if let Some(files) = own {
        files.becomes(code, program);
        files.state.lock().is_sealed = true;
    }
}

/// The last part of a path, as much of it as there is room for.
fn name_of(path: &[u8]) -> [u8; NAME] {
    let leaf = path.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
    let mut name = [0; NAME];
    let size = leaf.len().min(NAME);
    name[..size].copy_from_slice(&leaf[..size]);
    name
}

/// The file at a path as a program gives it, and where it is without links.
pub fn resolved(path: &[u8]) -> Option<(Vec<u8>, BlobId)> {
    if path.is_empty() {
        return None;
    }
    if let Some((path, there)) = removable::entry(path) {
        return there.map(|(file, _)| (path, file));
    }
    let found = fs_bridge::find_path(path, true).ok()?;
    let (file, _) = found.entry?;
    Some((found.path, file))
}

/// Where a file that is not there would be, or the first folder on its way that is not there.
pub fn new_name(path: &[u8]) -> Option<Vec<u8>> {
    if path.is_empty() || path[0] == b'-' {
        return None;
    }
    // `mkdir -p a/b/c`: the first one that is not there. What is in it belongs to who makes it.
    let mut given = path;
    let mut path = loop {
        if let Some((path, _)) = removable::entry(given) {
            break path;
        }
        match fs_bridge::resolve_path_with_symlinks(given, true, true) {
            Ok(path) => break path,
            Err(FsBridgeError::NotFound) => given = &given[..given.iter().rposition(|&byte| byte == b'/').filter(|&at| at != 0)?],
            Err(_) => return None,
        }
    };
    loop {
        let parent = fs_bridge::split_path(&path).0.len();
        if path == b"/" {
            return None;
        }
        if entry_at(&path[..parent]).is_some() {
            return Some(path);
        }
        path.truncate(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(path: &[u8], is_folder: bool, rights: Rights) -> Token {
        Token { path: path.into(), is_folder, rights }
    }

    #[test]
    fn a_token_opens_what_it_names_and_nothing_beside() {
        let file = token(b"/home/u/a", false, READ);
        assert!(file.opens(b"/home/u/a", READ));
        for path in [&b"/home/u/ab"[..], b"/home/u/a/b", b"/home/u", b"/", b"", b"/home/u/a/"] {
            assert!(!file.opens(path, READ), "{path:?}");
        }
        assert!(!file.opens(b"/home/u/a", CHANGE) && !file.opens(b"/home/u/a", MAKE));
        let folder = token(b"/home/u/d", true, CHANGE);
        assert!(folder.opens(b"/home/u/d/x/y", CHANGE) && folder.opens(b"/home/u/d", CHANGE) && folder.opens(b"/home/u/d/new", MAKE));
        // To change something is not to read it.
        assert!(!folder.opens(b"/home/u/d/x", READ) && !folder.opens(b"/home/u/dd", CHANGE) && !folder.opens(b"/home/u", CHANGE));
        assert!(token(b"/", true, READ).opens(b"/home/u/a", READ));
    }

    #[test]
    fn a_program_gives_at_most_what_it_has() {
        let first = Arc::new(Files::new(None));
        assert!(first.give(b"/home/u/d", true, READ) && first.give(b"/home/u/f", false, CHANGE));
        first.state.lock().code = [7; 32];
        let second = Files::new(Some(Arc::clone(&first)));
        assert_eq!(second.code_and_name().0, [7; 32]);
        assert!(!second.has(b"/home/u/d/x", None, READ), "nothing at first");
        // What a person gives to the second is for the first too, that has started it.
        second.answer(b"/home/u/g", false, CHANGE, true);
        assert!(first.has(b"/home/u/g", None, CHANGE) && second.has(b"/home/u/g", None, CHANGE));
        assert!(!first.has(b"/home/u/g", None, READ));
    }

    #[test]
    fn nobody_is_asked_again_and_again() {
        let files = Files::new(None);
        assert!(!files.may_ask(b"/home/u/a"), "not before the program has started");
        files.state.lock().is_sealed = true;
        assert!(files.may_ask(b"/home/u/a"));
        files.answer(b"/home/u/d", true, READ, false);
        assert!(!files.may_ask(b"/home/u/d") && !files.may_ask(b"/home/u/d/x") && files.may_ask(b"/home/u/dd"));
        files.answer(b"/home/u/e", true, READ, false);
        files.answer(b"/home/u/f", true, READ, false);
        assert!(!files.may_ask(b"/home/u/z"));
        // What it starts does not ask in its place.
        let files = Arc::new(files);
        let next = Files::new(Some(files));
        next.state.lock().is_sealed = true;
        assert!(!next.may_ask(b"/home/u/z"));
    }

    #[test]
    fn a_program_is_known_by_what_has_started_it_too() {
        let (script, helper) = ([1; 32], [2; 32]);
        let first = Arc::new(Files::new(None));
        first.becomes(script, b"/home/u/backup.sh");
        assert!(first.give(b"/home/u/d", true, READ));
        let next = Files::next(Arc::clone(&first));
        next.becomes(helper, b"/home/u/helper");
        // It is neither of them alone, and starting itself again changes nothing.
        let code = next.code_and_name().0;
        assert!(code != script && code != helper && code != [0; 32] && code != then(helper, script));
        next.becomes(helper, b"/home/u/helper");
        assert_eq!(next.code_and_name().0, code);
        // The shell says what a command of the system may do: this one is none.
        let named = Files::new(None);
        assert!(named.give(b"/home/u/a", false, READ.union(CHANGE).union(MAKE)) && named.give(b"/home/u/new", false, MAKE) && named.give(b"/home/u/b", false, CHANGE));
        named.only_reads();
        assert!(named.has(b"/home/u/a", None, READ) && named.has(b"/home/u/new", None, MAKE));
        assert!([(&b"/home/u/a"[..], CHANGE), (b"/home/u/a", MAKE), (b"/home/u/new", READ), (b"/home/u/b", CHANGE)].iter().all(|&(path, right)| !named.has(path, None, right)));
        // It has the files of the script, those of later too, and one that begins its own list has none.
        assert!(next.has(b"/home/u/d/x", None, READ) && !next.has(b"/home/u/d/x", None, READ.union(CHANGE)));
        assert!(first.give(b"/home/u/d", true, CHANGE) && next.has(b"/home/u/d/x", None, READ.union(CHANGE)));
        assert!(!Files::new(Some(first)).has(b"/home/u/d/x", None, READ));
    }

    #[test]
    fn lists_have_an_end() {
        // Scripts in scripts: the last one has nothing, and dropping them all does not use the stack up.
        let mut last = Arc::new(Files::new(None));
        assert!(last.give(b"/home/u", true, READ));
        for depth in 1..=DEEPEST {
            last = Arc::new(Files::next(last));
            last.state.lock().is_sealed = true;
            assert!(last.depth == depth && last.has(b"/home/u/a", None, READ) && last.may_ask(b"/home/u/b"));
        }
        let beyond = Files::next(last);
        beyond.state.lock().is_sealed = true;
        assert!(beyond.depth == 0 && !beyond.has(b"/home/u/a", None, READ) && !beyond.may_ask(b"/home/u/b"));
        // A program that fills its own list still hears the answer of a person, up to a point where it is a no.
        let full = Files::new(None);
        assert!((0..TOKENS).all(|i| full.give(&i.to_le_bytes(), false, READ)) && !full.give(b"/one more", false, READ));
        assert!((0..ANSWERS).all(|i| full.answer(&(TOKENS + i).to_le_bytes(), false, READ, true)) && !full.answer(b"/one more", false, READ, true));
        assert!(!Files::new(None).answer(b"/a", false, READ, false));
    }

    #[test]
    fn scratch_is_only_what_is_new_in_the_shared_folders() {
        assert!(is_scratch(b"/tmp/a") && is_scratch(b"/var/tmp/a"));
        for path in [&b"/tmp"[..], b"/tmp/a/b", b"/tmpa", b"/home/u/tmp/a", b"/"] {
            assert!(!is_scratch(path), "{path:?}");
        }
    }
}
