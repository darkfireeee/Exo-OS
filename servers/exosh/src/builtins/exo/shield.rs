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
    write_all(format!("{confined} programs confined, {} refusals heard, {} lost\n", status.u64(8), status.u64(16)).as_bytes());
    for rank in 0..lines {
        let Ok(line) = ask(syscall::SHIELD_LINE, rank) else { break };
        let (pid, times, at) = (line.u32(0), line.u32(4), line.u64(8));
        let [why, verdict, is_over] = [16, 17, 18].map(|at| line.data[at]);
        let name = line.data[24..48].split(|&byte| byte == 0).next().unwrap_or_default();
        let done = match (verdict, is_over) {
            (3, _) => ", stopped",
            (2, 0) => ", CONFINED",
            (2, _) => ", was confined",
            _ => "",
        };
        let ago = since(now.saturating_sub(at) / 1000);
        let name = String::from_utf8_lossy(name);
        write_all(format!("{ago:>7} ago  {pid:>5} {name:<16} {} ({times}){done}\n", reason(why)).as_bytes());
    }
    if confined != 0 {
        write_all(b"admin release NUMBER gives its rights back to a program\n");
    }
    state.last_status = 0;
}
