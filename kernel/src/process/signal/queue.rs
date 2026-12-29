//! Signals that wait for a thread, with what is known of each.

use crate::scheduler::sync::spinlock::SpinLock;
use core::sync::atomic::{AtomicU64, Ordering};

/// Number of signals that only wait once each: 1 to 31. The others (32 to 63) wait as many times as they were sent.
const STANDARD: usize = 31;
/// Real-time signals that wait for one thread, all of them together. POSIX asks for 32.
const REAL_TIME: usize = 64;

/// Who has sent a signal, and why.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct SigInfo {
    /// Signal number (1..63).
    pub signo: u32,
    /// `SI_USER`, `SI_KERNEL`…, or what an instruction or a child has done.
    pub code: i32,
    /// Sender PID (0 if kernel), or the child that the signal is about.
    pub sender_pid: u32,
    pub sender_uid: u32,
    /// Status of the child that the signal is about.
    pub status: i32,
    /// Address that an instruction has not been allowed to use, or where it is.
    pub address: u64,
}

impl SigInfo {
    pub const SI_USER: i32 = 0;
    pub const SI_KERNEL: i32 = 0x80;
    pub const SI_TKILL: i32 = -6;

    const NONE: Self = Self { signo: 0, code: 0, sender_pid: 0, sender_uid: 0, status: 0, address: 0 };

    /// From a program. `code` says by which call.
    pub fn from_program(sig: u8, code: i32, sender_pid: u32, sender_uid: u32) -> Self {
        Self { signo: sig.into(), code, sender_pid, sender_uid, ..Self::NONE }
    }

    /// In plain words, for the kernel that comes after this one.
    pub fn words(&self) -> [u64; 6] {
        let &Self { signo, code, sender_pid, sender_uid, status, address } = self;
        [signo.into(), code.cast_unsigned().into(), sender_pid.into(), sender_uid.into(), status.cast_unsigned().into(), address]
    }

    pub fn from_words(words: [u64; 6]) -> Self {
        let [signo, code, sender_pid, sender_uid, status, address] = words;
        Self {
            signo: signo as u32, code: (code as u32).cast_signed(), sender_pid: sender_pid as u32, sender_uid: sender_uid as u32,
            status: (status as u32).cast_signed(), address,
        }
    }

    /// From the kernel itself.
    pub fn kernel(sig: u8) -> Self {
        Self { signo: sig.into(), code: Self::SI_KERNEL, ..Self::NONE }
    }
}

struct Waiting {
    standard: [SigInfo; STANDARD],
    /// In the order in which they came.
    real_time: [SigInfo; REAL_TIME],
    count: usize,
}

pub struct SigQueue {
    /// Bit `n - 1`: the signal `n` waits. Read without the lock.
    pending: AtomicU64,
    waiting: SpinLock<Waiting>,
}

impl SigQueue {
    pub const fn new() -> Self {
        const EMPTY: Waiting = Waiting { standard: [SigInfo::NONE; STANDARD], real_time: [SigInfo::NONE; REAL_TIME], count: 0 };
        Self { pending: AtomicU64::new(0), waiting: SpinLock::new(EMPTY) }
    }

    /// The signals that wait, as a mask.
    #[inline(always)]
    pub fn pending(&self) -> u64 {
        self.pending.load(Ordering::Acquire)
    }

    /// `false` if too many real-time signals wait already. A standard one that waits already stays as it came.
    pub fn enqueue(&self, info: SigInfo) -> bool {
        let sig = info.signo as usize;
        if !(1..=63).contains(&sig) {
            return false;
        }
        let bit = 1u64 << (sig - 1);
        let mut waiting = self.waiting.lock();
        if sig <= STANDARD {
            if self.pending.load(Ordering::Relaxed) & bit == 0 {
                waiting.standard[sig - 1] = info;
            }
        } else {
            let count = waiting.count;
            let Some(place) = waiting.real_time.get_mut(count) else { return false };
            *place = info;
            waiting.count += 1;
        }
        self.pending.fetch_or(bit, Ordering::AcqRel);
        true
    }

    /// Takes the first signal that `mask` does not block. The orders to end and to stop come before all the others: a
    /// program that sends itself signals without end would never see them. Then the lowest number, as POSIX wants it.
    pub fn dequeue(&self, mask: u64) -> Option<SigInfo> {
        use super::default::Signal;
        let free = self.pending() & !mask;
        if free == 0 {
            return None;
        }
        let mut waiting = self.waiting.lock();
        let free = self.pending() & !mask;
        let first = [Signal::SIGKILL, Signal::SIGSTOP].map(Signal::number).into_iter().find(|sig| free & 1 << (sig - 1) != 0);
        let sig = match first {
            Some(sig) => sig,
            None if free != 0 => free.trailing_zeros() as u8 + 1,
            None => return None,
        };
        let bit = 1u64 << (sig - 1);
        if usize::from(sig) <= STANDARD {
            self.pending.fetch_and(!bit, Ordering::AcqRel);
            return Some(waiting.standard[usize::from(sig) - 1]);
        }
        let count = waiting.count;
        let is_this_one = |info: &SigInfo| info.signo == u32::from(sig);
        let at = waiting.real_time[..count].iter().position(is_this_one)?;
        let info = waiting.real_time[at];
        waiting.real_time.copy_within(at + 1..count, at);
        waiting.count -= 1;
        if !waiting.real_time[at..count - 1].iter().any(is_this_one) {
            self.pending.fetch_and(!bit, Ordering::AcqRel);
        }
        Some(info)
    }

    /// Those that wait, for the kernel that comes after this one. The queue stays as it is.
    pub fn to_be_kept(&self) -> alloc::vec::Vec<[u64; 6]> {
        let waiting = self.waiting.lock();
        let pending = self.pending();
        let standard = waiting.standard.iter().zip(0..).filter(|&(_, bit)| pending >> bit & 1 != 0).map(|(info, _)| info);
        standard.chain(waiting.real_time.iter().take(waiting.count)).map(SigInfo::words).collect()
    }

    /// Forgets those of `mask`.
    pub fn forget(&self, mask: u64) {
        while self.dequeue(!mask).is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(queue: &SigQueue, mask: u64) -> std::vec::Vec<u32> {
        core::iter::from_fn(|| queue.dequeue(mask)).map(|info| info.signo).collect()
    }

    #[test]
    fn another_queue_can_have_the_same_signals() {
        let queue = SigQueue::new();
        for (sender, sig) in [(5, 40), (6, 10), (7, 40), (8, 34), (9, 10)] {
            queue.enqueue(SigInfo { status: -3, address: u64::MAX - 1, ..SigInfo::from_program(sig, SigInfo::SI_TKILL, sender, 1000) });
        }
        let next = SigQueue::new();
        queue.to_be_kept().into_iter().for_each(|words| assert!(next.enqueue(SigInfo::from_words(words))));
        assert_eq!(next.pending(), queue.pending());
        loop {
            let (left, right) = (queue.dequeue(0), next.dequeue(0));
            assert_eq!(left, right);
            if left.is_none() {
                break;
            }
        }
        assert!(SigQueue::new().to_be_kept().is_empty());
    }

    #[test]
    fn an_order_to_end_comes_before_a_signal_sent_without_end() {
        let queue = SigQueue::new();
        for sig in [1, 2, 9, 19, 40] {
            assert!(queue.enqueue(SigInfo::kernel(sig)));
        }
        assert_eq!(queue.dequeue(0).map(|info| info.signo), Some(9));
        // It calls itself again from its handler.
        assert!(queue.enqueue(SigInfo::kernel(1)));
        assert_eq!(numbers(&queue, 0), [19, 1, 2, 40]);
        assert_eq!(queue.pending(), 0);
    }

    #[test]
    fn each_signal_keeps_who_has_sent_it() {
        let queue = SigQueue::new();
        let first = SigInfo::from_program(10, SigInfo::SI_USER, 77, 1000);
        assert!(queue.enqueue(first) && queue.enqueue(SigInfo::from_program(10, SigInfo::SI_USER, 78, 1001)));
        assert_eq!((queue.dequeue(0), queue.dequeue(0)), (Some(first), None));
    }

    #[test]
    fn real_time_signals_wait_in_their_order_and_have_a_limit() {
        let queue = SigQueue::new();
        let of = |sig, from| SigInfo::from_program(sig, SigInfo::SI_USER, from, 0);
        for from in 0..REAL_TIME as u32 / 2 {
            assert!(queue.enqueue(of(50, from)) && queue.enqueue(of(34, from)));
        }
        assert!(!queue.enqueue(of(34, 99)) && queue.enqueue(of(3, 5)), "one kind of signal fills the place of another");
        assert_eq!(queue.dequeue(0), Some(of(3, 5)));
        // 34 is blocked: those of 50 come in their order.
        for from in 0..REAL_TIME as u32 / 2 {
            assert_eq!(queue.dequeue(1 << 33), Some(of(50, from)));
        }
        assert_eq!((queue.dequeue(1 << 33), queue.pending()), (None, 1 << 33));
        for from in 0..REAL_TIME as u32 / 2 {
            assert_eq!(queue.dequeue(0), Some(of(34, from)));
        }
        assert_eq!((queue.dequeue(0), queue.pending()), (None, 0));
        assert!(!queue.enqueue(of(0, 0)) && !queue.enqueue(of(64, 0)));
    }

    #[test]
    fn some_can_be_forgotten_and_not_the_others() {
        let queue = SigQueue::new();
        for sig in [5, 17, 35, 35, 36] {
            assert!(queue.enqueue(SigInfo::kernel(sig)));
        }
        queue.forget(1 << 16 | 1 << 34);
        assert_eq!(numbers(&queue, 0), [5, 36]);
    }
}
