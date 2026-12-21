//! Order-2 Markov chain over EventType for ExoShield.
//!
//! Tracks trigrams (e_{t-2}, e_{t-1}, e_t) per PID.
//! Computes "surprise" = -log₂(P(e_t | e_{t-2}, e_{t-1})) when an unusual
//! event type is observed in its context.
//!
//! 9 EventType categories × 9 × 9 = 729 trigram counters.
//! Laplace smoothing (prior=1): no infinite surprise, ready from boot.
//! Learns online: surprise decreases for recurring patterns.
//! Per-PID state: 64 slots max, simplified modulo-based LRU eviction.

use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

// ── Constants ─────────────────────────────────────────────────────────────────

/// Number of EventType categories (must match behavioral::sequence::EventType)
pub const MARKOV_CATS: usize = 9;
/// Simultaneously tracked PIDs
pub const MARKOV_MAX_PIDS: usize = 64;
/// Laplace smoothing: initial count
const LAPLACE: u32 = 1;

// ── -log₂(n/d) in Q16.16 ────────────────────────────────────────────────────

fn neg_log2_ratio(num: u32, denom: u32) -> i32 {
    if denom == 0 { return 20 << 16; }
    if num >= denom { return 0; }
    if num == 0 { return 20 << 16; }

    // -log₂(n/d) = floor_log₂(d) - floor_log₂(n), integer approximation
    let fl_d = (31u32.saturating_sub(denom.leading_zeros())) as i32;
    let fl_n = (31u32.saturating_sub(num.leading_zeros())) as i32;
    ((fl_d - fl_n) << 16).clamp(0, 20 << 16)
}

/// Maximum surprise (in Q16.16 bits) that is still allowed to update the
/// online baseline. Prevents an attacker from poisoning the chain by repeating
/// extreme anomalous transitions.
const MAX_LEARN_SURPRISE_Q16: i32 = 6 << 16;

// ── PID state ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct PidState {
    pid: u32,
    e1: u8,     // event 2 steps ago
    e2: u8,     // event 1 step ago
    seen: u8,   // number of events observed for this PID (0, 1, or 2+)
    active: bool,
}

impl PidState {
    const fn empty() -> Self {
        Self { pid: 0, e1: 0, e2: 0, seen: 0, active: false }
    }
}

// ── Markov chain ──────────────────────────────────────────────────────────────

pub struct MarkovChain {
    /// counts[e1 * 81 + e2 * 9 + e3]
    counts: [u32; MARKOV_CATS * MARKOV_CATS * MARKOV_CATS],
    /// bigram[e1 * 9 + e2] = Σ_{e3} counts[e1][e2][e3]
    bigram: [u32; MARKOV_CATS * MARKOV_CATS],
    pid_states: [PidState; MARKOV_MAX_PIDS],
    total_events: u64,
}

impl MarkovChain {
    pub const fn new() -> Self {
        Self {
            // Uniform Laplace prior
            counts: [LAPLACE; MARKOV_CATS * MARKOV_CATS * MARKOV_CATS],
            bigram: [LAPLACE * MARKOV_CATS as u32; MARKOV_CATS * MARKOV_CATS],
            pid_states: [PidState::empty(); MARKOV_MAX_PIDS],
            total_events: 0,
        }
    }

    #[inline]
    fn cat(et: u8) -> usize {
        (et as usize).min(MARKOV_CATS - 1)
    }

    fn pid_slot(&mut self, pid: u32) -> usize {
        // Look for an existing slot
        for i in 0..MARKOV_MAX_PIDS {
            if self.pid_states[i].active && self.pid_states[i].pid == pid {
                return i;
            }
        }
        // Free slot
        for i in 0..MARKOV_MAX_PIDS {
            if !self.pid_states[i].active {
                self.pid_states[i] = PidState { pid, e1: 0, e2: 0, seen: 0, active: true };
                return i;
            }
        }
        // Deterministic eviction by pid % MAX_PIDS
        let slot = (pid as usize) % MARKOV_MAX_PIDS;
        self.pid_states[slot] = PidState { pid, e1: 0, e2: 0, seen: 0, active: true };
        slot
    }

    /// Observe an event for a PID.
    /// Returns the Q16.16 surprise [0, 20<<16] BEFORE updating the counters.
    pub fn observe(&mut self, pid: u32, event_type: u8) -> i32 {
        let slot = self.pid_slot(pid);
        let e3 = Self::cat(event_type);
        let seen = self.pid_states[slot].seen;

        let surprise = if seen < 2 {
            // Do not fabricate synthetic (0, 0, e3) trigrams during warmup;
            // report uniform Laplace prior surprise until 2 events exist.
            if seen == 0 {
                self.pid_states[slot].e1 = e3 as u8;
                self.pid_states[slot].seen = 1;
            } else {
                self.pid_states[slot].e2 = e3 as u8;
                self.pid_states[slot].seen = 2;
            }
            neg_log2_ratio(LAPLACE, LAPLACE * MARKOV_CATS as u32)
        } else {
            let e1 = self.pid_states[slot].e1 as usize;
            let e2 = self.pid_states[slot].e2 as usize;
            let s = neg_log2_ratio(
                self.counts[e1 * 81 + e2 * 9 + e3],
                self.bigram[e1 * 9 + e2],
            );

            // Avoid poisoning the online baseline with extreme anomalies.
            if s < MAX_LEARN_SURPRISE_Q16 {
                self.counts[e1 * 81 + e2 * 9 + e3] =
                    self.counts[e1 * 81 + e2 * 9 + e3].saturating_add(1);
                self.bigram[e1 * 9 + e2] =
                    self.bigram[e1 * 9 + e2].saturating_add(1);
            }

            // Advance PID state
            self.pid_states[slot].e1 = e2 as u8;
            self.pid_states[slot].e2 = e3 as u8;
            s
        };

        self.total_events = self.total_events.wrapping_add(1);
        surprise
    }

    /// Surprise for a trigram (read-only, without updating).
    pub fn surprise_for(&self, e1: u8, e2: u8, e3: u8) -> i32 {
        let i1 = Self::cat(e1);
        let i2 = Self::cat(e2);
        let i3 = Self::cat(e3);
        neg_log2_ratio(
            self.counts[i1 * 81 + i2 * 9 + i3],
            self.bigram[i1 * 9 + i2],
        )
    }

    /// Clear a PID's state (call on process exit).
    pub fn clear_pid(&mut self, pid: u32) {
        for i in 0..MARKOV_MAX_PIDS {
            if self.pid_states[i].active && self.pid_states[i].pid == pid {
                self.pid_states[i].active = false;
                return;
            }
        }
    }

    pub fn total_events(&self) -> u64 { self.total_events }
}

// ── Normalization ─────────────────────────────────────────────────────────────

/// Normalizes raw surprise (0..20<<16) to Q16.16 [0, 65536].
/// ≥ 8 bits of surprise → 65536 (maximum anomaly).
pub fn normalize_surprise(s: i32) -> i32 {
    const MAX_BITS: i32 = 8 << 16;
    if s >= MAX_BITS { return 1 << 16; }
    if s <= 0 { return 0; }
    ((s as i64 * 65_536) / (MAX_BITS as i64)) as i32
}

// ── Static global ─────────────────────────────────────────────────────────────

static MARKOV: Mutex<MarkovChain> = Mutex::new(MarkovChain::new());
static MARKOV_READY: AtomicBool = AtomicBool::new(false);

/// Resets the Markov chain to its uniform Laplace prior and marks it ready.
pub fn markov_init() {
    *MARKOV.lock() = MarkovChain::new();
    MARKOV_READY.store(true, Ordering::Release);
}

/// Observe an event for a PID. Returns normalized Q16.16 surprise [0, 65536].
pub fn markov_observe(pid: u32, event_type: u8) -> i32 {
    if !MARKOV_READY.load(Ordering::Acquire) { return 0; }
    let raw = MARKOV.lock().observe(pid, event_type);
    normalize_surprise(raw)
}

/// Clear a PID's state (process termination).
pub fn markov_clear_pid(pid: u32) {
    if MARKOV_READY.load(Ordering::Acquire) {
        MARKOV.lock().clear_pid(pid);
    }
}

pub fn markov_total_events() -> u64 {
    MARKOV.lock().total_events()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markov_uniform_prior_gives_moderate_surprise() {
        let m = MarkovChain::new();
        // With uniform prior P(e3|e1,e2) = 1/9 → surprise ≈ 3 bits
        let s = m.surprise_for(0, 0, 0);
        // floor_log2(9)=3, floor_log2(1)=0 → 3*65536=196608 in Q16.16
        assert!(s >= 2 << 16, "surprise={}", s);
        assert!(s <= 20 << 16);
    }

    #[test]
    fn markov_repeated_pattern_lowers_surprise() {
        let mut m = MarkovChain::new();
        // Reinforce Syscall→FileAccess→Syscall 100 times
        for _ in 0..100 {
            m.observe(1, 0); // Syscall
            m.observe(1, 4); // FileAccess
            m.observe(1, 0); // Syscall
        }
        let after = m.surprise_for(0, 4, 0); // Syscall|FileAccess|Syscall: common
        let novel = m.surprise_for(0, 1, 2); // Syscall|MemAccess|NetConnect: rare
        assert!(after < novel, "after={} novel={}", after, novel);
    }

    #[test]
    fn markov_novel_sequence_higher_surprise() {
        let mut m = MarkovChain::new();
        // Massively reinforce FileAccess→FileAccess→FileAccess
        for _ in 0..1000 {
            m.observe(42, 4);
            m.observe(42, 4);
            m.observe(42, 4);
        }
        let normal = m.surprise_for(4, 4, 4); // common pattern
        let novel = m.surprise_for(4, 4, 5);  // unexpected PrivChange
        assert!(novel > normal, "novel={} normal={}", novel, normal);
    }

    #[test]
    fn markov_pid_states_independent() {
        let mut m = MarkovChain::new();
        m.observe(1, 0); m.observe(1, 0);
        m.observe(2, 4); m.observe(2, 4);
        let s1 = m.observe(1, 0);
        let s2 = m.observe(2, 4);
        let s3 = m.observe(3, 5); // PID 3, first observation
        // All values bounded
        assert!(s1 >= 0 && s1 <= 20 << 16);
        assert!(s2 >= 0 && s2 <= 20 << 16);
        assert!(s3 >= 0 && s3 <= 20 << 16);
    }

    #[test]
    fn markov_normalize_bounds() {
        assert_eq!(normalize_surprise(0), 0);
        assert_eq!(normalize_surprise(8 << 16), 1 << 16);
        assert_eq!(normalize_surprise(20 << 16), 1 << 16); // clamp
        let mid = normalize_surprise(4 << 16);
        assert!(mid >= (1 << 15) - 1000 && mid <= (1 << 15) + 1000, "mid={}", mid);
    }

    #[test]
    fn markov_clear_pid_removes_state() {
        let mut m = MarkovChain::new();
        m.observe(99, 3);
        m.observe(99, 3);
        m.clear_pid(99);
        let active = m.pid_states.iter().any(|s| s.active && s.pid == 99);
        assert!(!active, "PID 99 should have been cleared");
    }

    #[test]
    fn markov_neg_log2_ratio_monotone() {
        // The smaller n/d is, the higher the surprise
        let s_half = neg_log2_ratio(1, 2);   // P=0.5 → 1 bit
        let s_ninth = neg_log2_ratio(1, 9);  // P≈0.11 → ≈3 bits
        assert!(s_ninth > s_half, "ninth={} half={}", s_ninth, s_half);
    }
}
