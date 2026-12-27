//! What the administrator does, for the shell of the console: see `admin.rs`.
//!
//! There is no account that may do everything. The password opens one thing, once: the kernel gives the command a token for
//! one part of the system (`security/capability/places.rs`), that dies with it or after a few minutes. For all the rest, the
//! command is a program of the user, without the network. What the system itself runs (`/sbin`) and the keys cannot be changed
//! from a running system at all. The command runs in front of the terminal, and the shell gets its answer once it has ended.
//!
//! The first time, the shell gives a new password instead: whoever is at the console of a machine without one is its owner.

use super::{protocol, syscall};
use argon2::Block;
use exo_init_server::service_table::SESSION_USER;
use exo_init_server::admin::{read_request, Record, Tries, BLOCKS, RECORD_SIZE};

/// Not in `/etc/exo`: with a signed system, only what was signed is read there, and the password would be forgotten.
const FILE: &[u8] = b"/var/lib/exo/admin.key\0";
const FOLDER: &[u8] = b"/var/lib/exo\0";
const SHELL: &[u8] = b"/bin/exosh\0";
const TERMINAL: &[u8] = b"/dev/tty\0";
const TIOCSPGRP: u64 = 0x5410;

struct Console {
    tries: Tries,
    /// The process that runs, and who waits for it.
    running: Option<(u32, u32)>,
}

static CONSOLE: spin::Mutex<Console> = spin::Mutex::new(Console { tries: Tries::new(), running: None });

fn call(nr: u64, a: u64, b: u64, c: u64) -> i64 {
    // SAFETY: the callers give paths that end with 0, and buffers with their size.
    unsafe { syscall::syscall3(nr, a, b, c) }
}

/// `Ok(None)`: this machine has no administrator yet. One whose record cannot be read has one: nobody else takes the place.
fn record() -> Result<Option<Record>, i64> {
    const O_NOFOLLOW: u64 = 0o400_000;
    let file = match call(syscall::SYS_OPEN, FILE.as_ptr() as u64, O_NOFOLLOW, 0) {
        syscall::ENOENT => return Ok(None),
        error @ ..0 => return Err(error),
        file => file as u64,
    };
    let mut bytes = [0u8; RECORD_SIZE];
    let size = call(syscall::SYS_READ, file, bytes.as_mut_ptr() as u64, RECORD_SIZE as u64);
    call(syscall::SYS_CLOSE, file, 0, 0);
    let record = Record::from_bytes(&bytes).filter(|_| size == RECORD_SIZE as i64);
    record.map(Some).ok_or(syscall::EIO)
}

fn keep(record: &Record) -> i64 {
    const NEW: u64 = 1 | 0o100 | 0o1000 | 0o400_000;
    call(syscall::SYS_MKDIR, FOLDER.as_ptr() as u64, 0o700, 0);
    let file = call(syscall::SYS_OPEN, FILE.as_ptr() as u64, NEW, 0o600);
    if file < 0 {
        return file;
    }
    let bytes = record.to_bytes();
    let size = call(syscall::SYS_WRITE, file as u64, bytes.as_ptr() as u64, RECORD_SIZE as u64);
    let saved = call(syscall::SYS_FSYNC, file as u64, 0, 0);
    call(syscall::SYS_CLOSE, file as u64, 0, 0);
    if size == RECORD_SIZE as i64 { saved } else { syscall::EIO }
}

/// The memory that a password is mixed in: taken for that time only, and wiped.
fn with_memory<T>(work: impl FnOnce(&mut [Block]) -> T) -> Result<T, i64> {
    const SIZE: u64 = (BLOCKS * size_of::<Block>()) as u64;
    const READ_WRITE: u64 = 3;
    const PRIVATE_ANONYMOUS: u64 = 0x22;
    // SAFETY: a new place, that the kernel chooses.
    let at = unsafe { syscall::syscall6(syscall::SYS_MMAP, 0, SIZE, READ_WRITE, PRIVATE_ANONYMOUS, u64::MAX, 0) };
    if at <= 0 {
        return Err(syscall::ENOMEM);
    }
    // SAFETY: `BLOCKS` blocks that are ours, full of zeros: a good value for numbers. Pages are more aligned than them.
    let memory = unsafe { core::slice::from_raw_parts_mut(at as *mut Block, BLOCKS) };
    let done = work(memory);
    memory.fill(Block::default());
    call(syscall::SYS_MUNMAP, at as u64, SIZE, 0);
    Ok(done)
}

/// Checks a password. `Ok(false)`: there is none yet.
fn check(password: &[u8]) -> Result<bool, i64> {
    let Some(record) = record()? else { return Ok(false) };
    if password.is_empty() {
        // Only asks whether there is one: not a try.
        return Err(syscall::EACCES);
    }
    let mut console = CONSOLE.lock();
    let now = super::boot_sequence::monotonic_ms();
    console.tries.may_try(now).map_err(|_| syscall::EAGAIN)?;
    let is_right = with_memory(|memory| record.accepts(password, memory))?;
    // The try itself takes a while: it does not count as waiting.
    console.tries.note(is_right, super::boot_sequence::monotonic_ms());
    if is_right { Ok(true) } else { Err(syscall::EACCES) }
}

/// Whether this password opens the screen of the desktop. `ENOENT`: nobody has chosen one yet.
pub fn may_open(payload: &[u8]) -> i64 {
    let Some((password, _)) = read_request(payload) else { return syscall::EINVAL };
    match check(password) {
        Ok(true) => 0,
        Ok(false) => syscall::ENOENT,
        Err(error) => error,
    }
}

/// The old password, if there is one, then the new one instead of a command.
pub fn set_password(payload: &[u8]) -> i64 {
    let Some((old, new)) = read_request(payload) else { return syscall::EINVAL };
    if let Err(error) = check(old) {
        return error;
    }
    let mut salt = [0u8; 16];
    if call(syscall::SYS_GETRANDOM, salt.as_mut_ptr() as u64, 16, 0) != 16 {
        return syscall::EIO;
    }
    match with_memory(|memory| Record::new(new, salt, memory)) {
        Ok(Some(record)) => keep(&record),
        Ok(None) => syscall::EINVAL,
        Err(error) => error,
    }
}

/// Gives the terminal to a group of processes. 0: back to the shell.
fn put_in_front(group: u32) {
    let terminal = call(syscall::SYS_OPEN, TERMINAL.as_ptr() as u64, 2, 0);
    if terminal >= 0 {
        call(syscall::SYS_IOCTL, terminal as u64, TIOCSPGRP, group.into());
        call(syscall::SYS_CLOSE, terminal as u64, 0, 0);
    }
}

pub enum Answer<'a> {
    Now(i64),
    /// When the command ends.
    Later,
    Restart(&'a [u8]),
    /// A program that `exo_shield` has confined or holds goes on. `true`: and is not held for that again.
    Release(u32, bool),
}

/// Password, then a letter for the right that is asked, then a command or the name of a server.
pub fn run(payload: &[u8], asked_by: u32) -> Answer<'_> {
    let Some((password, request)) = read_request(payload) else { return Answer::Now(syscall::EINVAL) };
    let Some((&right, request)) = request.split_first() else { return Answer::Now(syscall::EINVAL) };
    // `Place`, in the kernel.
    let place = match right {
        b's' => Some(1),
        b'p' => Some(2),
        b'd' => Some(3),
        b'l' => Some(4),
        b'r' | b'f' | b'x' => None,
        _ => return Answer::Now(syscall::EINVAL),
    };
    if request.is_empty() != (right == b'x') {
        return Answer::Now(syscall::EINVAL);
    }
    if CONSOLE.lock().running.is_some() {
        return Answer::Now(syscall::EBUSY);
    }
    match check(password) {
        Ok(true) => {}
        Ok(false) => return Answer::Now(syscall::ENOENT),
        Err(error) => return Answer::Now(error),
    }
    let Some(place) = place else {
        let text = core::str::from_utf8(request).unwrap_or_default();
        let (text, is_for_ever) = text.strip_suffix(" always").map_or((text, false), |text| (text, true));
        let number = text.trim().parse().ok();
        return match (right, number) {
            (b'r', _) => Answer::Restart(request),
            (b'x', _) => Answer::Now(switch()),
            _ if request.starts_with(b"/") => Answer::Now(open_again(request)),
            (_, Some(pid)) => Answer::Release(pid, is_for_ever),
            _ => Answer::Now(syscall::EINVAL),
        };
    };
    match start(request, place) {
        child @ 1.. => {
            CONSOLE.lock().running = Some((child as u32, asked_by));
            put_in_front(child as u32);
            Answer::Later
        }
        error => Answer::Now(error),
    }
}

/// ExoPhoenix gives the machine a kernel that it has checked again. The programs go on. 0, or an error.
fn switch() -> i64 {
    /// `PHOENIX_REASON_FORCE_SYSCALL`, in the kernel.
    const ASKED: u64 = 1;
    call(syscall::SYS_EXO_PHOENIX_FORCE, ASKED, 0, 0)
}

/// Opens again a file that `exo_shield` has closed to everybody. The kernel asks it to keep what the file holds. 0, or an error.
fn open_again(path: &[u8]) -> i64 {
    /// `sys_exo_shield_drain`, in the kernel.
    const FORGIVE: u64 = 20 << 32;
    let mut text = [0u8; syscall::IPC_INLINE_PAYLOAD_SIZE];
    // The end stays 0.
    let Some(place) = text[..syscall::IPC_INLINE_PAYLOAD_SIZE - 1].get_mut(..path.len()) else { return syscall::E2BIG };
    place.copy_from_slice(path);
    call(syscall::SYS_EXO_SHIELD_DRAIN, text.as_ptr() as u64, 0, FORGIVE)
}

/// Asks `exo_shield` to let a program go. 0, or an error.
pub fn release(pid: u32, is_for_ever: bool) -> i64 {
    let mut request = protocol::InitRequest::zeroed();
    request.msg_type = syscall::SHIELD_RELEASE;
    request.payload[..4].copy_from_slice(&pid.to_le_bytes());
    request.payload[4] = is_for_ever.into();
    let size = size_of::<protocol::InitRequest>() as u64;
    let flags = syscall::ipc_send_timeout_flags(200);
    // SAFETY: `request` lives through the call, with its size.
    let sent = unsafe {
        syscall::syscall6(syscall::SYS_IPC_SEND, syscall::SHIELD_ENDPOINT, &raw const request as u64, size, flags, 0, 0)
    };
    // There is no answer, `init` does not wait for anybody: `exo shield` shows what is done.
    sent.min(0)
}

/// Starts a command of the user with a token for one place. Returns its number, or an error.
fn start(command: &[u8], place: u64) -> i64 {
    const SECONDS: u64 = 10 * 60;
    /// Everything a command of the shell needs: neither the network, nor another user.
    const PROMISES: u64 = {
        const INET: u64 = 1 << 5;
        const DNS: u64 = 1 << 7;
        const ID: u64 = 1 << 11;
        const ROUTE: u64 = 1 << 12;
        ((1 << 19) - 1) & !(INET | DNS | ID | ROUTE)
    };
    const NO_SERVICE: u64 = 255;
    let mut text = [0u8; syscall::IPC_INLINE_PAYLOAD_SIZE];
    text[..command.len()].copy_from_slice(command);
    let arguments = [b"exosh\0".as_ptr() as u64, b"-c\0".as_ptr() as u64, text.as_ptr() as u64, 0];
    let environment = [b"HOME=/home/user\0".as_ptr() as u64, b"USER=user\0".as_ptr() as u64, 0];
    // SAFETY: the child only makes the calls below, and never comes back.
    let child = unsafe { syscall::syscall0(syscall::SYS_VFORK) };
    if child != 0 {
        super::log::service_pid(b"init: command of the administrator ", "exosh", child as u32);
        return child;
    }
    call(syscall::SYS_SETPGID, 0, 0, 0);
    // With the rights of `init`, it must not go any further.
    let user = SESSION_USER.into();
    if call(syscall::SYS_EXO_SERVICE_BEGIN, NO_SERVICE, user, user) == 0
        && call(syscall::SYS_EXO_PLACE_GRANT, place, SECONDS, 0) == 0
        && call(syscall::SYS_EXO_PLEDGE, PROMISES, 0, 0) == 0
    {
        call(syscall::SYS_EXECVE, SHELL.as_ptr() as u64, arguments.as_ptr() as u64, environment.as_ptr() as u64);
    }
    loop {
        call(syscall::SYS_EXIT_GROUP, 127, 0, 0);
    }
}

/// A child of `init` has ended, with this status of `wait`.
pub fn note_child_exit(pid: u32, status: u32) {
    let mut console = CONSOLE.lock();
    let Some((_, asked_by)) = console.running.filter(|&(running, _)| running == pid) else { return };
    console.running = None;
    drop(console);
    put_in_front(0);
    let code = if status & 0x7F == 0 { status >> 8 & 0xFF } else { 128 + (status & 0x7F) };
    let mut reply = protocol::InitReply::ok();
    reply.data[..4].copy_from_slice(&code.to_le_bytes());
    protocol::send_reply(asked_by, &reply);
}
