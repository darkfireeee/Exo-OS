//! An ordinary program tries to stop the machine, to empty it, or to keep for itself what all the programs share.
//! Each attack runs in a child. The machine has to answer after each of them, and to have its memory back.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use crate::raw::*;
use crate::security_and_phoenix::free_memory;
use exo_abi::cap::*;
use exo_abi::numbers::*;
use exo_abi::syscall_arch::exo_cap_create;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

const MIB: u64 = 1 << 20;
const SIGSEGV: i64 = 11;
const SIGILL: u64 = 4;
/// What a child returns when the kernel has refused.
const REFUSED: i32 = 99;

/// Places where no program can be: just after the last address of a program, in the middle of nowhere, and in the kernel.
const NOWHERE: [u64; 3] = [0x0000_8000_0000_0000, 0x4000_0000_0000_0000, 0xFFFF_8000_0000_0000];

fn expect(what: &str, got: i64, wanted: i64) -> Answer {
    if got == wanted { Ok(()) } else { Err(format!("{what}: {got:#x}, not {wanted:#x}")) }
}

fn all(wrong: Vec<String>) -> Answer {
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join(", ")) }
}

fn handle(signal: u64, handler: u64) -> i64 {
    let action = KernelSigAction { sa_handler: handler, sa_flags: SA_RESTORER, sa_restorer: handler, sa_mask: 0 };
    // SAFETY: a whole action; the old one is not asked.
    unsafe { syscall6(SYS_RT_SIGACTION, signal, &action as *const _ as u64, 0, 8, 0, u64::MAX) }
}

/// A function that takes care of a signal, at an address that no program can have. The program dies, alone.
fn handlers_out_of_the_memory() -> Answer {
    let ready = Shared::new()?;
    let mut wrong = Vec::new();
    for place in NOWHERE {
        // The kernel comes back to the program from a fault, from a call, and from an interrupt.
        let from_a_fault = child(|| {
            if handle(SIGILL, place) != 0 {
                return REFUSED;
            }
            // SAFETY: on purpose: the signal kills this child.
            unsafe { std::arch::asm!("ud2") };
            0
        })?;
        let from_a_call = child(|| {
            if handle(SIGUSR1, place) != 0 {
                return REFUSED;
            }
            call(SYS_KILL, call(SYS_GETPID, 0, 0, 0) as u64, SIGUSR1, 0);
            0
        })?;
        ready.word(0).store(0, Ordering::Relaxed);
        let from_an_interrupt = child(|| {
            let answer = handle(SIGUSR1, place);
            ready.word(0).store(1, Ordering::Release);
            if answer != 0 {
                return REFUSED;
            }
            loop {
                std::hint::spin_loop();
            }
        })?;
        while ready.word(0).load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(5));
        call(SYS_KILL, from_an_interrupt, SIGUSR1, 0);
        for (what, pid) in [("a fault", from_a_fault), ("a call", from_a_call), ("an interrupt", from_an_interrupt)] {
            let status = wait(pid);
            if status & 0x7F != SIGSEGV && status != i64::from(REFUSED) << 8 {
                wrong.push(format!("{place:#x} after {what}: status {status:#x}"));
            }
        }
    }
    all(wrong)
}

/// The end of a signal, with a stack or a frame that the program has made up.
fn frames_made_up() -> Answer {
    let mut wrong = Vec::new();
    for place in NOWHERE.into_iter().chain([0, 8, 0x0000_7FFF_FFFF_FFF8, u64::MAX - 7]) {
        let pid = child(|| {
            // SAFETY: on purpose: there is no way back.
            unsafe { std::arch::asm!("mov rsp, {place}", "syscall", "ud2", place = in(reg) place, in("rax") SYS_RT_SIGRETURN, options(noreturn)) }
        })?;
        let status = wait(pid);
        if status & 0x7F != SIGSEGV && status & 0x7F != SIGILL as i64 {
            wrong.push(format!("a stack at {place:#x}: status {status:#x}"));
        }
        // The same words everywhere: whatever the layout of the frame is, the program goes on at `place`.
        let words = vec![place; 1024];
        let pid = child(|| {
            let middle = &words[256] as *const u64 as u64;
            // SAFETY: on purpose: there is no way back.
            unsafe { std::arch::asm!("mov rsp, {middle}", "syscall", "ud2", middle = in(reg) middle, in("rax") SYS_RT_SIGRETURN, options(noreturn)) }
        })?;
        let status = wait(pid);
        if status & 0x7F != SIGSEGV && status & 0x7F != SIGILL as i64 {
            wrong.push(format!("a frame full of {place:#x}: status {status:#x}"));
        }
    }
    all(wrong)
}

const PATTERN: u64 = 0x5EE5_0000_0000_0000;
const WORDS: usize = 64 * 512;
static GUARDED: AtomicU64 = AtomicU64::new(0);
static REPORT: AtomicU64 = AtomicU64::new(0);

/// What a process does that shares the memory of another one: it looks at it for a while, and says what it saw.
extern "C" fn watch_the_memory(which: u64) -> ! {
    let words = GUARDED.load(Ordering::Relaxed) as *const AtomicU64;
    let report = REPORT.load(Ordering::Relaxed) as *const AtomicU64;
    let mut seen = 1;
    // SAFETY: pages that the program had before the `clone`; only atomic words.
    unsafe {
        (*report.add(which as usize)).store(3, Ordering::Release);
        for turn in 0..4000 {
            for i in (0..WORDS).step_by(97) {
                if (*words.add(i)).load(Ordering::Relaxed) != PATTERN + i as u64 {
                    seen = 2;
                }
            }
            if turn % 8 == 0 {
                syscall1(SYS_SCHED_YIELD, 0);
            }
        }
        (*report.add(which as usize)).store(seen, Ordering::Release);
        syscall1(SYS_EXIT_GROUP, 0);
    }
    unreachable!()
}

/// A process with the memory of this one, and its own stack.
fn share_memory(which: u64) -> i64 {
    const CLONE_VM: u64 = 0x100;
    const SIGCHLD: u64 = 17;
    let stack = Box::leak(vec![0u64; 8192].into_boxed_slice());
    let top = (stack.as_mut_ptr_range().end as u64 & !63) - 64;
    let pid: i64;
    // SAFETY: the child has its own stack, and never comes back from the function.
    unsafe {
        std::arch::asm!(
            "syscall", "test rax, rax", "jnz 2f", "xor ebp, ebp", "mov rdi, r12", "call {watch}", "ud2", "2:",
            watch = sym watch_the_memory,
            inlateout("rax") SYS_CLONE as i64 => pid,
            in("rdi") CLONE_VM | SIGCHLD, in("rsi") top, in("rdx") 0u64, in("r10") 0u64, in("r8") 0u64,
            inout("r12") which => _, out("rcx") _, out("r11") _,
        );
    }
    pid
}

/// Two processes share one memory. One of them starts another program, or ends: the other keeps its memory.
fn a_memory_with_two_owners() -> Answer {
    let mut wrong = Vec::new();
    for (watchers, starts_a_program) in [(1, true), (2, true), (2, false), (3, false)] {
        let report = Shared::new()?;
        let owner = child(|| {
            let words: Vec<AtomicU64> = (0..WORDS as u64).map(|i| AtomicU64::new(PATTERN + i)).collect();
            // The others need it after the end of this function.
            GUARDED.store(words.leak().as_ptr() as u64, Ordering::Relaxed);
            REPORT.store(report.word(0) as *const AtomicU64 as u64, Ordering::Relaxed);
            for which in 0..watchers {
                if share_memory(which) <= 0 {
                    return REFUSED;
                }
            }
            while (0..watchers as usize).any(|i| report.word(i).load(Ordering::Acquire) == 0) {
                call(SYS_SCHED_YIELD, 0, 0, 0);
            }
            if starts_a_program {
                let (path, none) = (b"/bin/true\0", [0u64]);
                call(SYS_EXECVE, path.as_ptr() as u64, none.as_ptr() as u64, none.as_ptr() as u64);
                return REFUSED;
            }
            0
        })?;
        let status = wait(owner);
        if status != 0 {
            wrong.push(format!("{watchers} watchers: status {status:#x}"));
            continue;
        }
        // The pages that were given back too early serve again at once.
        let began = Instant::now();
        let finished = |i: usize| matches!(report.word(i).load(Ordering::Acquire), 1 | 2);
        while !(0..watchers as usize).all(finished) && began.elapsed() < Duration::from_secs(10) {
            let pid = child(|| i32::from(std::hint::black_box(vec![0xEEu8; 4 << 20])[7] == 0))?;
            wait(pid);
        }
        for i in 0..watchers as usize {
            match report.word(i).load(Ordering::Acquire) {
                1 => {}
                2 => wrong.push(format!("watcher {i} of {watchers} finds other things in its memory")),
                _ => wrong.push(format!("watcher {i} of {watchers} is gone")),
            }
        }
    }
    all(wrong)
}

fn memory_is_back(before: u64, allowed: u64) -> Answer {
    let mut lost = 0;
    for _ in 0..20 {
        lost = before.saturating_sub(free_memory());
        if lost <= allowed {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("{} KiB are lost", lost >> 10))
}

fn map_shared(size: u64) -> i64 {
    // SAFETY: a new mapping.
    unsafe { syscall6(SYS_MMAP, 0, size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, u64::MAX, 0) }
}

/// Memory shared by a family of processes comes back once nobody has it: unmapped, or at the end of the last one.
fn shared_memory_comes_back() -> Answer {
    const SIZE: u64 = 8 * MIB;
    let use_it = |at: i64| {
        // SAFETY: the mapping that was just made.
        (0..SIZE / 4096).for_each(|page| unsafe { ((at as u64 + page * 4096) as *mut u64).write_volatile(page) });
    };
    let before = free_memory();
    for _ in 0..8 {
        let at = map_shared(SIZE);
        if at < 0 {
            return Err(format!("mmap: {at}"));
        }
        use_it(at);
        expect("munmap", call(SYS_MUNMAP, at as u64, SIZE, 0), 0)?;
    }
    memory_is_back(before, 2 * MIB).map_err(|e| format!("after munmap: {e}"))?;
    for _ in 0..8 {
        let pid = child(|| {
            use_it(map_shared(SIZE));
            0
        })?;
        expect("a child that ends", wait(pid), 0)?;
    }
    memory_is_back(before, 2 * MIB).map_err(|e| format!("after the end of the programs: {e}"))?;
    // Given to a child, and unmapped by its parent first: still there for the child.
    let step = Shared::new()?;
    let at = map_shared(SIZE);
    use_it(at);
    let pid = child(|| {
        while step.word(0).load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        // SAFETY: inherited from the parent.
        i32::from((0..SIZE / 4096).any(|page| unsafe { ((at as u64 + page * 4096) as *const u64).read_volatile() } != page))
    })?;
    call(SYS_MUNMAP, at as u64, SIZE, 0);
    let filler = vec![0xEEu8; SIZE as usize];
    step.word(0).store(1, Ordering::Release);
    expect("what the child finds", wait(pid), 0)?;
    drop(filler);
    memory_is_back(before, 2 * MIB).map_err(|e| format!("after the child: {e}"))?;
    // More than the machine has: refused, or given page by page; never a machine without memory.
    let huge = map_shared(1 << 40);
    if huge >= 0 {
        call(SYS_MUNMAP, huge as u64, 1 << 40, 0);
    }
    memory_is_back(before, 2 * MIB).map_err(|e| format!("after a huge one: {e}"))
}

/// Processes of the machine, dead ones that nobody has collected included.
fn processes() -> usize {
    /// `struct ExoProcessInfo`.
    const ENTRY: u64 = 48;
    call(SYS_EXO_PROCESS_LIST, 0, 0, ENTRY).max(0) as usize
}

/// Children whose parent has ended: somebody collects them.
fn orphans_are_collected() -> Answer {
    const ORPHANS: usize = 60;
    let before = processes();
    for _ in 0..ORPHANS {
        let pid = child(|| {
            // It ends after its parent.
            let grandchild = child(|| {
                std::thread::sleep(Duration::from_millis(30));
                0
            });
            i32::from(grandchild.is_err())
        })?;
        expect("the parent", wait(pid), 0)?;
    }
    for _ in 0..40 {
        if processes() <= before + 2 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("{} processes before, {} after {ORPHANS} orphans", before, processes()))
}

/// Numbers that the kernel must not count with.
fn numbers_at_the_edge() -> Answer {
    let mut wrong = Vec::new();
    for id in [0x8000_0000u64, u64::MAX, 0x7FFF_FFFF] {
        for kind in 0..4 {
            // SAFETY: no pointer.
            let got = unsafe { syscall6(SYS_WAITID, kind, id, 0, 1 | 4, 0, u64::MAX) };
            if got >= 0 {
                wrong.push(format!("waitid({kind}, {id:#x}): {got}"));
            }
        }
    }
    let (mut ends, spare) = ([0i32; 2], [0u64; 16]);
    // SAFETY: two numbers.
    unsafe { syscall6(SYS_SOCKETPAIR, AF_UNIX as u64, SOCK_STREAM as u64, 0, ends.as_mut_ptr() as u64, 0, u64::MAX) };
    for size in [u64::MAX - 15, u64::MAX, u64::MAX - 7, 1 << 63, 15, 0] {
        let pid = child(|| {
            // Two headers: the second one brings the kernel back to the first.
            let mut control = [0u64; 8];
            (control[0], control[2]) = (16, size);
            let piece = [spare.as_ptr() as u64, 1];
            let message = [0, 0, piece.as_ptr() as u64, 1, control.as_ptr() as u64, 64, 0u64];
            call(SYS_SENDMSG, ends[0] as u64, message.as_ptr() as u64, 0);
            0
        })?;
        let status = wait(pid);
        if status != 0 {
            wrong.push(format!("a control message of {size:#x} bytes: status {status:#x}"));
        }
    }
    ends.iter().for_each(|&end| { call(SYS_CLOSE, end as u64, 0, 0); });
    all(wrong)
}

/// A program of 64 bits that ends at once, with room for thread variables of `(size, alignment)`.
fn small_program(entry: u64, (size, alignment): (u64, u64)) -> Vec<u8> {
    const AT: u64 = 0x0100_0000_0000;
    let mut file = vec![0u8; 0x1000];
    file[..16].copy_from_slice(b"\x7FELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
    put(16, &[2, 0, 62, 0, 1, 0, 0, 0]);
    put(24, &(AT + entry).to_le_bytes());
    put(32, &64u64.to_le_bytes());
    put(52, &[64, 0, 56, 0, 2, 0, 64, 0]);
    let mut header = |at: usize, kind: u32, flags: u32, rest: [u64; 6]| {
        put(at, &kind.to_le_bytes());
        put(at + 4, &flags.to_le_bytes());
        rest.iter().enumerate().for_each(|(i, word)| put(at + 8 + 8 * i, &word.to_le_bytes()));
    };
    header(64, 1, 5, [0, AT, AT, 0x1000, 0x1000, 0x1000]);
    header(120, 7, 4, [0x800, AT + 0x800, AT + 0x800, 0, size, alignment]);
    // mov eax, 231 (exit_group); xor edi, edi; syscall
    put(0x400, &[0xB8, 231, 0, 0, 0, 0x31, 0xFF, 0x0F, 0x05]);
    file
}

fn start(path: &str) -> Result<i64, String> {
    let path = std::ffi::CString::new(path).map_err(|e| e.to_string())?;
    let pid = child(|| {
        let none = [0u64];
        call(SYS_EXECVE, path.as_ptr() as u64, none.as_ptr() as u64, none.as_ptr() as u64);
        REFUSED
    })?;
    Ok(wait(pid))
}

/// Files that look like programs.
fn hostile_programs() -> Answer {
    const FILE: &str = "/home/var47-program";
    let mut wrong = Vec::new();
    let mut try_one = |what: &str, content: Vec<u8>| -> Answer {
        std::fs::write(FILE, content).map_err(|e| format!("{FILE}: {e}"))?;
        let status = start(FILE)?;
        std::fs::remove_file(FILE).map_err(|e| format!("{FILE}: {e}"))?;
        if status != 0 && status != i64::from(REFUSED) << 8 && status & 0x7F != SIGKILL as i64 && status & 0x7F != SIGSEGV {
            wrong.push(format!("{what}: status {status:#x}"));
        }
        Ok(())
    };
    try_one("an ordinary one", small_program(0x400, (0, 1)))?;
    for power in [12, 21, 30, 46, 47, 48, 63] {
        for size in [0, 1, 4096, 1 << 30, 1 << 46, u64::MAX] {
            try_one(&format!("thread variables of {size:#x} bytes, aligned to 2^{power}"), small_program(0x400, (size, 1 << power)))?;
        }
    }
    all(wrong)
}

/// Programs that do not start leave nothing behind.
fn programs_that_do_not_start() -> Answer {
    const COUNT: u64 = 1100;
    let file = |i: u64| format!("/home/var47-{i}");
    let before = free_memory();
    for i in 0..COUNT {
        // Its first instruction is out of the memory: known once everything else is ready.
        let mut content = small_program(1 << 47, (0, 1));
        content[0xF00..0xF08].copy_from_slice(&i.to_le_bytes());
        std::fs::write(file(i), content).map_err(|e| format!("{}: {e}", file(i)))?;
        let status = start(&file(i))?;
        let removed = std::fs::remove_file(file(i));
        if status == 0 || removed.is_err() {
            return Err(format!("number {i}: status {status:#x}, {removed:?}"));
        }
    }
    // One that was never started since the machine is on.
    std::fs::copy("/bin/true", "/home/var47-last").map_err(|e| e.to_string())?;
    let status = start("/home/var47-last")?;
    let _ = std::fs::remove_file("/home/var47-last");
    expect("a good program after them", status, 0)?;
    memory_is_back(before, 6 * MIB)
}

/// `hog` takes all that it can of something and keeps it; then another program, which has done nothing, needs one.
fn one_is_left(what: &str, hog: fn() -> usize, needs_one: fn() -> bool) -> Answer {
    let step = Shared::new()?;
    let pid = child(|| {
        step.word(1).store(hog() as u64, Ordering::Relaxed);
        step.word(0).store(1, Ordering::Release);
        while step.word(0).load(Ordering::Acquire) != 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        0
    })?;
    while step.word(0).load(Ordering::Acquire) == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    let other = child(|| i32::from(!needs_one()))?;
    let status = wait(other);
    step.word(0).store(2, Ordering::Release);
    wait(pid);
    let taken = step.word(1).load(Ordering::Relaxed);
    println!("VAR-47: {what}: one program has {taken}");
    expect(&format!("{what}, after a program that has taken {taken}"), status, 0)?;
    // And once it has ended, everything is free again.
    let again = child(|| i32::from(!needs_one()))?;
    expect(&format!("{what}, once it has ended"), wait(again), 0)
}

fn count(most: usize, one: impl Fn(usize) -> bool) -> usize {
    (0..most).take_while(|&i| one(i)).count()
}

fn endpoint(i: usize) -> bool {
    let pid = call(SYS_GETPID, 0, 0, 0) as u64;
    let name = format!("var47-{pid}-{i}");
    call(SYS_EXO_IPC_CREATE, name.as_ptr() as u64, name.len() as u64, pid << 32 | i as u64) >= 0
}

fn open_one() -> bool {
    call(SYS_OPEN, b"/dev/null\0".as_ptr() as u64, 0, 0) >= 0
}

fn socket(kind: i32) -> bool {
    call(SYS_SOCKET, AF_INET as u64, kind as u64, 0) >= 0
}

fn tables_for_all() -> Answer {
    let tests: [(&str, fn() -> usize, fn() -> bool); 4] = [
        ("an open file", || count(20_000, |_| open_one()), open_one),
        ("a TCP socket", || count(400, |_| socket(SOCK_STREAM)), || socket(SOCK_STREAM)),
        ("a UDP socket", || count(400, |_| socket(SOCK_DGRAM)), || socket(SOCK_DGRAM)),
        ("a memory with a name", || {
            count(3000, |_| call(SYS_MEMFD_CREATE, b"var47\0".as_ptr() as u64, MFD_ALLOW_SEALING, 0) >= 0)
        }, || call(SYS_MEMFD_CREATE, b"var47\0".as_ptr() as u64, MFD_ALLOW_SEALING, 0) >= 0),
    ];
    let wrong: Vec<String> = tests.into_iter().filter_map(|(what, hog, one)| one_is_left(what, hog, one).err()).collect();
    all(wrong)
}

/// The places where messages arrive are few, as those of the tokens to speak to a server, and only those that `init` has
/// announced need one.
fn endpoints_are_for_servers() -> Answer {
    let taken = child(|| count(120, endpoint) as i32)?;
    expect("endpoints of an ordinary program", wait(taken) >> 8, 0)?;
    let taken = child(|| count(120, |_| token() > 0) as i32)?;
    expect("tokens of an ordinary program", wait(taken) >> 8, 0)
}

/// The right to speak to the crypto server for one second. Returns its number, or an error.
fn token() -> i64 {
    /// Asks who has an endpoint.
    const OWNER: u64 = 4;
    const CRYPTO_SERVER_ENDPOINT: u64 = 4;
    let owner = call(SYS_EXO_PLEDGE, 0, OWNER, CRYPTO_SERVER_ENDPOINT);
    let mut token = ExoCapTokenWire::empty();
    // SAFETY: the kernel writes the token.
    let answer = unsafe { exo_cap_create(EXO_CAP_TYPE_IPC_ENDPOINT, EXO_CAP_RIGHT_IPC_SEND, owner as u32, &mut token) };
    if answer < 0 { answer } else { token.object_id() as i64 }
}

/// More groups of processes than the kernel has places for, one after the other.
fn groups_come_back() -> Answer {
    for i in 0..2200 {
        let pid = child(|| i32::from(call(SYS_SETPGID, 0, 0, 0) != 0))?;
        let status = wait(pid);
        expect(&format!("group {i}"), status, 0)?;
    }
    Ok(())
}

fn nothing() {}
/// A constant that holds an address: the program writes it once, when it starts.
static CONSTANT: [fn(); 2] = [nothing, nothing];

const PLACES: [&str; 5] = ["program", "stack", "variables of the thread", "mmap", "guard of the stacks"];

/// Where this very program has been put, in the order of `PLACES`.
pub fn own_places() -> [u64; PLACES.len()] {
    let here = 0u64;
    let (thread, guard): (u64, u64);
    // SAFETY: the kernel gives these two words to every thread.
    unsafe { std::arch::asm!("mov {}, fs:[0]", "mov {}, fs:[0x28]", out(reg) thread, out(reg) guard, options(nostack, readonly)) };
    let mapped = map_shared(4096) as u64;
    [nothing as *const () as u64, &here as *const u64 as u64, thread, mapped, guard]
}

/// Whoever knows where the parts of a program are, or how far from each other, writes there without looking.
fn places_nobody_can_tell() -> Answer {
    const STARTS: usize = 6;
    let mut seen: Vec<[u64; PLACES.len()]> = Vec::new();
    for _ in 0..STARTS {
        let output = std::process::Command::new("/bin/exo-compliance-runner").arg("--places").output().map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&output.stdout);
        let places: Vec<u64> = text.split_whitespace().filter_map(|word| u64::from_str_radix(word, 16).ok()).collect();
        seen.push(places.try_into().map_err(|_| format!("answered {text:?}"))?);
    }
    let differ = |mut values: Vec<u64>| {
        values.sort_unstable();
        values.dedup();
        values.len() == STARTS
    };
    let mut wrong = Vec::new();
    for a in 0..PLACES.len() {
        if !differ(seen.iter().map(|places| places[a]).collect()) {
            wrong.push(format!("{} comes back", PLACES[a]));
        }
        for b in 0..a {
            if !differ(seen.iter().map(|places| places[a].wrapping_sub(places[b])).collect()) {
                wrong.push(format!("{} tells {}", PLACES[a], PLACES[b]));
            }
        }
    }
    // A text that is too long stops at a zero.
    if seen.iter().any(|places| places[4] & 0xFF != 0 || places[4] == 0) {
        wrong.push("a text can go over the guard".into());
    }
    all(wrong)
}

#[inline(never)]
fn writes_too_far(count: usize) -> u8 {
    let mut array = [0u8; 64];
    let start = std::hint::black_box(array.as_mut_ptr());
    for i in 0..count {
        // SAFETY: wrong on purpose: over what the function needs to come back.
        unsafe { start.add(i).write_volatile(0x41) };
    }
    std::hint::black_box(array)[count % 64]
}

#[inline(never)]
fn goes_down(depth: u64) -> u64 {
    // More than a page for each call: none of them may step over the page that ends the stack.
    let mut room = [depth; 700];
    std::hint::black_box(&mut room);
    if depth == u64::MAX { 0 } else { goes_down(depth + 1) + room[(depth % 700) as usize] }
}

/// The three ways to take a program from the inside: its tables of calls, the way back of a function, the end of a stack.
fn programs_that_break_from_inside() -> Answer {
    let table = child(|| {
        // SAFETY: wrong on purpose: this child ends here.
        unsafe { (CONSTANT.as_ptr() as *mut u64).write_volatile(0x4141_4141_4141) };
        REFUSED
    })?;
    let fits = child(|| i32::from(writes_too_far(64) != 0x41))?;
    let too_far = child(|| i32::from(writes_too_far(64 + 128) != 0x41))?;
    let too_deep = child(|| {
        let below = std::thread::Builder::new().spawn(|| goes_down(0));
        i32::from(below.map(|thread| thread.join().is_ok()).unwrap_or(false))
    })?;
    // The signal, without the bit that says whether there is a copy of the memory.
    let end = |pid| wait(pid) & !0x80;
    let answers = [
        expect("a table of calls is written", end(table), SIGSEGV),
        expect("an array that is just full", end(fits), 0),
        expect("a function that writes too far comes back", end(too_far), SIGILL as i64),
        expect("a thread leaves its stack", end(too_deep), SIGSEGV),
    ];
    all(answers.into_iter().filter_map(Result::err).collect())
}

/// Tries doors that are closed, one after the other, then sees what it can still do.
fn knock(port: impl Fn(u16) -> u16) -> i32 {
    for i in 0..120 {
        let place = std::net::SocketAddr::from(([127, 0, 0, 1], port(i)));
        if std::net::TcpStream::connect_timeout(&place, Duration::from_millis(100)).is_ok() {
            return REFUSED;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500));
    i32::from(std::fs::read("/etc/passwd").is_ok())
}

/// `exo_shield` confines the one that searches, and leaves alone the one whose server is away.
fn whoever_tries_every_door_is_confined() -> Answer {
    let searches = child(|| knock(|i| 20_000 + i))?;
    let insists = child(|| knock(|_| 20_000))?;
    let answers = [
        expect("a program that tries every port keeps its rights", wait(searches), 0),
        expect("a program whose server is away", wait(insists), 1 << 8),
    ];
    all(answers.into_iter().filter_map(Result::err).collect())
}

pub fn run() -> Result<(), String> {
    let tests: [(&str, fn() -> Answer); 14] = [
        ("signals", handlers_out_of_the_memory),
        ("frames", frames_made_up),
        ("owners", a_memory_with_two_owners),
        ("shared", shared_memory_comes_back),
        ("orphans", orphans_are_collected),
        ("numbers", numbers_at_the_edge),
        ("programs", hostile_programs),
        ("starts", programs_that_do_not_start),
        ("tables", tables_for_all),
        ("groups", groups_come_back),
        ("endpoints", endpoints_are_for_servers),
        ("places", places_nobody_can_tell),
        ("inside", programs_that_break_from_inside),
        ("doors", whoever_tries_every_door_is_confined),
    ];
    // One alone, to see what an old kernel does.
    let only = std::env::args().nth(4);
    let mut failed = Vec::new();
    for (name, test) in tests.into_iter().filter(|(name, _)| only.as_deref().is_none_or(|only| only == *name)) {
        let began = Instant::now();
        match test() {
            Ok(()) => println!("VAR-47: {name} ({:?})", began.elapsed()),
            Err(error) => {
                println!("VAR-47: {name}: {error}");
                failed.push(format!("{name}: {error}"));
            }
        }
    }
    all(failed)
}
