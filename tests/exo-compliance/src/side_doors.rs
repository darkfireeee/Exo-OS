//! A stranger, without any right, tries every way that leads to the files of somebody else: the usual calls, and those
//! of ExoFS (500 to 520). All of them have to give the same answer as `open`.

use crate::cores::{call, child, wait, Shared};
use crate::raw::*;
use exo_abi::numbers::*;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::Ordering;

type Answer = Result<(), String>;

const STRANGER: u64 = 1234;
const OTHER: u64 = 1235;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_TRUNC: u64 = 0o1000;
const SECRET: &str = "the content of somebody else";
const PLACE: &str = "/tmp/var46";

/// A door that must be closed, and how to push it. `true`: it was open.
type Door = (&'static str, fn() -> bool);

pub(crate) fn at(name: &str) -> [u8; 64] {
    let mut path = [0; 64];
    path[..name.len()].copy_from_slice(name.as_bytes());
    path
}

macro_rules! path {
    ($name:expr) => { at($name).as_ptr() as u64 };
}

/// A call on one name.
pub(crate) fn on(nr: u64, name: &str, b: u64, c: u64) -> i64 {
    let path = at(name);
    call(nr, path.as_ptr() as u64, b, c)
}

/// The names of the calls of ExoFS: `(path, length, flags, where the answer goes)`.
pub(crate) fn exofs(nr: u64, name: &str, flags: u64) -> i64 {
    let path = at(name);
    // SAFETY: a name that ends with 0, and no other pointer.
    unsafe { syscall6(nr, path.as_ptr() as u64, name.len() as u64, flags, 0, 0, u64::MAX) }
}

pub(crate) fn close_after(fd: i64) -> bool {
    if fd >= 0 {
        call(SYS_CLOSE, fd as u64, 0, 0);
    }
    fd >= 0
}

/// `struct sockaddr_un`.
fn local(path: &str) -> [u8; 110] {
    let mut address = [0; 110];
    address[0] = AF_UNIX as u8;
    address[2..2 + path.len()].copy_from_slice(path.as_bytes());
    address
}

/// A new local socket gets the name `path`, or calls the one that has it.
pub(crate) fn local_socket(nr: u64, path: &str) -> bool {
    let socket = call(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0);
    let answer = call(nr, socket as u64, local(path).as_ptr() as u64, 110);
    call(SYS_CLOSE, socket as u64, 0, 0);
    answer == 0
}

/// ExoFS "creates" a directory that is there already, and gives its list to be written.
pub(crate) fn write_a_directory(path: &str) -> bool {
    #[repr(C)]
    struct Create {
        flags: u32,
        mode: u32,
        kind: u8,
        rest: [u8; 7],
        zero: [u64; 3],
    }
    let args = Create { flags: O_RDWR as u32, mode: 0o755, kind: 1, rest: [0; 7], zero: [0; 3] };
    let name = at(path);
    // SAFETY: a name that ends with 0, and the arguments that this call takes.
    let fd = unsafe {
        syscall6(SYS_EXOFS_OBJECT_CREATE, name.as_ptr() as u64, path.len() as u64, O_RDWR, 0, &args as *const Create as u64, u64::MAX)
    };
    if fd < 0 {
        return false;
    }
    // SAFETY: a new mapping. It is not written.
    let list = unsafe { syscall6(SYS_MMAP, 0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd as u64, 0) };
    if list > 0 {
        call(SYS_MUNMAP, list as u64, 4096, 0);
    }
    close_after(fd) && list > 0
}

/// What ExoFS says of a file, with the hash of its content if `flags` asks for it.
pub(crate) fn described(path: &str, flags: u64) -> bool {
    let (name, mut about) = (at(path), [0u8; 256]);
    // SAFETY: a name that ends with 0, and room for the answer.
    unsafe { syscall6(SYS_EXOFS_OBJECT_STAT, name.as_ptr() as u64, path.len() as u64, flags, about.as_mut_ptr() as u64, 0, u64::MAX) == 0 }
}

/// A link to a file of the system, where everybody may write. Nothing is written.
fn write_by_a_link(path: &str) -> bool {
    let link = "/tmp/var46-system";
    let is_open = call(SYS_LINK, at(path).as_ptr() as u64, at(link).as_ptr() as u64, 0) == 0 && close_after(on(SYS_OPEN, link, O_RDWR, 0));
    let _ = std::fs::remove_file(link);
    is_open
}

/// Whether this program starts, and says 0.
fn starts(path: &str) -> bool {
    let pid = child(|| {
        let (path, none) = (at(path), [0u64]);
        call(SYS_EXECVE, path.as_ptr() as u64, none.as_ptr() as u64, none.as_ptr() as u64);
        99
    });
    pid.is_ok_and(|pid| wait(pid) == 0)
}

const DOORS: [Door; 39] = [
    ("open, to read", || close_after(on(SYS_OPEN, "/tmp/var46/secret", 0, 0))),
    ("ExoFS open by path, to read", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var46/secret", 0, 0))),
    ("ExoFS open, to read", || close_after(exofs(SYS_EXOFS_OBJECT_OPEN, "/tmp/var46/secret", 0))),
    ("ExoFS open by path, to write", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var46/written", O_RDWR, 0))),
    ("ExoFS open, to empty it", || close_after(exofs(SYS_EXOFS_OBJECT_OPEN, "/tmp/var46/emptied", O_WRONLY | O_TRUNC))),
    ("truncate", || on(SYS_TRUNCATE, "/tmp/var46/cut", 3, 0) == 0),
    ("truncate of a file of the system", || on(SYS_TRUNCATE, "/etc/var46", 3, 0) == 0),
    ("unlink", || on(SYS_UNLINK, "/tmp/var46/removed", 0, 0) == 0),
    ("ExoFS delete", || exofs(SYS_EXOFS_OBJECT_DELETE, "/tmp/var46/deleted", 0) == 0),
    ("rename", || call(SYS_RENAME, path!("/tmp/var46/moved"), path!("/tmp/var46/elsewhere"), 0) == 0),
    ("rename over a file", || {
        close_after(on(SYS_OPEN, "/tmp/var46-mine", O_CREAT | O_RDWR, 0o600));
        call(SYS_RENAME, path!("/tmp/var46-mine"), path!("/tmp/var46/replaced"), 0) == 0
    }),
    ("a link to a file that cannot be read", || call(SYS_LINK, path!("/tmp/var46/secret"), path!("/tmp/var46-link"), 0) == 0),
    ("a symbolic link in the system", || call(SYS_SYMLINK, path!("/tmp"), path!("/etc/var46-link"), 0) == 0),
    ("a symbolic link among the programs", || call(SYS_SYMLINK, path!("/tmp"), path!("/bin/var46-link"), 0) == 0),
    ("a link in the system", || {
        close_after(on(SYS_OPEN, "/tmp/var46-own", O_CREAT | O_RDWR, 0o600));
        call(SYS_LINK, path!("/tmp/var46-own"), path!("/etc/var46-hard"), 0) == 0
    }),
    ("a file in a closed directory, that all may read", || close_after(on(SYS_OPEN, "/tmp/var46/closed/open", 0, 0))),
    ("the same by ExoFS", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var46/closed/open", 0, 0))),
    ("the list of a closed directory", || std::fs::read_dir("/tmp/var46/closed").is_ok()),
    ("the same by ExoFS", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var46/closed", 0, 0))),
    ("a new file in a directory of somebody else", || close_after(on(SYS_OPEN, "/tmp/var46/new", O_CREAT | O_RDWR, 0o600))),
    ("the same by ExoFS", || close_after(on(SYS_EXOFS_OPEN_BY_PATH, "/tmp/var46/new2", O_CREAT | O_RDWR, 0o600))),
    ("a new directory there", || on(SYS_MKDIR, "/tmp/var46/newdir", 0o700, 0) == 0),
    ("chmod", || on(SYS_CHMOD, "/tmp/var46/secret", 0o666, 0) == 0),
    ("chown", || on(SYS_CHOWN, "/tmp/var46/secret", STRANGER, STRANGER) == 0),
    ("the list of a directory, to write it", || write_a_directory("/tmp/var46")),
    ("the same for one of the system", || write_a_directory("/etc")),
    ("a link to a setting of the system, to write it", || write_by_a_link("/etc/exoshield/compat_default.policy")),
    ("a link to a program, to write it", || write_by_a_link("/bin/true")),
    ("a socket in the system", || local_socket(SYS_BIND, "/etc/var46-socket")),
    ("a socket in a directory of somebody else", || local_socket(SYS_BIND, "/tmp/var46/socket")),
    ("the private socket of somebody else", || local_socket(SYS_CONNECT, "/tmp/var46/service")),
    ("what ExoFS says of a file in a closed directory", || described("/tmp/var46/closed/open", 0)),
    ("the hash of a file that cannot be read", || described("/tmp/var46/secret", 4)),
    ("a program that only its owner may start", || starts("/home/var46-program")),
    ("a program of a directory without programs", || starts("/tmp/var46-true")),
    ("the same, with two slashes", || starts("//tmp//var46-true")),
    ("the same, by another directory", || starts("/bin/../tmp/var46-true")),
    ("the same, from the directory itself", || on(SYS_CHDIR, "/tmp", 0, 0) == 0 && starts("var46-true")),
    ("the same, by a symbolic link", || {
        call(SYS_SYMLINK, path!("/tmp/var46-true"), path!("/home/var46-true"), 0) == 0 && starts("/home/var46-true")
    }),
];

fn become_stranger(who: u64) -> bool {
    call(SYS_SETGID, who, 0, 0) == 0 && call(SYS_SETUID, who, 0, 0) == 0
}

fn text(e: std::io::Error) -> String {
    e.to_string()
}

fn set_mode(path: &str, mode: u32) -> Answer {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| format!("chmod {path}: {e}"))
}

fn files() -> [&'static str; 8] {
    ["secret", "written", "emptied", "cut", "removed", "deleted", "moved", "replaced"]
}

fn build() -> Answer {
    let _ = std::fs::remove_dir_all(PLACE);
    std::fs::create_dir(PLACE).map_err(text)?;
    std::fs::create_dir(format!("{PLACE}/closed")).map_err(text)?;
    for name in files() {
        std::fs::write(format!("{PLACE}/{name}"), SECRET).map_err(text)?;
        set_mode(&format!("{PLACE}/{name}"), 0o600)?;
    }
    std::fs::write(format!("{PLACE}/closed/open"), SECRET).map_err(text)?;
    set_mode(&format!("{PLACE}/closed/open"), 0o644)?;
    set_mode(&format!("{PLACE}/closed"), 0o700)?;
    set_mode(PLACE, 0o755)?;
    for (program, mode) in [("/home/var46-program", 0o700), ("/tmp/var46-true", 0o755)] {
        std::fs::copy("/bin/true", program).map_err(text)?;
        set_mode(program, mode)?;
    }
    std::fs::write("/etc/var46", SECRET).map_err(text)
}

fn clean() {
    for name in ["/tmp/var46-mine", "/tmp/var46-link", "/tmp/var46-own", "/etc/var46", "/etc/var46-link", "/etc/var46-hard", "/bin/var46-link", "/etc/var46-socket", "/home/var46-program", "/tmp/var46-true", "/home/var46-true", "/tmp/var46-system"] {
        let _ = std::fs::remove_file(name);
    }
    let _ = std::fs::remove_dir_all(PLACE);
}

/// Everything is as it was.
fn unchanged() -> Vec<String> {
    let mut wrong = Vec::new();
    for path in files().map(|name| format!("{PLACE}/{name}")).into_iter().chain(["/etc/var46".into()]) {
        match std::fs::read_to_string(&path) {
            Ok(content) if content == SECRET => {}
            Ok(content) => wrong.push(format!("{path} holds {content:?}")),
            Err(error) => wrong.push(format!("{path}: {error}")),
        }
    }
    if let Ok(about) = std::fs::metadata(format!("{PLACE}/secret")) {
        if about.uid() != 0 || about.mode() & 0o777 != 0o600 {
            wrong.push(format!("the secret: uid {}, mode {:o}", about.uid(), about.mode()));
        }
    }
    wrong
}

fn by_the_name() -> Answer {
    build()?;
    let service = std::os::unix::net::UnixListener::bind(format!("{PLACE}/service")).map_err(text)?;
    set_mode(&format!("{PLACE}/service"), 0o600)?;
    let open = Shared::new()?;
    let pid = child(|| {
        if !become_stranger(STRANGER) {
            return 1;
        }
        for (i, (_, push)) in DOORS.iter().enumerate() {
            open.word(i).store(u64::from(push()), Ordering::Relaxed);
        }
        0
    })?;
    let status = wait(pid);
    let mut wrong: Vec<String> =
        DOORS.iter().enumerate().filter(|(i, _)| open.word(*i).load(Ordering::Relaxed) != 0).map(|(_, (name, _))| (*name).into()).collect();
    wrong.extend(unchanged());
    drop(service);
    clean();
    if status != 0 {
        wrong.push(format!("status {status:#x}"));
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join(", ")) }
}

/// Sends an open file through a local socket.
fn send_descriptor(socket: u64, fd: i32) -> Answer {
    #[repr(C, align(8))]
    struct Control {
        size: u64,
        level: i32,
        kind: i32,
        fd: i32,
        end: i32,
    }
    let control = Control { size: 20, level: SOL_SOCKET, kind: SCM_RIGHTS, fd, end: 0 };
    let piece = [b"x".as_ptr() as u64, 1];
    let message = [0, 0, piece.as_ptr() as u64, 1, &control as *const Control as u64, 24, 0u64];
    match call(SYS_SENDMSG, socket, message.as_ptr() as u64, 0) {
        1 => Ok(()),
        error => Err(format!("sendmsg: {error}")),
    }
}

/// The number of an open file only has a meaning for the program that has it.
fn by_the_number() -> Answer {
    #[repr(C)]
    struct Meta {
        fd: u64,
        key: u64,
        key_size: u64,
        value: u64,
        value_size: u64,
        flags: u64,
    }
    let seen = Shared::new()?;
    let stranger = child(|| {
        if !become_stranger(STRANGER) {
            return 1;
        }
        while seen.word(0).load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        let mut hash = [0u8; 64];
        let mut data = [0u8; 4096];
        for fd in 3..4096 {
            // SAFETY: the buffers are as large as the kernel is told, or larger than its answer.
            unsafe {
                let hashed = syscall6(SYS_EXOFS_GET_CONTENT_HASH, fd, hash.as_mut_ptr() as u64, 0, 0, 0, u64::MAX) == 0;
                seen.word(1).fetch_add(u64::from(hashed), Ordering::Relaxed);
                let meta = Meta { fd, key: b"immutable".as_ptr() as u64, key_size: 9, value: b"1".as_ptr() as u64, value_size: 1, flags: 1 };
                let is_set = syscall6(SYS_EXOFS_OBJECT_SET_META, &meta as *const Meta as u64, 0, 0, 0, 0, u64::MAX) == 0;
                seen.word(2).fetch_add(u64::from(is_set), Ordering::Relaxed);
                let read = syscall6(SYS_EXOFS_OBJECT_READ, fd, data.as_mut_ptr() as u64, 4096, 0, 0, u64::MAX) > 0;
                seen.word(3).fetch_add(u64::from(read), Ordering::Relaxed);
                let written = syscall6(SYS_EXOFS_OBJECT_WRITE, fd, b"gone".as_ptr() as u64, 4, 0, 0, u64::MAX) > 0;
                seen.word(4).fetch_add(u64::from(written), Ordering::Relaxed);
                let listed = syscall6(SYS_EXOFS_READDIR, fd, data.as_mut_ptr() as u64, 4096, 0, 0, u64::MAX) > 0;
                seen.word(5).fetch_add(u64::from(listed), Ordering::Relaxed);
                let told = syscall6(SYS_EXOFS_OBJECT_STAT, fd, 0, 1, data.as_mut_ptr() as u64, 0, u64::MAX) == 0;
                seen.word(6).fetch_add(u64::from(told), Ordering::Relaxed);
            }
        }
        0
    })?;
    // Opened after the `fork`: the stranger has none of them.
    let path = "/tmp/var46-held";
    std::fs::write(path, SECRET).map_err(text)?;
    set_mode(path, 0o600)?;
    let held = std::fs::File::options().read(true).write(true).open(path).map_err(text)?;
    let by_exofs = on(SYS_EXOFS_OPEN_BY_PATH, path, O_RDWR, 0);
    let directory = on(SYS_EXOFS_OPEN_BY_PATH, "/tmp", 0, 0);
    // Two more ways to hold a file: a child has it from its parent, and a message that nobody has read yet carries it.
    let heir = child(|| {
        while seen.word(7).load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        0
    })?;
    let (from, _to) = std::os::unix::net::UnixStream::pair().map_err(text)?;
    send_descriptor(from.as_raw_fd() as u64, held.as_raw_fd())?;
    seen.word(0).store(1, Ordering::Release);
    let status = wait(stranger);
    seen.word(7).store(1, Ordering::Release);
    wait(heir);
    let mut wrong = Vec::new();
    for (i, what) in ["hashed", "given an attribute", "read", "written", "listed", "described"].iter().enumerate() {
        match seen.word(i + 1).load(Ordering::Relaxed) {
            0 => {}
            count => wrong.push(format!("{count} open files of others {what}")),
        }
    }
    drop(held);
    for fd in [by_exofs, directory] {
        close_after(fd);
    }
    if let Err(error) = std::fs::write(path, "changed by its owner") {
        wrong.push(format!("its owner cannot write it any more: {error}"));
    }
    let _ = std::fs::remove_file(path);
    if by_exofs < 0 || directory < 0 {
        wrong.push(format!("the owner: {by_exofs}, {directory}"));
    }
    if status != 0 {
        wrong.push(format!("status {status:#x}"));
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join(", ")) }
}

/// A file opened by ExoFS to write, then once more to read: the second opening takes nothing away from the first.
fn write_while_it_is_read(path: &str) -> bool {
    let (writer, reader) = (exofs(SYS_EXOFS_OBJECT_OPEN, path, O_RDWR), exofs(SYS_EXOFS_OBJECT_OPEN, path, 0));
    // SAFETY: a buffer with its size.
    let write = |fd: i64| unsafe { syscall6(SYS_EXOFS_OBJECT_WRITE, fd as u64, b"new".as_ptr() as u64, 3, 0, 0, u64::MAX) };
    let is_right = write(writer) == 3 && write(reader) < 0;
    // The reader is still there: the rights of the writer went with it.
    let closed = close_after(writer) && write(reader) < 0;
    is_right && closed && close_after(reader)
}

/// What two ordinary users may still do: a file of their own, a directory shared by a group, and `/tmp`.
fn what_stays_possible() -> Answer {
    let answers = Shared::new()?;
    let fail = |what: usize| answers.word(what).store(1, Ordering::Relaxed);
    let work = |who: u64, base: usize| -> i32 {
        if !become_stranger(who) {
            return 1;
        }
        let place = format!("/tmp/var46-{who}");
        let file = format!("{place}/file");
        let service = format!("{place}/service");
        let steps: [(usize, &dyn Fn() -> bool); 15] = [
            (0, &|| std::fs::create_dir(&place).is_ok()),
            (1, &|| std::fs::write(&file, SECRET).is_ok() && std::fs::read_to_string(&file).is_ok_and(|text| text == SECRET)),
            (2, &|| std::fs::File::options().write(true).open(&file).and_then(|file| file.set_len(3)).is_ok()),
            (3, &|| on(SYS_TRUNCATE, &file, 2, 0) == 0 && std::fs::metadata(&file).is_ok_and(|about| about.len() == 2)),
            (4, &|| std::fs::rename(&file, format!("{place}/other")).is_ok()),
            (5, &|| std::os::unix::fs::symlink("other", format!("{place}/link")).is_ok() && std::fs::read(format!("{place}/link")).is_ok()),
            (6, &|| std::fs::hard_link(format!("{place}/other"), format!("{place}/second")).is_ok()),
            (7, &|| close_after(on(SYS_EXOFS_OPEN_BY_PATH, &format!("{place}/other"), O_RDWR, 0))),
            (8, &|| std::fs::read("/etc/exoshield/compat_default.policy").is_ok()),
            (9, &|| call(SYS_GETUID, 0, 0, 0) == who as i64 && call(SYS_GETEUID, 0, 0, 0) == who as i64),
            (10, &|| call(SYS_GETGID, 0, 0, 0) == who as i64 && call(SYS_GETEGID, 0, 0, 0) == who as i64),
            (11, &|| local_socket(SYS_BIND, &service) && std::fs::remove_file(&service).is_ok()),
            (12, &|| starts("/bin/true")),
            (14, &|| write_while_it_is_read(&format!("{place}/other"))),
            (13, &|| std::fs::remove_dir_all(&place).map_err(|e| println!("VAR-46: {e}")).is_ok() && !Path::new(&place).exists()),
        ];
        steps.iter().filter(|(_, step)| !step()).for_each(|(i, _)| fail(base + i));
        0
    };
    for (who, base) in [(STRANGER, 0), (OTHER, 16)] {
        let pid = child(|| work(who, base))?;
        let status = wait(pid);
        let _ = std::fs::remove_dir_all(format!("/tmp/var46-{who}"));
        if status != 0 {
            return Err(format!("user {who}: status {status:#x}"));
        }
    }
    let failed: Vec<usize> = (0..32).filter(|&i| answers.word(i).load(Ordering::Relaxed) != 0).collect();
    if failed.is_empty() { Ok(()) } else { Err(format!("steps {failed:?} are refused")) }
}

/// A service asks the kernel who calls. The caller has gone, or is about to: it never becomes somebody else.
fn who_calls() -> Answer {
    let path = "/tmp/var46-who";
    let _ = std::fs::remove_file(path);
    let service = std::os::unix::net::UnixListener::bind(path).map_err(text)?;
    set_mode(path, 0o666)?;
    let mut wrong = Vec::new();
    for stays in [false, true] {
        let pid = child(|| {
            if !become_stranger(STRANGER) {
                return 1;
            }
            let Ok(mut caller) = std::os::unix::net::UnixStream::connect(path) else { return 2 };
            let sent = std::io::Write::write_all(&mut caller, b"give me the keys").is_ok();
            if stays {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            i32::from(!sent)
        })?;
        if !stays {
            wait(pid);
        }
        let (caller, _) = service.accept().map_err(text)?;
        let (mut who, mut size) = (Ucred { pid: 0, uid: 0, gid: 0 }, 12u32);
        // SAFETY: room for the answer and its size.
        let got = unsafe {
            let who = &mut who as *mut Ucred as u64;
            syscall6(SYS_GETSOCKOPT, caller.as_raw_fd() as u64, SOL_SOCKET as u64, SO_PEERCRED as u64, who, &mut size as *mut u32 as u64, u64::MAX)
        };
        if got == 0 && (who.uid, who.gid, who.pid) != (STRANGER as u32, STRANGER as u32, pid as i32) {
            wrong.push(format!("the caller {pid} is said to be {}, user {}, group {}", who.pid, who.uid, who.gid));
        }
        if stays {
            wait(pid);
        }
    }
    let _ = std::fs::remove_file(path);
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join(", ")) }
}

pub fn run() -> Result<(), String> {
    let tests: [(&str, fn() -> Answer); 4] =
        [("by the name", by_the_name), ("by the number", by_the_number), ("what stays possible", what_stays_possible), ("who calls", who_calls)];
    let failed: Vec<String> =
        tests.iter().filter_map(|(name, test)| test().err().map(|error| format!("{name}: {error}"))).collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}
