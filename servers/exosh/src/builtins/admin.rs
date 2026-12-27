//! `admin settings COMMAND`, `admin programs COMMAND`, `admin log`, `admin disk check`, `admin restart SERVER`,
//! `admin release NUMBER`, `admin release PATH`, `admin switch`, `admin --password`.
//!
//! The session has no right on the system, and nobody has them all: the password of the administrator gives one command a
//! token for one part of the system. `init` checks it and starts the command itself: the shell only carries both. Nobody but
//! the shell of the console is listened to.

use crate::terminal::{read_shell_key_poll, set_tty_echo};
use crate::types::{ShellKey, ShellState};
use crate::util::{absolute_path, first_token, print_errno, write_all, PATH_MAX};
use exo_syscall_abi as syscall;

const INIT_ENDPOINT: u64 = 1;
const ADMIN_SET: u32 = 11;
const ADMIN_RUN: u32 = 12;
const LONGEST: usize = 64;

#[repr(C)]
struct Reply {
    status: i64,
    data: [u8; 56],
}

/// Letters that are not shown, and that do not stay in the memory of the shell.
struct Secret {
    bytes: [u8; LONGEST],
    size: usize,
}

impl Secret {
    const EMPTY: Self = Self { bytes: [0; LONGEST], size: 0 };

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.size]
    }
}

fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: a valid reference.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.bytes);
    }
}

/// `None`: Ctrl-C.
fn ask(question: &str) -> Option<Secret> {
    write_all(question.as_bytes());
    set_tty_echo(false);
    let mut secret = Secret::EMPTY;
    let answer = loop {
        match read_shell_key_poll() {
            Some(ShellKey::Enter) => break Some(secret),
            Some(ShellKey::Interrupt | ShellKey::EndOfFile) => break None,
            Some(ShellKey::Backspace) => secret.size = secret.size.saturating_sub(1),
            Some(ShellKey::Char(letter)) if secret.size < LONGEST => {
                secret.bytes[secret.size] = letter;
                secret.size += 1;
            }
            Some(_) => {}
            None => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    };
    set_tty_echo(true);
    write_all(b"\n");
    answer
}

/// Sends a password and what goes with it, and waits for the answer: that of a command comes when it has ended.
fn ask_init(kind: u32, password: &Secret, rest: &[u8]) -> Result<u32, i64> {
    let own = std::process::id();
    let is_ready = syscall::wait_for_answers(own);
    // Without a mailbox or without a token, nobody was asked anything: this is not a wrong password.
    if is_ready < 0 {
        return Err(syscall::EPERM);
    }
    let mut content = [0u8; syscall::TOKEN_MESSAGE_SIZE];
    let start = 1 + password.size;
    let end = start + rest.len();
    content.get_mut(start..end).ok_or(syscall::E2BIG)?.copy_from_slice(rest);
    content[0] = password.size as u8;
    content[1..start].copy_from_slice(password.as_bytes());
    let sent = syscall::send_with_token(INIT_ENDPOINT, kind, &content[..end], 1000);
    wipe(&mut content);
    if sent < 0 {
        return Err(if sent == syscall::EACCES { syscall::EPERM } else { sent });
    }
    let flags = syscall::IPC_FLAG_TIMEOUT | 1000;
    let mut reply = Reply { status: 0, data: [0; 56] };
    loop {
        // SAFETY: the kernel writes at most the size of `reply`.
        let size = unsafe {
            syscall::syscall4(syscall::SYS_IPC_RECV, own.into(), &mut reply as *mut Reply as u64, size_of::<Reply>() as u64, flags)
        };
        match size {
            syscall::ETIMEDOUT | syscall::EINTR => {}
            size if size < 0 => return Err(size),
            _ if reply.status < 0 => return Err(reply.status),
            _ => return Ok(u32::from_le_bytes([reply.data[0], reply.data[1], reply.data[2], reply.data[3]])),
        }
    }
}

/// A new password, given twice.
fn choose(old: &Secret) -> Option<Secret> {
    let new = ask("New password of the administrator (8 letters or more): ")?;
    let again = ask("Again: ")?;
    if new.as_bytes() != again.as_bytes() {
        write_all(b"admin: they are not the same\n");
        return None;
    }
    match ask_init(ADMIN_SET, old, new.as_bytes()) {
        Ok(_) => Some(new),
        Err(syscall::EINVAL) => {
            write_all(b"admin: too short\n");
            None
        }
        Err(error) => {
            print_errno(b"admin", error);
            None
        }
    }
}

/// What `init` understands: a letter, then the command.
fn request_of(rest: &[u8], cwd: &[u8]) -> Option<Vec<u8>> {
    let (right, command) = rest.split_at(rest.iter().position(|&byte| byte == b' ').unwrap_or(rest.len()));
    let command = command.trim_ascii();
    match right {
        b"switch" => return command.is_empty().then(|| b"x".to_vec()),
        b"log" if command.is_empty() => return Some(b"lcat /var/log/system.log".to_vec()),
        // A file, and not the number of a program: `init` does not know in which folder the shell is.
        b"release" if !command.first()?.is_ascii_digit() => {
            let mut path = [0u8; PATH_MAX];
            let size = absolute_path(cwd, first_token(command).0, &mut path)?;
            return Some([b"f", &path[..size]].concat());
        }
        _ => {}
    }
    let letter = match right {
        b"settings" => b's',
        b"programs" => b'p',
        b"disk" => b'd',
        b"log" => b'l',
        b"restart" => b'r',
        b"release" => b'f',
        _ => return None,
    };
    let before: &[u8] = if letter == b'd' { b"exo disk " } else { b"" };
    (!command.is_empty()).then(|| [&[letter], before, command].concat())
}

pub fn cmd_admin(rest: &[u8], state: &mut ShellState) {
    state.last_status = 1;
    let rest = rest.trim_ascii();
    let changes = rest == b"--password";
    let request = request_of(rest, state.cwd());
    if request.is_none() && !changes {
        write_all(b"admin settings COMMAND   changes the settings (/etc)\n");
        write_all(b"admin programs COMMAND   changes the programs (/bin, /lib, /usr, /apps)\n");
        write_all(b"admin log [COMMAND]      reads what the system says (/var/log)\n");
        write_all(b"admin disk check|repair  checks the disk\n");
        write_all(b"admin restart SERVER     starts a server again\n");
        write_all(b"admin release NUMBER     lets a program that is held go on, `always` after it: and does not hold it for that again\n");
        write_all(b"admin release PATH       opens a file again, that was closed for what it holds\n");
        write_all(b"admin switch             starts the kernel again under the programs (ExoPhoenix)\n");
        write_all(b"admin --password         changes the password\n");
        state.last_status = 2;
        return;
    }
    let mut answer = Err(syscall::ENOENT);
    // An empty password only asks whether there is one.
    let mut password = Secret::EMPTY;
    let asked = ask_init(ADMIN_SET, &password, b"");
    let is_new = match asked {
        Err(syscall::EACCES) => false,
        Err(syscall::EINVAL) => true,
        Err(syscall::EPERM) => return write_all(b"admin: only for the shell of the console\n"),
        // No password is asked for nothing.
        Err(error) => return print_errno(b"admin", error),
        Ok(_) => return print_errno(b"admin", syscall::EPROTO),
    };
    if is_new {
        write_all(b"This machine has no administrator yet.\n");
        let Some(new) = choose(&password) else { return };
        password = new;
        if changes {
            state.last_status = 0;
            return;
        }
    }
    for _ in 0..3 {
        if !is_new {
            let Some(typed) = ask("Password of the administrator: ") else { return };
            password = typed;
        }
        if changes {
            // Shows that the old one is right before the new one is asked.
            match ask_init(ADMIN_SET, &password, b"") {
                Err(syscall::EINVAL) => {
                    state.last_status = i32::from(choose(&password).is_none());
                    return;
                }
                other => answer = other,
            }
        } else {
            answer = ask_init(ADMIN_RUN, &password, request.as_deref().unwrap_or_default());
        }
        if answer != Err(syscall::EACCES) {
            break;
        }
        write_all(b"admin: wrong password\n");
    }
    match answer {
        Ok(status) => {
            state.last_status = status as i32;
            if rest == b"switch" {
                write_all(b"ExoPhoenix switch completed.\n");
            }
        }
        Err(syscall::EACCES) => {}
        Err(syscall::EAGAIN) => write_all(b"admin: too many wrong passwords, wait a little\n"),
        Err(syscall::ESRCH) => write_all(b"admin: no such server\n"),
        Err(syscall::ETXTBSY) => write_all(b"admin: a program is still writing in this file\n"),
        Err(syscall::E2BIG) => write_all(b"admin: this command is too long: put it in a file\n"),
        Err(error) => print_errno(b"admin", error),
    }
}
