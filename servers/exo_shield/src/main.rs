#![no_std]
#![no_main]

//! Watches what programs are refused, and confines those that look for a hole. The rules are in `judge.rs`.
//!
//! The kernel keeps a short list of what it has refused; this server empties it five times a second, gives its verdicts back to
//! the kernel, and answers to the shell of the console and to the desktop, that show the list to people.

use core::mem::size_of;
use exo_shield::judge::{self, Alert, Event, Judge, Role, Verdict, NAME};
use exo_syscall_abi as syscall;
use exo_syscall_abi::{
    monotonic_ms, SHIELD_ENDPOINT, SHIELD_LINE, SHIELD_RELEASE, SHIELD_STATUS, SVC_EXOSH, SVC_EXO_COMPOSITOR, SVC_EXO_SHIELD, SVC_INIT_SERVER,
    SVC_IPC_BROKER, SVC_UNKNOWN,
};

/// Between two looks at the list of the kernel, whatever the messages.
const PERIOD_MS: u64 = 200;
const REPLY_TIMEOUT_MS: u64 = 12;

/// Orders to the kernel (`sys_exo_shield_drain`).
const CONFINE: u64 = 1;
const RELEASE: u64 = 2;
const LOST: u64 = 5;
const NAME_OF: u64 = 6;

#[repr(C)]
struct Request {
    sender_pid: u32,
    msg_type: u32,
    payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
}

#[repr(C)]
struct Reply {
    status: i64,
    data: [u8; 56],
}

impl Reply {
    fn new(status: i64) -> Self {
        Self { status, data: [0; 56] }
    }
}

fn order(what: u64, pid: u32) -> i64 {
    // SAFETY: no buffer, only numbers.
    unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, 0, 0, what << 32 | u64::from(pid)) }
}

fn role_of(pid: u32) -> Role {
    const KEPT: [u8; 5] = [SVC_INIT_SERVER, SVC_IPC_BROKER, SVC_EXO_SHIELD, SVC_EXOSH, SVC_EXO_COMPOSITOR];
    match syscall::peer_service_class(pid) {
        _ if pid <= 1 => Role::Kept,
        class if KEPT.contains(&class) => Role::Kept,
        SVC_UNKNOWN => Role::Program,
        _ => Role::Server,
    }
}

fn name_of(pid: u32) -> [u8; NAME] {
    let mut name = [0u8; NAME];
    // SAFETY: `name` lives through the call, with its size.
    unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, name.as_mut_ptr() as u64, NAME as u64, NAME_OF << 32 | u64::from(pid)) };
    name
}

fn carry_out(verdict: Verdict, pid: u32) {
    const SIGKILL: u64 = 9;
    match verdict {
        Verdict::Confine => {
            order(CONFINE, pid);
            syscall::boot_log(b"exo_shield: a program is confined, see `exo shield`\n");
        }
        Verdict::Stop => {
            order(CONFINE, pid);
            // SAFETY: only numbers.
            unsafe { syscall::syscall2(syscall::SYS_KILL, u64::from(pid), SIGKILL) };
            syscall::boot_log(b"exo_shield: a program is stopped, see `exo shield`\n");
        }
        Verdict::Nothing | Verdict::Told => {}
    }
}

fn hear(judge: &mut Judge, event: &Event) {
    let now = monotonic_ms();
    let pid = event.pid;
    carry_out(judge.hear(event, now, role_of(pid), || name_of(pid)), pid);
    // A program that has its children do it, one try each.
    let is_shared = event.kind == judge::kind::NETWORK || (event.kind, event.opcode) == (judge::kind::MEMORY, judge::CRASH);
    if !is_shared {
        return;
    }
    let parent = event.arg1 as u32;
    let role = role_of(parent);
    if role == Role::Program {
        let verdict = match event.kind {
            judge::kind::NETWORK => judge.door_of_child(parent, event.arg0, now, role, || name_of(parent)),
            _ => judge.child_crashed(parent, now, role, || name_of(parent)),
        };
        carry_out(verdict, parent);
    }
}

fn hear_the_kernel(judge: &mut Judge) {
    const AT_ONCE: usize = 64;
    let mut events = [Event::default(); AT_ONCE];
    // Its list holds 256 of them.
    for _ in 0..4 {
        // SAFETY: `events` lives through the call, with its size.
        let count = unsafe { syscall::syscall3(syscall::SYS_EXO_SHIELD_DRAIN, events.as_mut_ptr() as u64, AT_ONCE as u64, 0) };
        let count = usize::try_from(count).unwrap_or(0).min(AT_ONCE);
        for event in &events[..count] {
            hear(judge, event);
        }
        if count < AT_ONCE {
            break;
        }
    }
}

fn answer(judge: &mut Judge, request: &Request) -> Reply {
    let number = u32::from_le_bytes([request.payload[0], request.payload[1], request.payload[2], request.payload[3]]);
    let class = syscall::peer_service_class(request.sender_pid);
    let mut reply = Reply::new(0);
    match request.msg_type {
        SHIELD_STATUS | SHIELD_LINE if ![SVC_INIT_SERVER, SVC_EXOSH, SVC_EXO_COMPOSITOR].contains(&class) => Reply::new(syscall::EPERM),
        SHIELD_STATUS => {
            let (lines, confined) = judge.count();
            reply.data[..4].copy_from_slice(&lines.to_le_bytes());
            reply.data[4..8].copy_from_slice(&confined.to_le_bytes());
            reply.data[8..16].copy_from_slice(&judge.heard.to_le_bytes());
            reply.data[16..24].copy_from_slice(&order(LOST, 0).to_le_bytes());
            reply.data[24..32].copy_from_slice(&monotonic_ms().to_le_bytes());
            reply
        }
        SHIELD_LINE => match judge.line(number as usize) {
            Some(line) => {
                // SAFETY: `Alert` only has numbers, without any hole between them, and fits in the answer.
                let bytes = unsafe { core::slice::from_raw_parts((&raw const line).cast::<u8>(), size_of::<Alert>()) };
                reply.data[..bytes.len()].copy_from_slice(bytes);
                reply
            }
            None => Reply::new(syscall::ENOENT),
        },
        // `init` has asked for the password of the administrator.
        SHIELD_RELEASE if class != SVC_INIT_SERVER => Reply::new(syscall::EPERM),
        SHIELD_RELEASE => {
            if judge.release(number) {
                order(RELEASE, number);
            }
            reply
        }
        _ => Reply::new(syscall::EINVAL),
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // Too big for the stack.
    static JUDGE: spin::Mutex<Judge> = spin::Mutex::new(Judge::new());
    let mut judge = JUDGE.lock();
    if !syscall::register_endpoint(b"exo_shield", SHIELD_ENDPOINT) {
        syscall::boot_log(b"exo_shield: register failed\n");
        loop {
            // SAFETY: ends this program.
            unsafe { syscall::syscall1(syscall::SYS_EXIT_GROUP, 1) };
        }
    }
    syscall::boot_log(b"exo_shield: registered\n");

    let mut next = monotonic_ms();
    loop {
        let now = monotonic_ms();
        if now >= next {
            hear_the_kernel(&mut judge);
            next = now + PERIOD_MS;
        }
        let mut request = Request { sender_pid: 0, msg_type: 0, payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE] };
        // The time is an even number: the first bit says that there is one.
        let wait = next.saturating_sub(monotonic_ms()).clamp(2, PERIOD_MS) & !1;
        if let Ok(true) = syscall::recv_ipc_timeout(SHIELD_ENDPOINT, &mut request, wait) {
            if request.sender_pid != 0 {
                // What people read is up to date.
                hear_the_kernel(&mut judge);
                let reply = answer(&mut judge, &request);
                if request.msg_type == SHIELD_RELEASE {
                    // `init` does not wait for anybody.
                    continue;
                }
                let flags = syscall::ipc_send_timeout_flags(REPLY_TIMEOUT_MS);
                let (to, size) = (u64::from(request.sender_pid), size_of::<Reply>() as u64);
                // SAFETY: `reply` lives through the call, with its size. Whoever does not listen gets no answer.
                unsafe { syscall::syscall6(syscall::SYS_IPC_SEND, to, &raw const reply as u64, size, flags, 0, 0) };
            }
        }
    }
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"");
