#![no_std]
//! `exo-srv-rt` — Shared `#![no_std]` micro-runtime for Exo-OS Ring 1 servers and drivers.
//!
//! Distinct from `libs/exo-rt` (which provides Ring 3 TLS `GenericTcb`, 0-syscall `SignalTcb`,
//! and `std`-substrate hooks). `exo-srv-rt` deduplicates CRT `_exo_ring1_entry`, `boot_log`,
//! `register_endpoint`, `recv_ipc_timeout`, `send_reply`, and `#[panic_handler]` across all
//! Ring 1 binaries.

pub mod entry;

use core::mem::size_of;
pub use entry::sigreturn_trampoline;
pub use exo_abi::*;
pub use exo_wire::*;

pub mod cap_abi {
    pub use exo_abi::cap::*;
}

pub mod display_abi {
    pub use exo_wire::display::*;
}

pub mod netgrant_abi {
    pub use exo_wire::netgrant::*;
}

/// Emits a kernel boot/service diagnostic message via `SYS_EXO_LOG` (`350`).
#[inline]
pub fn boot_log(msg: &[u8]) {
    unsafe {
        let _ = syscall3(SYS_EXO_LOG, msg.as_ptr() as u64, msg.len() as u64, 1);
    }
}

/// Registers a named Ring 1 IPC endpoint with the kernel/router.
#[inline]
pub fn register_endpoint(name: &[u8], endpoint_id: u64) -> bool {
    let rc = unsafe {
        syscall3(
            SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            endpoint_id,
        )
    };
    rc >= 0
}

/// Resolves a named Ring 1 IPC endpoint.
#[inline]
pub fn lookup_endpoint(name: &[u8]) -> Option<u64> {
    let rc = unsafe { syscall3(SYS_IPC_LOOKUP, name.as_ptr() as u64, name.len() as u64, 0) };
    if rc > 0 {
        Some(rc as u64)
    } else {
        None
    }
}

/// Receives a fixed-size `#[repr(C)]` request on `endpoint_id` with an even millisecond timeout.
/// Returns `Ok(false)` on `ETIMEDOUT`, `Ok(true)` on message receipt, or `Err(errno)`.
#[inline]
pub fn recv_ipc_timeout<T>(endpoint_id: u64, out: &mut T, timeout_ms_even: u64) -> Result<bool, i64> {
    let flags = if timeout_ms_even > 0 {
        IPC_FLAG_TIMEOUT | (timeout_ms_even & !1)
    } else {
        0
    };
    let rc = unsafe {
        syscall4(
            SYS_IPC_RECV,
            endpoint_id,
            out as *mut T as u64,
            size_of::<T>() as u64,
            flags,
        )
    };
    if rc == ETIMEDOUT {
        Ok(false)
    } else if rc < 0 {
        Err(rc)
    } else {
        Ok(true)
    }
}

/// Kernel-attested `ServiceClass` wire IDs (mirrors `kernel::security::ipc_policy::ServiceClass`).
pub const SVC_INIT_SERVER: u8 = 0;
pub const SVC_IPC_BROKER: u8 = 1;
pub const SVC_MEMORY_SERVER: u8 = 2;
pub const SVC_VFS_SERVER: u8 = 3;
pub const SVC_CRYPTO_SERVER: u8 = 4;
pub const SVC_DEVICE_SERVER: u8 = 5;
pub const SVC_NETWORK_SERVER: u8 = 6;
pub const SVC_SCHEDULER_SERVER: u8 = 7;
pub const SVC_INPUT_SERVER: u8 = 8;
pub const SVC_TTY_SERVER: u8 = 9;
pub const SVC_FB_SERVER: u8 = 10;
pub const SVC_PS2_DRIVER: u8 = 11;
pub const SVC_VIRTIO_DRIVER: u8 = 12;
pub const SVC_EXO_SHIELD: u8 = 13;
pub const SVC_EXOSH: u8 = 14;
pub const SVC_EXO_COMPOSITOR: u8 = 15;
pub const SVC_AUDIO_SERVER: u8 = 16;
pub const SVC_USB_SERVER: u8 = 17;
pub const SVC_NET_POLICY_SERVER: u8 = 18;
pub const SVC_UNKNOWN: u8 = 255;

/// Encodes a bounded `SYS_IPC_SEND` timeout flag word without colliding with
/// bit 1 (`IPC_FLAG_INJECT_SRC_PID = 0x0002`).
///
/// The kernel `sys_exo_ipc_send` uses bit 0 (`IPC_FLAG_TIMEOUT`) and bit 1
/// (`IPC_FLAG_INJECT_SRC_PID`) as control flags, and bits `2..64` as the timeout
/// in milliseconds. Passing an unmasked value such as `IPC_FLAG_TIMEOUT | 10`
/// accidentally sets bit 1 (`10 == 0b1010`), causing the kernel to overwrite
/// `payload[0..4]` with the broker's own PID.
#[inline]
pub const fn ipc_send_timeout_flags(timeout_ms: u64) -> u64 {
    if timeout_ms == 0 {
        IPC_FLAG_TIMEOUT
    } else {
        let masked = timeout_ms & !(IPC_FLAG_TIMEOUT | IPC_FLAG_INJECT_SRC_PID);
        let safe_ms = if masked == 0 { 4 } else { masked };
        IPC_FLAG_TIMEOUT | safe_ms
    }
}

/// Kernel Zero-Trust restriction flag mirrors (`kernel::security::zero_trust::restriction_flags`).
pub const EXO_RESTRICT_NO_NETWORK: u32 = 1 << 1;
pub const EXO_RESTRICT_SANDBOX_FULL: u32 = 1 << 5;
pub const EXO_RESTRICT_NO_PROCESS_CREATE: u32 = 1 << 7;
pub const EXO_RESTRICT_NO_RING1_CRITICAL_IPC: u32 = 1 << 10;
pub const EXO_RESTRICT_NO_INET: u32 = 1 << 11;

/// Queries the kernel-attested `ServiceClass` of `pid` (Ring 1 services / PID 1 only).
#[inline]
pub fn peer_service_class(pid: u32) -> u8 {
    if pid == 0 {
        return SVC_UNKNOWN;
    }
    if pid == 1 {
        return SVC_INIT_SERVER;
    }
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 2, pid)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 2, pid as u64) };
        if rc >= 0 && rc <= 255 {
            rc as u8
        } else {
            SVC_UNKNOWN
        }
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        SVC_UNKNOWN
    }
}

/// Queries the kernel Zero-Trust restriction mask of `pid` (Ring 1 services / PID 1 only).
#[inline]
pub fn peer_restrictions(pid: u32) -> u32 {
    if pid == 0 {
        return 0;
    }
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 3, pid)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 3, pid as u64) };
        // Without an answer, the worst is assumed.
        if rc >= 0 { rc as u32 } else { u32::MAX }
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        0
    }
}

/// A server that takes its orders from one other server. The kernel lets others write to it too: `init`, that looks after it,
/// or those of another driver of the same class.
pub struct OnlyFrom {
    class: u8,
    /// Who has been recognized: the kernel is not asked at each message.
    known: u32,
}

impl OnlyFrom {
    pub const fn new(class: u8) -> Self {
        Self { class, known: 0 }
    }

    /// `is_first`: this message starts a conversation. The number of a server that has ended may belong to another one now.
    pub fn accepts(&mut self, sender_pid: u32, is_first: bool) -> bool {
        if is_first || sender_pid != self.known {
            self.known = if sender_pid != 0 && peer_service_class(sender_pid) == self.class { sender_pid } else { 0 };
        }
        self.known != 0
    }
}

/// A number that the process `pid` has and that no other one ever gets, unlike `pid`. `None` once it has ended, and for
/// callers that are not services of the system.
#[inline]
pub fn peer_identity(pid: u32) -> Option<u64> {
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 5, pid)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 5, pid as u64) };
        u64::try_from(rc).ok().filter(|&identity| identity != 0)
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        Some(pid as u64).filter(|&pid| pid != 0)
    }
}

/// `exo_shield`, for the shell of the console, the desktop and `init`. Its answers have a status, then 56 bytes.
pub const SHIELD_ENDPOINT: u64 = 10;
/// How many alerts there are, how many programs are confined, how many events were heard and lost, and the time.
pub const SHIELD_STATUS: u32 = 1;
/// The alert of this rank, the newest first (`exo_shield::judge::Alert`).
pub const SHIELD_LINE: u32 = 2;
/// Gives its rights back to a program. Only for `init`, that asks for the password of the administrator.
pub const SHIELD_RELEASE: u32 = 3;
/// The name of a rule.
pub const SHIELD_RULE: u32 = 4;
/// What is in a file that the shell has open, by its number.
pub const SHIELD_LOOK: u32 = 5;
/// Ends a program that is held, with all that it has started.
pub const SHIELD_END: u32 = 6;
/// What the command of this rank has done, the last one first: twice its rank, then one more for the counts.
pub const SHIELD_STORY: u32 = 7;
/// A question to a person (`capability/questions.rs`): 8 times its rank, then which piece of 56 bytes.
pub const SHIELD_QUESTION: u32 = 8;
/// Its number, then a byte: `ANSWER_NO` and the others.
pub const SHIELD_ANSWER: u32 = 9;
/// An answer that is kept (`exo_shield`, `decisions.rs`): 8 times its rank, then which piece.
pub const SHIELD_DECISION: u32 = 10;
/// Its rank: it is asked again.
pub const SHIELD_FORGET: u32 = 11;

pub const ANSWER_NO: u8 = 0;
/// For this file; of a folder, the names that are in it.
pub const ANSWER_YES: u8 = 1;
/// For all that is in this folder; of a file, in the one that it is in.
pub const ANSWER_FOLDER: u8 = 2;
/// The same for ever, for this program.
pub const ANSWER_ALWAYS: u8 = 3;

/// `questions::Shown`, in the kernel.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Question {
    pub number: u32,
    /// The first process of what was started.
    pub story: u32,
    /// `EXO_FILES_READ`, `EXO_FILES_CHANGE` and `EXO_FILES_MAKE`.
    pub wanted: u32,
    pub flags: u32,
    pub code: [u8; 32],
    pub name: [u8; 16],
    pub path: [u8; 192],
}

const _: () = assert!(size_of::<Question>() == 256);

impl Question {
    pub const NONE: Self = Self { number: 0, story: 0, wanted: 0, flags: 0, code: [0; 32], name: [0; 16], path: [0; 192] };
    pub const IS_FOLDER: u32 = 1;
    pub const FROM_THE_DESKTOP: u32 = 2;
    pub const FOR_A_PERSON: u32 = 4;

    pub fn is(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    /// Whether an answer can be kept for this program: a command of the system asks each time.
    pub fn may_be_kept(&self) -> bool {
        self.code != [0; 32]
    }
}

/// Something of `exo_shield` that does not fit in one answer. Each piece says the same number, that of the whole.
pub fn read_in_pieces(kind: u32, rank: u32, out: &mut [u8]) -> Result<i64, i64> {
    let mut number = None;
    for (i, piece) in out.chunks_mut(PIECE).enumerate() {
        let answer = ask(SHIELD_ENDPOINT, kind, &(8 * rank + i as u32).to_le_bytes(), 1000)?;
        if *number.get_or_insert(answer.status) != answer.status {
            return Err(EAGAIN);
        }
        piece.copy_from_slice(&answer.data[..piece.len()]);
    }
    number.ok_or(EINVAL)
}

/// Of an answer.
pub const PIECE: usize = 56;

/// The question number `rank` that waits for a person.
pub fn question_for_a_person(rank: u32) -> Result<Question, i64> {
    let mut question = Question::NONE;
    // SAFETY: only numbers, any value of them is good, and nothing else sees these bytes meanwhile.
    let bytes = unsafe { core::slice::from_raw_parts_mut((&raw mut question).cast::<u8>(), size_of::<Question>()) };
    let number = read_in_pieces(SHIELD_QUESTION, rank, bytes)?;
    // Another one may have taken its rank meanwhile.
    if number != i64::from(question.number) {
        return Err(EAGAIN);
    }
    Ok(question)
}

/// What weighs the most for the model of `exo_shield`: `Alert::rule` of a program that it holds.
pub const SHIELD_COLUMNS: [&str; 14] = [
    "folders", "programs started", "files read", "KiB read", "files made", "files opened to be changed", "files made unreadable", "files in another format",
    "files made of noise", "files removed", "files renamed", "KiB sent", "connections", "files emptied",
];

/// What a program has done, by the number that `exo_shield` gives it (`judge::Why`). The same words for the journal and for the shell.
pub fn shield_reason(why: u8) -> &'static str {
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
        14 => "holds a known attack",
        15 => "was emptying file after file",
        16 => "was doing a little of all that attacks do",
        17 => "was changing files when the machine stopped",
        _ => "did something unknown",
    }
}

/// Tells `exo_shield` what the client `pid` has tried, through the kernel: it never waits, and the report cannot be
/// forged by a program. From the crypto server: it has used the key of another client. From the network server: nobody
/// answers at the place `what`, a number made from the address and the port.
#[inline]
pub fn report_to_shield(pid: u32, what: u64) {
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        /// A service tells `exo_shield` about one of its clients.
        const SHIELD_REPORT: u64 = 4;
        // SAFETY: scalar arguments. A refusal changes nothing for the caller, that has already answered its client.
        let _ = unsafe { syscall3(SYS_EXO_SHIELD_DRAIN, 0, what, SHIELD_REPORT << 32 | pid as u64) };
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    let _ = (pid, what);
}

/// Queries the live runtime PID owning registered IPC `endpoint` (system services / PID 1 only).
///
/// Replaces hardcoded legacy PIDs (such as `CRYPTO_SERVER_PID = 5`) so clients remain
/// aligned with dynamic `init_server` PID assignment and ExoPhoenix cold respawns.
#[inline]
pub fn endpoint_owner_pid(endpoint: u64) -> Option<u32> {
    if endpoint == 0 {
        return None;
    }
    #[cfg(any(target_os = "none", target_os = "exo"))]
    {
        // SAFETY: `SYS_EXO_PLEDGE(0, 4, endpoint)` is a read-only kernel query with scalar arguments.
        let rc = unsafe { syscall3(SYS_EXO_PLEDGE, 0, 4, endpoint) };
        if rc > 0 && rc <= u32::MAX as i64 {
            Some(rc as u32)
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    {
        None
    }
}

/// Sees that a server has been started again: it knows nothing any more about this program, which has to introduce itself again.
pub struct ServerWatch {
    endpoint: u64,
    identity: u64,
    next_look_ms: u64,
}

impl ServerWatch {
    pub const fn new(endpoint: u64) -> Self {
        Self { endpoint, identity: 0, next_look_ms: 0 }
    }

    /// To be asked in each turn of a loop: it looks once a second.
    pub fn has_restarted(&mut self) -> bool {
        let now = monotonic_ms();
        if now < self.next_look_ms {
            return false;
        }
        self.next_look_ms = now + 1000;
        let Some(identity) = endpoint_owner_pid(self.endpoint).and_then(peer_identity) else { return false };
        let before = core::mem::replace(&mut self.identity, identity);
        before != 0 && before != identity
    }
}

/// Milliseconds since the start of the machine.
pub fn monotonic_ms() -> u64 {
    const CLOCK_MONOTONIC: u64 = 1;
    let mut time = [0i64; 2];
    #[cfg(any(target_os = "none", target_os = "exo"))]
    // SAFETY: `time` has the two words that the kernel writes.
    unsafe {
        syscall2(SYS_CLOCK_GETTIME, CLOCK_MONOTONIC, time.as_mut_ptr() as u64);
    }
    #[cfg(not(any(target_os = "none", target_os = "exo")))]
    let _ = (&mut time, CLOCK_MONOTONIC);
    time[0] as u64 * 1000 + time[1] as u64 / 1_000_000
}

/// Returns `true` iff `pid` holds one of the kernel-attested `ServiceClass` IDs in `allowed`.
#[inline]
pub fn peer_is_any_service(pid: u32, allowed: &[u8]) -> bool {
    if pid == 0 {
        return false;
    }
    let class = peer_service_class(pid);
    let mut i = 0usize;
    while i < allowed.len() {
        if allowed[i] == class {
            return true;
        }
        i += 1;
    }
    false
}

/// Whether a server may answer the process `sender_pid` at the endpoint that it gives, or does not have to answer (0).
///
/// The endpoint must be its own. Otherwise a program has a server send a message to another server, which obeys it.
#[inline]
pub const fn validate_reply_endpoint(sender_pid: u32, reply_endpoint: u64) -> bool {
    if reply_endpoint == 0 {
        return true;
    }
    let packed_pid = (reply_endpoint >> 32) as u32;
    // The highest bit is for the answers to the kernel itself, that has a list of those it waits for.
    sender_pid != 0
        && reply_endpoint >> 63 == 0
        && (packed_pid == sender_pid || reply_endpoint == sender_pid as u64)
}

/// Sends a fixed-size `#[repr(C)]` reply to `destination` (PID or reply endpoint).
#[inline]
pub fn send_reply<T>(destination: u64, reply: &T) -> i64 {
    if destination == 0 {
        return 0;
    }
    unsafe {
        syscall6(
            SYS_IPC_SEND,
            destination,
            reply as *const T as u64,
            size_of::<T>() as u64,
            0,
            0,
            0,
        )
    }
}

/// What a message to a server that asks for a token can carry: the token takes the end of it.
pub const TOKEN_MESSAGE_SIZE: usize = IPC_INLINE_PAYLOAD_SIZE - cap::EXO_CAP_TOKEN_WIRE_SIZE;

/// Writes to a server that only listens to those who have a token for it, whose content it wipes once it is sent.
///
/// The kernel gives such a token to the services of the system only, for one server and for a second or so. This one is given
/// back at once. Returns 0, or the error.
pub fn send_with_token(endpoint: u64, msg_type: u32, content: &[u8], timeout_ms: u64) -> i64 {
    #[repr(C)]
    struct Message {
        sender_pid: u32,
        msg_type: u32,
        payload: [u8; TOKEN_MESSAGE_SIZE],
        token: cap::ExoCapTokenWire,
    }
    const _: () = assert!(size_of::<Message>() == IPC_ENVELOPE_SIZE);
    let mut message = Message { sender_pid: 0, msg_type, payload: [0; TOKEN_MESSAGE_SIZE], token: cap::ExoCapTokenWire::empty() };
    let Some(place) = message.payload.get_mut(..content.len()) else { return E2BIG };
    // SAFETY: a question with numbers only: who has this endpoint. The kernel answers to services, and refuses the others.
    let server = match unsafe { syscall3(SYS_EXO_PLEDGE, 0, 4, endpoint) } {
        error @ ..0 => return error,
        server => server as u32,
    };
    place.copy_from_slice(content);
    // SAFETY: the kernel writes one token.
    let made = unsafe { syscall_arch::exo_cap_create(cap::EXO_CAP_TYPE_IPC_ENDPOINT, cap::EXO_CAP_RIGHT_IPC_SEND, server, &mut message.token) };
    if made < 0 {
        return made;
    }
    let (from, size, flags) = (&raw const message as u64, size_of::<Message>() as u64, ipc_send_timeout_flags(timeout_ms));
    // SAFETY: `message` lives through the call, with its size. The kernel writes who sends it.
    let sent = unsafe { syscall6(SYS_IPC_SEND, endpoint, from, size, flags, 0, 0) };
    // SAFETY: only a number.
    unsafe { syscall_arch::exo_cap_revoke(message.token.object_id() as u32) };
    for byte in &mut message.payload {
        // SAFETY: a valid reference.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    sent.min(0)
}

/// Makes the mailbox of this process ready for the answer to a question that is about to be asked, and throws away an answer
/// that came too late to the question before.
///
/// Nobody can open the mailbox of another process: an answer that comes before it is there is lost. Returns 0, or the error.
pub fn wait_for_answers(own_pid: u32) -> i64 {
    let mut old = [0u8; IPC_ENVELOPE_SIZE];
    loop {
        match recv_ipc_timeout(own_pid.into(), &mut old, 2) {
            Ok(true) => {}
            Ok(false) => return 0,
            Err(error) => return error,
        }
    }
}

/// What a server answers: a number that is not negative, and what goes with it.
#[repr(C)]
pub struct Answer {
    pub status: i64,
    pub data: [u8; 56],
}

impl Answer {
    pub fn u32(&self, at: usize) -> u32 {
        u32::from_le_bytes([0, 1, 2, 3].map(|i| self.data[at + i]))
    }

    pub fn u64(&self, at: usize) -> u64 {
        u64::from(self.u32(at)) | u64::from(self.u32(at + 4)) << 32
    }
}

/// Asks a server that answers in the mailbox of who asks, and waits `patience_ms`. An error is one of the server, or of the way.
pub fn ask(endpoint: u64, kind: u32, content: &[u8], patience_ms: u64) -> Result<Answer, i64> {
    // SAFETY: no argument.
    let own = unsafe { syscall0(SYS_GETPID) };
    let is_ready = wait_for_answers(own as u32);
    if is_ready < 0 {
        return Err(is_ready);
    }
    let sent = send_with_token(endpoint, kind, content, 1000);
    if sent < 0 {
        return Err(sent);
    }
    let mut answer = Answer { status: 0, data: [0; 56] };
    match recv_ipc_timeout(own as u64, &mut answer, patience_ms) {
        Ok(true) if answer.status >= 0 => Ok(answer),
        Ok(true) => Err(answer.status),
        Ok(false) => Err(ETIMEDOUT),
        Err(error) => Err(error),
    }
}

/// Asks `init` to stop the machine, after its servers. It only listens to the desktop and to the shell of the console.
/// Returns 0, or the error.
pub fn request_power_action(restart: bool) -> i64 {
    const INIT_ENDPOINT: u64 = 1;
    const POWER_ACTION: u32 = 10;
    send_with_token(INIT_ENDPOINT, POWER_ACTION, &[if restart { 1 } else { 2 }], 200)
}

/// Text for one call of the log, cut if it is too long.
struct LogLine {
    bytes: [u8; 256],
    used: usize,
}

impl core::fmt::Write for LogLine {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let room = &mut self.bytes[self.used..];
        let size = text.len().min(room.len());
        room[..size].copy_from_slice(&text.as_bytes()[..size]);
        self.used += size;
        Ok(())
    }
}

/// Says where and why a server stops. The place is a file of the server or of a library.
pub fn report_panic(banner: &[u8], info: &core::panic::PanicInfo) {
    use core::fmt::Write;
    if !banner.is_empty() {
        boot_log(banner);
    }
    let mut line = LogLine { bytes: [0; 256], used: 0 };
    let _ = match info.location() {
        Some(place) => writeln!(line, "panic at {}:{}: {}", place.file(), place.line(), info.message()),
        None => writeln!(line, "panic: {}", info.message()),
    };
    line.bytes[line.used - 1] = b'\n';
    boot_log(&line.bytes[..line.used]);
}

/// Ends a server that has panicked, so that `init_server` starts it again.
pub fn panic_exit(banner: &[u8], info: &core::panic::PanicInfo) -> ! {
    report_panic(banner, info);
    loop {
        // SAFETY: no argument is a pointer.
        unsafe {
            let _ = syscall1(SYS_EXIT, 1);
        }
    }
}

/// `#[panic_handler]` of a server for the host and `no_std`
/// (`#![cfg_attr(target_os = "none", no_std)]`): see [`panic_exit`].
#[macro_export]
macro_rules! ring1_panic_handler {
    ($banner:expr) => {
        #[cfg(all(target_os = "none", not(test)))]
        #[panic_handler]
        fn __exo_ring1_panic(info: &core::panic::PanicInfo) -> ! {
            $crate::panic_exit($banner, info)
        }
    };
}

/// `#[panic_handler]` of a `#![no_std]` server: see [`panic_exit`].
#[macro_export]
macro_rules! ring1_nostd_panic_handler {
    ($banner:expr) => {
        #[cfg(not(test))]
        #[panic_handler]
        fn __exo_ring1_panic(info: &core::panic::PanicInfo) -> ! {
            $crate::panic_exit($banner, info)
        }
    };
}

/// `#[panic_handler]` of `init_server`, that must never end: it stays, and leaves the processor to
/// the others.
#[macro_export]
macro_rules! init_panic_handler {
    ($banner:expr) => {
        #[cfg(not(test))]
        #[panic_handler]
        fn __exo_ring1_panic(info: &core::panic::PanicInfo) -> ! {
            $crate::report_panic($banner, info);
            loop {
                // SAFETY: no argument.
                unsafe {
                    let _ = $crate::syscall0($crate::SYS_SCHED_YIELD);
                }
            }
        }
    };
}
