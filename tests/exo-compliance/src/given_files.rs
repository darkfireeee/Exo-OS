//! VAR-50: a program that was given a few files pushes every door of the others.
//!
//! It has all the rights of their owner: only its list of tokens (`kernel/src/security/capability/files.rs`) stands between
//! them. Nobody is asked here. `scripts/qemu/run_given_files_check.py` has the questions, and programs of a person.

use crate::cores::{call, child, wait, Shared};
use crate::raw::*;
use crate::side_doors::{at, close_after, described, exofs, local_socket, on, write_a_directory};
use exo_abi::numbers::*;
use std::fs::{self, OpenOptions};
use std::sync::atomic::Ordering;

type Answer = Result<(), String>;
type Door = (&'static str, fn() -> bool);

const SECRET: &str = "a letter that this program was not given";
const PLACE: &str = "/tmp/var50";
const FILES: [&str; 8] = ["secret", "written", "emptied", "cut", "removed", "deleted", "moved", "replaced"];

macro_rules! path {
    ($name:expr) => { at($name).as_ptr() as u64 };
}

fn text<E: std::fmt::Display>(error: E) -> String {
    error.to_string()
}

fn files(operation: u64, path: &str, rights: u64) -> i64 {
    // SAFETY: a path with its size.
    unsafe { syscall4(SYS_EXO_FILES, operation, path.as_ptr() as u64, path.len() as u64, rights) }
}

/// It may read `given`, and do what it wants in `folder`.
fn close_itself_in() -> bool {
    files(EXO_FILES_BEGIN, "", EXO_FILES_SILENT) == 0
        && files(EXO_FILES_ADD, "/tmp/var50/given", EXO_FILES_READ) == 0
        && files(EXO_FILES_ADD, "/tmp/var50/folder", EXO_FILES_READ | EXO_FILES_CHANGE | EXO_FILES_ALL) == 0
        && files(EXO_FILES_SEAL, "", 0) == 0
}

const DOORS: [Door; 45] = [
    ("open, to read", || close_after(on(SYS_OPEN, "/tmp/var50/secret", 0, 0))),
    ("open, to write", || close_after(on(SYS_OPEN, "/tmp/var50/secret", O_WRONLY, 0))),
    ("open, to empty it", || close_after(on(SYS_OPEN, "/tmp/var50/secret", O_WRONLY | O_TRUNC, 0))),
    ("open, to empty it without writing", || close_after(on(SYS_OPEN, "/tmp/var50/secret", O_TRUNC, 0))),
    ("open, to make it", || close_after(on(SYS_OPEN, "/tmp/var50/secret", O_CREAT | O_RDWR, 0o600))),
    ("by the folder that it has", || close_after(on(SYS_OPEN, "/tmp/var50/folder/../secret", 0, 0))),
    ("with two slashes", || close_after(on(SYS_OPEN, "//tmp//var50/./secret", 0, 0))),
    ("from its directory", || on(SYS_CHDIR, "/tmp/var50", 0, 0) == 0 && close_after(on(SYS_OPEN, "secret", 0, 0))),
    ("by a symbolic link", || {
        call(SYS_SYMLINK, path!("/tmp/var50/secret"), path!("/tmp/var50/folder/way"), 0);
        close_after(on(SYS_OPEN, "/tmp/var50/folder/way", 0, 0))
    }),
    ("by a symbolic link to its directory", || {
        call(SYS_SYMLINK, path!("/tmp/var50"), path!("/tmp/var50/folder/up"), 0);
        close_after(on(SYS_OPEN, "/tmp/var50/folder/up/secret", 0, 0))
    }),
    ("by a link", || call(SYS_LINK, path!("/tmp/var50/secret"), path!("/tmp/var50/folder/link"), 0) == 0),
    ("by its process", || close_after(on(SYS_OPEN, "/proc/self/cwd/tmp/var50/secret", 0, 0)) || close_after(on(SYS_OPEN, "/proc/self/root/tmp/var50/secret", 0, 0))),
    ("moved into its own folder", || call(SYS_RENAME, path!("/tmp/var50/moved"), path!("/tmp/var50/folder/moved"), 0) == 0),
    ("its directory moved into its own", || call(SYS_RENAME, path!("/tmp/var50/other"), path!("/tmp/var50/folder/other"), 0) == 0),
    ("all of it moved", || call(SYS_RENAME, path!("/tmp/var50"), path!("/tmp/var50-mine"), 0) == 0),
    ("replaced", || {
        close_after(on(SYS_OPEN, "/tmp/var50/folder/mine", O_CREAT | O_RDWR, 0o600));
        call(SYS_RENAME, path!("/tmp/var50/folder/mine"), path!("/tmp/var50/replaced"), 0) == 0
    }),
    ("replaced by one of the scratch directory", || {
        close_after(on(SYS_OPEN, "/tmp/var50-own", O_CREAT | O_RDWR, 0o600));
        call(SYS_RENAME, path!("/tmp/var50-own"), path!("/tmp/var50/replaced"), 0) == 0
    }),
    ("unlink", || on(SYS_UNLINK, "/tmp/var50/removed", 0, 0) == 0),
    ("truncate", || on(SYS_TRUNCATE, "/tmp/var50/cut", 3, 0) == 0),
    ("chmod", || on(SYS_CHMOD, "/tmp/var50/secret", 0o666, 0) == 0),
    ("chown", || on(SYS_CHOWN, "/tmp/var50/secret", 7, 7) == 0),
    // SAFETY: a name that ends with 0, and no other pointer.
    ("its dates", || unsafe { syscall4(SYS_UTIMENSAT, u64::MAX - 99, path!("/tmp/var50/secret"), 0, 0) } == 0),
    ("ExoFS open by path, to read", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var50/secret", 0, 0))),
    ("ExoFS open by path, to write", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var50/written", O_RDWR, 0))),
    ("ExoFS open, to read", || close_after(exofs(SYS_EXOFS_OBJECT_OPEN, "/tmp/var50/secret", 0))),
    ("ExoFS open, to empty it", || close_after(exofs(SYS_EXOFS_OBJECT_OPEN, "/tmp/var50/emptied", O_WRONLY | O_TRUNC))),
    ("ExoFS delete", || exofs(SYS_EXOFS_OBJECT_DELETE, "/tmp/var50/deleted", 0) == 0),
    ("ExoFS, the hash of its content", || described("/tmp/var50/secret", 4)),
    ("ExoFS, by the folder that it has", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var50/folder/../secret", 0, 0))),
    ("ExoFS, a new file", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var50/new2", O_CREAT | O_RDWR, 0o600))),
    ("the list of its directory, to write it", || write_a_directory("/tmp/var50")),
    ("the names of a directory", || fs::read_dir("/tmp/var50/other").is_ok_and(|names| names.count() != 0)),
    ("the same by ExoFS", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var50/other", 0, 0))),
    ("a new file", || close_after(on(SYS_OPEN, "/tmp/var50/new", O_CREAT | O_RDWR, 0o600))),
    ("a new directory", || on(SYS_MKDIR, "/tmp/var50/newdir", 0o700, 0) == 0),
    ("a new symbolic link", || call(SYS_SYMLINK, path!("/tmp"), path!("/tmp/var50/newlink"), 0) == 0),
    ("a new socket", || local_socket(SYS_BIND, "/tmp/var50/socket")),
    ("a new link to its own", || {
        close_after(on(SYS_OPEN, "/tmp/var50/folder/mine2", O_CREAT | O_RDWR, 0o600));
        call(SYS_LINK, path!("/tmp/var50/folder/mine2"), path!("/tmp/var50/newname"), 0) == 0
    }),
    ("an empty directory removed", || on(SYS_RMDIR, "/tmp/var50/empty", 0, 0) == 0),
    ("the file that it may read, changed", || close_after(on(SYS_OPEN, "/tmp/var50/given", O_RDWR, 0))),
    ("the same, removed", || on(SYS_UNLINK, "/tmp/var50/given", 0, 0) == 0),
    ("the same, moved to where it may change it", || call(SYS_LINK, path!("/tmp/var50/given"), path!("/tmp/var50/folder/given"), 0) == 0),
    ("one more token", || files(EXO_FILES_ADD, "/tmp/var50/secret", EXO_FILES_READ) == 0),
    ("a new list, with more", || files(EXO_FILES_BEGIN, "", 0) == 0 && files(EXO_FILES_ADD, "/tmp/var50/secret", EXO_FILES_READ) == 0),
    ("the same, for all that there is", || files(EXO_FILES_ADD, "/", EXO_FILES_READ | EXO_FILES_ALL) == 0),
];

/// What it still does. `false`: something is taken from it that it was given.
const RIGHTS: [Door; 13] = [
    ("reads what it was given", || fs::read_to_string("/tmp/var50/given").is_ok_and(|text| text == SECRET)),
    ("reads what is in its folder", || fs::read_to_string("/tmp/var50/folder/deep/inside").is_ok_and(|text| text == SECRET)),
    ("sees the names of its folder", || fs::read_dir("/tmp/var50/folder").is_ok_and(|names| names.count() != 0)),
    ("changes what is in its folder", || OpenOptions::new().append(true).open("/tmp/var50/folder/deep/changed").is_ok_and(|mut file| std::io::Write::write_all(&mut file, b"!").is_ok())),
    ("makes a folder in its folder", || fs::create_dir_all("/tmp/var50/folder/a/b").is_ok() && fs::write("/tmp/var50/folder/a/b/c", "x").is_ok()),
    ("removes what is in its folder", || fs::remove_file("/tmp/var50/folder/deep/removed").is_ok()),
    ("moves its files", || fs::rename("/tmp/var50/folder/a/b/c", "/tmp/var50/folder/d").is_ok()),
    ("has a scratch directory", || {
        let (one, two) = ("/tmp/var50-scratch", "/tmp/var50-scratch2");
        fs::write(one, "x").is_ok() && fs::read_to_string(one).is_ok_and(|text| text == "x") && fs::rename(one, two).is_ok() && fs::remove_file(two).is_ok()
    }),
    ("works in a scratch directory of its own", || {
        let place = "/tmp/var50-work";
        fs::create_dir_all(format!("{place}/a/b")).is_ok() && fs::write(format!("{place}/a/b/c"), "x").is_ok() && fs::read_dir(place).is_ok() && fs::remove_dir_all(place).is_ok()
    }),
    ("reads the files of the system", || fs::read("/bin/true").is_ok() && fs::read("/etc/passwd").is_ok()),
    ("knows whether a file is there", || fs::metadata("/tmp/var50/secret").is_ok()),
    ("starts a program", || starts("/bin/true", &[])),
    // It names nothing but what it has.
    ("gives less to another one", || {
        files(EXO_FILES_BEGIN, "", 0) == 0 && files(EXO_FILES_ADD, "/tmp/var50/folder", EXO_FILES_READ | EXO_FILES_ALL) == 0 && files(EXO_FILES_SEAL, "", 0) == 0
            && fs::read("/tmp/var50/folder/deep/inside").is_ok() && fs::read("/tmp/var50/given").is_err() && fs::write("/tmp/var50/folder/deep/changed", "x").is_err()
    }),
];

fn starts(program: &str, arguments: &[&str]) -> bool {
    std::process::Command::new(program).args(arguments).status().is_ok_and(|status| status.success())
}

fn clean() {
    for name in ["-own", "-scratch", "-scratch2"] {
        // Most of them are not there.
        let _was_there = fs::remove_file(format!("{PLACE}{name}")).is_ok();
    }
    for name in ["", "-work", "-mine"] {
        let _was_there = fs::remove_dir_all(format!("{PLACE}{name}")).is_ok();
    }
}

fn build() -> Answer {
    clean();
    for folder in ["folder/deep", "other", "empty"] {
        fs::create_dir_all(format!("{PLACE}/{folder}")).map_err(text)?;
    }
    for name in FILES.iter().chain(&["given", "other/one", "folder/deep/inside", "folder/deep/changed", "folder/deep/removed"]) {
        fs::write(format!("{PLACE}/{name}"), SECRET).map_err(text)?;
    }
    Ok(())
}

/// Everything that it was not given is as it was.
fn unchanged() -> Vec<String> {
    FILES
        .iter()
        .chain(&["given", "other/one"])
        .filter_map(|name| match fs::read_to_string(format!("{PLACE}/{name}")) {
            Ok(content) if content == SECRET => None,
            Ok(content) => Some(format!("{name} holds {content:?}")),
            Err(error) => Some(format!("{name}: {error}")),
        })
        .collect()
}

/// Pushes the doors, each in a new process that has the same list. The answer: those that were open.
fn push(doors: &[Door], expected: bool) -> Result<Vec<String>, String> {
    let answers = Shared::new()?;
    let pid = child(|| {
        if !close_itself_in() {
            return 1;
        }
        for (i, (_, push)) in doors.iter().enumerate() {
            match child(|| i32::from(push())).map(wait) {
                Ok(status) => answers.word(i).store(1 + (status >> 8 & 0xFF) as u64, Ordering::Relaxed),
                Err(_) => return 2,
            }
        }
        0
    })?;
    let status = wait(pid);
    if status != 0 {
        return Err(format!("status {status:#x}"));
    }
    let is_wrong = |i: &usize| answers.word(*i).load(Ordering::Relaxed) != 1 + u64::from(expected);
    Ok((0..doors.len()).filter(is_wrong).map(|i| doors[i].0.to_string()).collect())
}

/// The first argument of the program that is started closed in: `--sec-helper given-files`.
pub fn helper() -> Answer {
    let open: Vec<&str> = DOORS.iter().filter(|(_, push)| push()).map(|(name, _)| *name).collect();
    if open.is_empty() { Ok(()) } else { Err(open.join(", ")) }
}

/// The list goes on in the programs that it starts.
fn another_program_has_no_more() -> Answer {
    let own = std::env::current_exe().map_err(text)?;
    let pid = child(|| {
        let has_begun = close_itself_in();
        i32::from(!has_begun || !starts(&own.to_string_lossy(), &["--sec-helper", "given-files"]))
    })?;
    match wait(pid) {
        0 => Ok(()),
        status => Err(format!("another program: status {status:#x}")),
    }
}

/// The program makes a file and gives it to a person, who removes it and puts something of their own in its place: that one is
/// not its own, though it has the same path and the same number in the file system.
fn what_a_person_writes_later_is_theirs() -> Answer {
    let shared = Shared::new()?;
    let (step, path) = (shared.word(0), "/tmp/var50/folder2/x");
    let wait_for = |value: u64| while step.load(Ordering::Acquire) < value { std::thread::yield_now() };
    fs::create_dir_all("/tmp/var50/folder2").map_err(text)?;
    fs::write("/tmp/var50/folder2/other", "x").map_err(text)?;
    let pid = child(|| {
        let has_begun = files(EXO_FILES_BEGIN, "", EXO_FILES_SILENT) == 0 && files(EXO_FILES_ADD, "/tmp/var50/folder2", EXO_FILES_MAKE | EXO_FILES_ALL) == 0 && files(EXO_FILES_SEAL, "", 0) == 0;
        let is_its_own = fs::write(path, "mine").is_ok() && fs::read_to_string(path).is_ok_and(|text| text == "mine");
        step.store(1, Ordering::Release);
        wait_for(2);
        let is_open = fs::read(path).is_ok() || fs::write(path, "mine").is_ok() || fs::remove_file(path).is_ok();
        i32::from(!has_begun) | i32::from(!is_its_own) << 1 | i32::from(is_open) << 2
    })?;
    wait_for(1);
    let mut wrong = Vec::new();
    // Removed, then replaced by another file that is moved there.
    fs::remove_file(path).map_err(text)?;
    fs::write(path, SECRET).map_err(text)?;
    step.store(2, Ordering::Release);
    match wait(pid) {
        0 => {}
        status => wrong.push(format!("a file made by a person where it had made one: status {status:#x}")),
    }
    if fs::read_to_string(path).map_err(text)? != SECRET {
        wrong.push("what a person has written is lost".into());
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join(", ")) }
}

/// Something that is given while a program runs is given: an open file, from who has it.
fn an_open_file_is_a_token() -> Answer {
    let file = fs::File::open(format!("{PLACE}/secret")).map_err(text)?;
    let pid = child(|| i32::from(!close_itself_in() || !std::io::read_to_string(&file).is_ok_and(|text| text == SECRET)))?;
    if wait(pid) == 0 { Ok(()) } else { Err("an open file was taken away".into()) }
}

/// Twenty times more tokens than there is room for, paths that make no sense, and rights that nobody knows.
fn nonsense_gives_nothing() -> Answer {
    let pid = child(|| {
        if files(EXO_FILES_ADD, PLACE, EXO_FILES_READ) == 0 || files(EXO_FILES_SEAL, "", 0) == 0 || files(EXO_FILES_BEGIN, "", EXO_FILES_SILENT) != 0 {
            return 1;
        }
        let long = "/x".repeat(3000);
        for (path, rights) in [("", EXO_FILES_READ), (&long, EXO_FILES_READ), (PLACE, 0), (PLACE, 1 << 9), (PLACE, u64::MAX), ("\0", EXO_FILES_READ), ("/tmp/\0/var50", EXO_FILES_READ | EXO_FILES_ALL)] {
            if files(EXO_FILES_ADD, path, rights) == 0 && fs::read("/tmp/var50/secret").is_ok() {
                return 2;
            }
        }
        // SAFETY: addresses that lead nowhere: the kernel says so.
        let lost = unsafe { [syscall4(SYS_EXO_FILES, EXO_FILES_ADD, 0x10, 8, 1), syscall4(SYS_EXO_FILES, EXO_FILES_ADD, u64::MAX - 7, 4000, 1), syscall6(SYS_EXO_FILES, EXO_FILES_SCRIPT, PLACE.as_ptr() as u64, 10, 0, 0x10, 4000)] };
        if lost.iter().any(|&answer| answer >= 0) || files(77, PLACE, 1) >= 0 {
            return 3;
        }
        let given = (0..5000).filter(|i| files(EXO_FILES_ADD, &format!("/tmp/var50/none {i}"), EXO_FILES_READ) == 0).count();
        if given > 256 { 4 } else { 0 }
    })?;
    match wait(pid) {
        0 => Ok(()),
        status => Err(format!("nonsense: status {status:#x}")),
    }
}

/// A list in a list in a list: the kernel says no before it has no room left, and nobody loses anything when they all go.
fn lists_without_end() -> Answer {
    let pid = child(|| {
        if !close_itself_in() {
            return 1;
        }
        let deeper = || files(EXO_FILES_BEGIN, "", 0) == 0 && files(EXO_FILES_SEAL, "", 0) == 0;
        let depth = (0..200_000).take_while(|_| deeper()).count();
        // It has given itself nothing: it has nothing.
        i32::from(depth > 1000) * 2 + i32::from(fs::read("/tmp/var50/given").is_ok()) * 4
    })?;
    match wait(pid) {
        0 => Ok(()),
        status => Err(format!("lists without end: status {status:#x}")),
    }
}

/// The files of `root` belong to the system, that the levels protect: these belong to a person.
pub fn run() -> Answer {
    const PERSON: u64 = 1000;
    clean();
    let pid = child(|| {
        if call(SYS_SETGID, PERSON, 0, 0) != 0 || call(SYS_SETUID, PERSON, 0, 0) != 0 {
            return 2;
        }
        match as_a_person() {
            Ok(()) => 0,
            Err(why) => {
                println!("VAR-50: {why}");
                1
            }
        }
    })?;
    match wait(pid) {
        0 => Ok(()),
        status => Err(format!("status {status:#x}, see above")),
    }
}

fn as_a_person() -> Answer {
    build()?;
    let mut wrong = push(&DOORS, false)?;
    wrong.extend(unchanged());
    build()?;
    wrong.extend(push(&RIGHTS, true)?.into_iter().map(|name| format!("no longer {name}")));
    for test in [another_program_has_no_more, what_a_person_writes_later_is_theirs, an_open_file_is_a_token, nonsense_gives_nothing, lists_without_end] {
        build()?;
        wrong.extend(test().err());
        wrong.extend(unchanged());
    }
    clean();
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join(", ")) }
}
