//! `exo shield`: what `exo_shield` has seen, and what it has done.

use crate::types::ShellState;
use crate::util::{print_errno, write_all};
use exo_syscall_abi as syscall;

#[repr(C)]
struct Reply {
    status: i64,
    data: [u8; 56],
}

impl Reply {
    fn u32(&self, at: usize) -> u32 {
        u32::from_le_bytes([0, 1, 2, 3].map(|i| self.data[at + i]))
    }

    fn u64(&self, at: usize) -> u64 {
        u64::from(self.u32(at)) | u64::from(self.u32(at + 4)) << 32
    }
}

fn ask(kind: u32, number: u32) -> Result<Reply, i64> {
    let own = std::process::id();
    let is_ready = syscall::wait_for_answers(own);
    if is_ready < 0 {
        return Err(is_ready);
    }
    let sent = syscall::send_with_token(syscall::SHIELD_ENDPOINT, kind, &number.to_le_bytes(), 1000);
    if sent < 0 {
        return Err(sent);
    }
    let mut reply = Reply { status: 0, data: [0; 56] };
    match syscall::recv_ipc_timeout(own.into(), &mut reply, 1000) {
        Ok(true) if reply.status == 0 => Ok(reply),
        Ok(true) => Err(reply.status),
        Ok(false) => Err(syscall::ETIMEDOUT),
        Err(error) => Err(error),
    }
}

/// `judge::Why`.
fn reason(why: u8) -> &'static str {
    match why {
        1 => "wanted to change the system",
        2 => "wanted a file that is not its own",
        3 => "started a program that is not signed",
        4 => "used a call that it had given up",
        5 => "wrote to a server that does not listen to it",
        6 => "wanted to run data as code",
        7 => "showed a key or a token that is not its own",
        8 => "crashed",
        9 => "has children that crash again and again",
        10 => "tries every door of the network",
        11 => "gives its keyboard and its screen to the network",
        12 => "was turning files into noise, as those who ask for a ransom",
        13 => "was sending many files away",
        15 => "was emptying file after file",
        _ => "?",
    }
}

fn since(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds / 60),
        _ => format!("{} h", seconds / 3600),
    }
}

/// `judge::Why::DangerousFile`.
const DANGEROUS_FILE: u8 = 14;

fn rule(number: u32) -> String {
    match ask(syscall::SHIELD_RULE, number) {
        Ok(reply) => String::from_utf8_lossy(reply.data[..24].split(|&byte| byte == 0).next().unwrap_or_default()).into_owned(),
        Err(_) => "something dangerous".into(),
    }
}

/// `exo shield activity`: what each command has done with the files and the network, whether anything is wrong with it or not.
pub fn activity(state: &mut ShellState) {
    write_all(b"  pid name               age s folders starts   read   KiB   made changed spoiled convert noise removed renamed KiB sent connect erased\n");
    for rank in 0..64 {
        let (Ok(who), Ok(what)) = (ask(syscall::SHIELD_STORY, 2 * rank), ask(syscall::SHIELD_STORY, 2 * rank + 1)) else { break };
        let count = |i: usize| what.u32(4 * i);
        let name = String::from_utf8_lossy(who.data[24..48].split(|&byte| byte == 0).next().unwrap_or_default()).into_owned();
        let line = format!(
            "{:>5} {name:<16} {:>7}.{:<1} {:>7} {:>6} {:>6} {:>5} {:>6} {:>7} {:>7} {:>7} {:>5} {:>7} {:>7} {:>8} {:>7} {:>6}\n",
            who.u32(0), who.u64(8) / 1000, who.u64(8) / 100 % 10, who.u32(4), count(0), count(1), count(2) / 1024, count(3), count(4), count(5),
            count(6), count(7), count(8), count(9), count(10) / 1024, count(11), count(12),
        );
        write_all(line.as_bytes());
    }
    state.last_status = 0;
}

/// `exo shield end NUMBER`: a program that is held, with all that it has started.
pub fn end(number: &str, state: &mut ShellState) {
    let error = match number.parse() {
        Ok(number) => ask(syscall::SHIELD_END, number).err(),
        Err(_) => Some(syscall::EINVAL),
    };
    match error {
        Some(syscall::ESRCH) => write_all(b"exo shield: this program is not held\n"),
        Some(error) => print_errno(b"exo shield", error),
        None => {}
    }
    state.last_status = i32::from(error.is_some());
}

/// `exo shield scan PATH`: what is in a file, or in all those of a folder. The shell opens them with the rights of the person.
pub fn scan(path: &str, state: &mut ShellState) {
    let mut folders = vec![std::path::PathBuf::from(path)];
    let (mut looked, mut dangerous, mut closed) = (0u32, 0u32, 0u32);
    while let Some(next) = folders.pop() {
        let Ok(kind) = std::fs::symlink_metadata(&next) else {
            closed += 1;
            continue;
        };
        if kind.is_dir() {
            match std::fs::read_dir(&next) {
                Ok(entries) => folders.extend(entries.flatten().map(|entry| entry.path())),
                Err(_) => closed += 1,
            }
            continue;
        }
        let Some(file) = Some(()).filter(|()| kind.is_file()).and_then(|()| std::fs::File::open(&next).ok()) else {
            closed += u32::from(kind.is_file());
            continue;
        };
        match ask(syscall::SHIELD_LOOK, std::os::fd::AsRawFd::as_raw_fd(&file) as u32) {
            Ok(reply) => {
                looked += 1;
                if let Some(number) = reply.u32(0).checked_sub(1) {
                    dangerous += 1;
                    write_all(format!("{}: {}\n", next.display(), rule(number)).as_bytes());
                }
            }
            Err(_) => closed += 1,
        }
    }
    write_all(format!("{looked} files looked at, {dangerous} dangerous, {closed} that could not be read\n").as_bytes());
    state.last_status = i32::from(dangerous != 0);
}

pub fn show(state: &mut ShellState) {
    let status = match ask(syscall::SHIELD_STATUS, 0) {
        Ok(status) => status,
        Err(error) => {
            print_errno(b"exo shield", error);
            state.last_status = 1;
            return;
        }
    };
    let (lines, confined, now) = (status.u32(0), status.u32(4), status.u64(24));
    write_all(format!("{confined} programs held or confined, {} refusals heard, {} lost\n", status.u64(8), status.u64(16)).as_bytes());
    for rank in 0..lines {
        let Ok(line) = ask(syscall::SHIELD_LINE, rank) else { break };
        let (pid, times, at) = (line.u32(0), line.u32(4), line.u64(8));
        let [why, verdict, is_over] = [16, 17, 18].map(|at| line.data[at]);
        let name = line.data[24..48].split(|&byte| byte == 0).next().unwrap_or_default();
        let done = match (verdict, is_over) {
            (3, _) => ", stopped",
            (2, 0) => ", CONFINED",
            (2, _) => ", was confined",
            (4, 0) => ", HELD",
            (4, 1) => ", was held",
            (4, _) => ", goes on",
            _ => "",
        };
        let ago = since(now.saturating_sub(at) / 1000);
        let name = String::from_utf8_lossy(name);
        let text = if why == DANGEROUS_FILE {
            format!("{ago:>7} ago  {pid:>5} has written {name}: it holds {}, and nobody opens it any more\n", rule(line.u32(20)))
        } else {
            format!("{ago:>7} ago  {pid:>5} {name:<16} {} ({times}){done}\n", reason(why))
        };
        write_all(text.as_bytes());
    }
    if confined != 0 {
        write_all(b"admin release NUMBER lets a program go on, exo shield end NUMBER ends it\n");
    }
    state.last_status = 0;
}
