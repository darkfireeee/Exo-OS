//! NVMe queue ring management (tail/head indices + phase tag).
//!
//! **Pure** logic (no MMIO) → testable. Index wraparound and phase tag
//! inversion are a classic source of bugs (reading a stale completion,
//! out-of-bounds doorbell). We isolate and test them here.

/// Submission Queue state: ring of `size` entries.
#[derive(Clone, Copy, Debug)]
pub struct SqRing {
    pub size: u16,
    pub tail: u16,
}

impl SqRing {
    pub const fn new(size: u16) -> Self {
        Self { size, tail: 0 }
    }

    /// Index where the next entry should be written (= current tail).
    #[inline]
    pub fn tail(&self) -> u16 {
        self.tail
    }

    /// Is there room? (the tail must not catch up to the controller-side head;
    /// here we bound to at most `size-1` in-flight entries).
    #[inline]
    pub fn next_tail(&self) -> u16 {
        if self.tail + 1 >= self.size {
            0
        } else {
            self.tail + 1
        }
    }

    /// Advances the tail after submission; returns the new tail value to write
    /// to the doorbell.
    #[inline]
    pub fn advance(&mut self) -> u16 {
        self.tail = self.next_tail();
        self.tail
    }
}

/// Completion Queue state: ring + expected phase tag.
#[derive(Clone, Copy, Debug)]
pub struct CqRing {
    pub size: u16,
    pub head: u16,
    /// Expected phase for a *new* entry. Starts at `true` (1) because the CQ
    /// is zero-initialized and the controller writes P=1 on the first pass.
    pub phase: bool,
}

impl CqRing {
    pub const fn new(size: u16) -> Self {
        Self {
            size,
            head: 0,
            phase: true,
        }
    }

    #[inline]
    pub fn head(&self) -> u16 {
        self.head
    }

    /// Returns whether an entry whose phase bit is `entry_phase` is a *new*
    /// completion (vs. a leftover from the previous pass).
    #[inline]
    pub fn entry_is_new(&self, entry_phase: bool) -> bool {
        entry_phase == self.phase
    }

    /// Consumes the current entry: advances head and flips the phase on
    /// wraparound. Returns the new head value (for the doorbell).
    #[inline]
    pub fn advance(&mut self) -> u16 {
        if self.head + 1 >= self.size {
            self.head = 0;
            self.phase = !self.phase; // new pass → inverted phase
        } else {
            self.head += 1;
        }
        self.head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sq_tail_wraps_at_size() {
        let mut sq = SqRing::new(4);
        assert_eq!(sq.tail(), 0);
        assert_eq!(sq.advance(), 1);
        assert_eq!(sq.advance(), 2);
        assert_eq!(sq.advance(), 3);
        assert_eq!(sq.advance(), 0, "le tail doit wrapper à size");
    }

    #[test]
    fn cq_phase_flips_on_wrap() {
        let mut cq = CqRing::new(2);
        assert!(cq.phase, "phase initiale = 1");
        // A new entry has phase==1 on the first pass.
        assert!(cq.entry_is_new(true));
        assert!(!cq.entry_is_new(false));
        cq.advance(); // head 0→1
        assert!(cq.phase);
        cq.advance(); // head 1→0, wrap → phase flips
        assert_eq!(cq.head, 0);
        assert!(!cq.phase, "après un tour, phase attendue = 0");
        // Now a new entry has phase==0.
        assert!(cq.entry_is_new(false));
        assert!(!cq.entry_is_new(true));
    }

    #[test]
    fn cq_two_full_laps_returns_to_initial_phase() {
        let mut cq = CqRing::new(3);
        for _ in 0..3 {
            cq.advance();
        }
        assert!(!cq.phase);
        for _ in 0..3 {
            cq.advance();
        }
        assert!(cq.phase, "deux tours complets → phase initiale");
        assert_eq!(cq.head, 0);
    }

    #[test]
    fn sq_size_one_always_zero() {
        // Degenerate case: size 1 → tail stays 0.
        let mut sq = SqRing::new(1);
        assert_eq!(sq.advance(), 0);
        assert_eq!(sq.advance(), 0);
    }
}
