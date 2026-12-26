//! What the kernel tells `exo_shield` (`servers/exo_shield`): who was refused something, who has crashed, who has ended.
//!
//! The kernel does not wait for the server, and does not need it: it has refused already. An event is put in a list of 256,
//! that the server empties by itself (`SYS_EXO_SHIELD_DRAIN`). When the list is full, the new event is lost, and counted.
//! `push` never blocks and never panics.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

use crate::process::core::pid::PID_BITMAP_WORDS;

/// Where `exo_shield` listens.
pub const SHIELD_ENDPOINT: u64 = 10;

/// Ring capacity (power of 2). 256 events awaiting drain.
const RING_SIZE: usize = 256;

/// Event category: `judge::kind` in `exo_shield`.
pub mod event_type {
    pub const PROCESS: u8 = 0;
    pub const SYSCALL: u8 = 1;
    pub const MEMORY: u8 = 2;
    pub const NETWORK: u8 = 3;
    pub const IPC: u8 = 4;
    pub const CAPABILITY: u8 = 5;
    /// The process has ended: its number will be given to another one.
    pub const GONE: u8 = 6;
    /// A file was refused; the opcode says why (`file_refusal`).
    pub const FILESYSTEM: u8 = 7;
}

/// Why a file was refused.
pub mod file_refusal {
    /// It is part of the system.
    pub const SYSTEM: u32 = 1;
    /// Its rights, or those of a directory on the way.
    pub const PRIVATE: u32 = 2;
    /// A program that is not on the signed list.
    pub const NOT_SIGNED: u32 = 3;
}

/// `judge.rs` in `exo_shield` says how many points each one is worth.
pub mod severity {
    pub const LOW: u8 = 0;
    pub const MEDIUM: u8 = 1;
    pub const HIGH: u8 = 2;
    pub const CRITICAL: u8 = 3;
}

/// Security event forwarded to shield. Stable `#[repr(C)]` layout = drain
/// syscall ABI (the server reads exactly this structure).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ShieldEvent {
    /// Target PID of the event.
    pub pid: u32,
    /// Category (`event_type::*`).
    pub event_type: u8,
    /// Severity (`severity::*`).
    pub severity: u8,
    pub _pad: [u8; 2],
    /// Operation code (syscall number, network opcode, exec action...).
    pub opcode: u32,
    pub _pad2: u32,
    /// Generic argument 0 (address, ppid, size...).
    pub arg0: u64,
    /// Generic argument 1.
    pub arg1: u64,
    /// Monotonic sequence number (order + loss detection on server side).
    pub seq: u64,
}

impl ShieldEvent {
    pub const fn zero() -> Self {
        Self {
            pid: 0,
            event_type: 0,
            severity: 0,
            _pad: [0; 2],
            opcode: 0,
            _pad2: 0,
            arg0: 0,
            arg1: 0,
            seq: 0,
        }
    }

    /// Ergonomic constructor for push call sites.
    #[inline]
    pub fn new(pid: u32, event_type: u8, severity: u8, opcode: u32, arg0: u64, arg1: u64) -> Self {
        Self {
            pid,
            event_type,
            severity,
            _pad: [0; 2],
            opcode,
            _pad2: 0,
            arg0,
            arg1,
            seq: 0,
        }
    }
}

/// Byte size of a `ShieldEvent` — exposed for syscall ABI.
pub const SHIELD_EVENT_SIZE: usize = core::mem::size_of::<ShieldEvent>();

static RING: Mutex<[ShieldEvent; RING_SIZE]> = Mutex::new([ShieldEvent::zero(); RING_SIZE]);
/// Write position (monotonic, modulo RING_SIZE on indexing).
static HEAD: AtomicUsize = AtomicUsize::new(0);
/// Read/drain position (monotonic).
static TAIL: AtomicUsize = AtomicUsize::new(0);
/// Global sequence counter.
static SEQ: AtomicU64 = AtomicU64::new(0);
/// Dropped events (ring full — server lagging or absent).
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// Total pushed events.
static PUSHED: AtomicU64 = AtomicU64::new(0);

/// The processes that exo_shield has heard of, one bit each. Only their end is told: programs that start and end by
/// thousands must not fill the ring.
static KNOWN: [AtomicU64; PID_BITMAP_WORDS] = [const { AtomicU64::new(0) }; PID_BITMAP_WORDS];

fn known(pid: u32) -> Option<(&'static AtomicU64, u64)> {
    KNOWN.get(pid as usize / 64).map(|word| (word, 1 << (pid % 64)))
}

/// exo_shield has a reason to remember this process.
pub fn remember(pid: u32) {
    if let Some((word, bit)) = known(pid) {
        word.fetch_or(bit, Ordering::Relaxed);
    }
}

/// Tells exo_shield to forget a process, before its number serves again: the next one has done nothing. Called at
/// the end of a process, and again when its number is given, in case the ring was full.
pub fn forget(pid: u32) {
    if let Some((word, bit)) = known(pid).filter(|(word, bit)| word.load(Ordering::Relaxed) & bit != 0) {
        if push(ShieldEvent::new(pid, event_type::GONE, severity::LOW, 0, 0, 0)) {
            word.fetch_and(!bit, Ordering::Relaxed);
        }
    }
}

/// How many events of one process may wait at the same time: 8, 16, 32 or 64. A program that makes noise on purpose
/// must not hide what the others do, nor its own next crime.
fn share_of_one(severity: u8) -> usize {
    8 << severity.min(severity::CRITICAL)
}

/// Pushes a security event to the shield. **Non-blocking, best-effort**:
/// if ring is full, the newest event is DROPPED (counted), and the answer is false. Never panics
/// Safe from any non-NMI context.
pub fn push(mut ev: ShieldEvent) -> bool {
    let mut ring = RING.lock();
    let head = HEAD.load(Ordering::Relaxed);
    let tail = TAIL.load(Ordering::Acquire);
    let waiting = head.wrapping_sub(tail).min(RING_SIZE);
    let is_noise = ev.event_type != event_type::GONE
        && (0..waiting).filter(|i| ring[tail.wrapping_add(*i) % RING_SIZE].pid == ev.pid).count() >= share_of_one(ev.severity);
    if waiting >= RING_SIZE || is_noise {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    ev.seq = SEQ.fetch_add(1, Ordering::Relaxed);
    ring[head % RING_SIZE] = ev;
    HEAD.store(head.wrapping_add(1), Ordering::Release);
    PUSHED.fetch_add(1, Ordering::Relaxed);
    true
}

/// Whether `exo_shield` would only throw this away: everything is refused to a program that it has confined, thousands of
/// times a second if the program insists. What such a program does for its parent (a crash, a door) is still told.
fn is_known_already(pid: u32, event_type: u8, severity: u8) -> bool {
    use crate::security::zero_trust::{process_restrictions, restriction_flags::SANDBOX_FULL};
    severity < severity::CRITICAL
        && matches!(event_type, event_type::SYSCALL | event_type::IPC | event_type::CAPABILITY | event_type::FILESYSTEM)
        && process_restrictions(pid) & SANDBOX_FULL != 0
}

/// Push shortcut (avoids constructing a `ShieldEvent` at call site).
#[inline]
pub fn push_event(pid: u32, event_type: u8, severity: u8, opcode: u32, arg0: u64, arg1: u64) {
    if !is_known_already(pid, event_type, severity) && push(ShieldEvent::new(pid, event_type, severity, opcode, arg0, arg1)) {
        remember(pid);
    }
}

/// Who has started this process, if it can be judged for it: a program may have its children do what it does not want to be
/// seen doing. 0 for `init`, and for the tests of conformity, whose children do everything that is wrong.
pub fn parent_of(pid: u32) -> u64 {
    use crate::process::core::{pid::Pid, registry::PROCESS_REGISTRY};
    let parent = PROCESS_REGISTRY.find_by_pid(Pid(pid)).map(|pcb| pcb.shown_ppid());
    parent.and_then(|parent| PROCESS_REGISTRY.find_by_pid(parent)).filter(|pcb| !pcb.is_root()).map_or(0, |pcb| pcb.pid.0.into())
}

/// Tells that `pid` was refused a file.
pub fn file_refused(pid: u32, why: u32, severity: u8) {
    if pid > 1 {
        push_event(pid, event_type::FILESYSTEM, severity, why, 0, 0);
    }
}

/// Drains up to `out.len()` events into `out`. Returns the number of copied items.
/// Called by drain syscall (exo_shield server).
#[cfg(test)]
pub fn drain(out: &mut [ShieldEvent]) -> usize {
    let n = peek(out);
    advance(n);
    n
}

/// Peeks up to `out.len()` events into `out` without advancing the tail.
/// Pair with `advance(n)` once the caller finishes delivering them to userspace.
pub fn peek(out: &mut [ShieldEvent]) -> usize {
    if out.is_empty() {
        return 0;
    }
    let ring = RING.lock();
    let head = HEAD.load(Ordering::Acquire);
    let mut tail = TAIL.load(Ordering::Relaxed);
    let mut n = 0;
    while tail != head && n < out.len() {
        out[n] = ring[tail % RING_SIZE];
        tail = tail.wrapping_add(1);
        n += 1;
    }
    n
}

/// Advances the drain tail by up to `count` already-peeked events.
pub fn advance(count: usize) {
    if count == 0 {
        return;
    }
    let _ring = RING.lock();
    let head = HEAD.load(Ordering::Acquire);
    let tail = TAIL.load(Ordering::Relaxed);
    let avail = head.wrapping_sub(tail);
    let step = count.min(avail);
    TAIL.store(tail.wrapping_add(step), Ordering::Release);
}

/// Feed statistics snapshot.
#[derive(Debug, Clone, Copy)]
pub struct ShieldFeedStats {
    pub pushed: u64,
    pub dropped: u64,
    pub pending: usize,
}

pub fn stats() -> ShieldFeedStats {
    let head = HEAD.load(Ordering::Acquire);
    let tail = TAIL.load(Ordering::Acquire);
    ShieldFeedStats {
        pushed: PUSHED.load(Ordering::Relaxed),
        dropped: DROPPED.load(Ordering::Relaxed),
        pending: head.wrapping_sub(tail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        // Drain everything to start clean (tests share static ring).
        let mut sink = [ShieldEvent::zero(); RING_SIZE];
        while drain(&mut sink) == RING_SIZE {}
    }

    #[test]
    fn push_then_drain_preserves_order_and_data() {
        reset();
        push_event(42, event_type::SYSCALL, severity::HIGH, 57, 0xAA, 0xBB);
        push_event(43, event_type::PROCESS, severity::CRITICAL, 59, 0xCC, 0xDD);

        let mut out = [ShieldEvent::zero(); 8];
        let n = drain(&mut out);
        assert!(n >= 2);
        // The last two of our pair must appear in order.
        let a = out[n - 2];
        let b = out[n - 1];
        assert_eq!(a.pid, 42);
        assert_eq!(a.event_type, event_type::SYSCALL);
        assert_eq!(a.opcode, 57);
        assert_eq!(b.pid, 43);
        assert_eq!(b.severity, severity::CRITICAL);
        assert!(b.seq > a.seq, "seq monotone");
    }

    #[test]
    fn the_end_of_a_known_process_is_told_once() {
        reset();
        forget(1234);
        push_event(1234, event_type::MEMORY, severity::CRITICAL, 0, 0, 0);
        forget(1234);
        forget(1234);
        forget(u32::MAX);
        let mut out = [ShieldEvent::zero(); RING_SIZE];
        let n = drain(&mut out);
        let ends = out[..n].iter().filter(|e| e.pid == 1234).map(|e| e.event_type);
        assert!(ends.eq([event_type::MEMORY, event_type::GONE]));
        // With a full ring, it is told the next time.
        push_event(1235, event_type::MEMORY, severity::CRITICAL, 0, 0, 0);
        (2000..2000 + RING_SIZE as u32).for_each(|pid| push_event(pid, event_type::MEMORY, severity::LOW, 0, 0, 0));
        forget(1235);
        reset();
        forget(1235);
        let n = drain(&mut out);
        assert!(out[..n].iter().any(|e| (e.pid, e.event_type) == (1235, event_type::GONE)));
    }

    #[test]
    fn noise_hides_nothing() {
        reset();
        for _ in 0..RING_SIZE {
            push_event(1240, event_type::MEMORY, severity::LOW, 0, 0, 0);
            push_event(1241, event_type::FILESYSTEM, severity::MEDIUM, 0, 0, 0);
        }
        push_event(1240, event_type::SYSCALL, severity::CRITICAL, 9, 0, 0);
        push_event(1242, event_type::IPC, severity::HIGH, 0, 0, 0);
        forget(1240);
        let mut out = [ShieldEvent::zero(); RING_SIZE];
        let n = drain(&mut out);
        let of = |pid: u32| out[..n].iter().filter(|e| e.pid == pid).count();
        assert_eq!((of(1240), of(1241), of(1242)), (8 + 1 + 1, 16, 1));
    }

    #[test]
    fn a_confined_program_fills_nothing_but_hides_nothing_grave() {
        use crate::security::zero_trust::{quarantine_process, release_process_quarantine};
        const PID: u32 = 1250;
        reset();
        assert!(quarantine_process(PID));
        let lost = stats().dropped;
        for _ in 0..10 * RING_SIZE {
            push_event(PID, event_type::SYSCALL, severity::HIGH, 35, 0, 0);
            push_event(PID, event_type::FILESYSTEM, severity::LOW, 2, 0, 0);
        }
        // A child that has itself confined first must not hide its crash from the count of its parent.
        push_event(PID, event_type::MEMORY, severity::HIGH, 0xDE, 0, 7);
        push_event(PID, event_type::SYSCALL, severity::CRITICAL, 1, 0, 0);
        let mut out = [ShieldEvent::zero(); RING_SIZE];
        let n = drain(&mut out);
        let seen: Vec<_> = out[..n].iter().filter(|e| e.pid == PID).map(|e| (e.event_type, e.opcode)).collect();
        assert_eq!(seen, [(event_type::MEMORY, 0xDE), (event_type::SYSCALL, 1)]);
        assert_eq!(stats().dropped, lost);
        assert!(release_process_quarantine(PID));
        push_event(PID, event_type::SYSCALL, severity::HIGH, 35, 0, 0);
        assert_eq!(drain(&mut out), 1);
        forget(PID);
    }

    #[test]
    fn drain_empty_returns_zero() {
        reset();
        let mut out = [ShieldEvent::zero(); 4];
        assert_eq!(drain(&mut out), 0);
    }

    #[test]
    fn overflow_drops_without_panic() {
        reset();
        // Fill beyond capacity -> surpluses are DROPPED, no panic.
        for i in 0..(RING_SIZE + 32) {
            push_event(i as u32, event_type::MEMORY, severity::LOW, 0, 0, 0);
        }
        assert!(stats().dropped >= 32, "les surplus doivent être comptés");
        // Ring contains at most RING_SIZE events.
        let mut out = [ShieldEvent::zero(); RING_SIZE];
        let n = drain(&mut out);
        assert!(n <= RING_SIZE);
    }
}
