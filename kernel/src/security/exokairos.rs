//! # security/exokairos.rs — ExoKairos: no token lasts
//!
//! A token that the kernel gives to a service ends by itself, the sooner the more it allows. Its last moment is kept with
//! it in the kernel (`capability/service_tokens.rs`), and is never told: a token that ends is asked for again.

use crate::arch::constants::KAIROS_WINDOW_NS;
use crate::security::capability::rights::Rights;

const SECOND_NS: u64 = 1_000_000_000;

/// How long a token lasts that gives these rights: the time of the one that is given for the shortest time.
fn lasts_ns(rights: Rights) -> u64 {
    match rights {
        _ if rights.contains(Rights::EXEC) || rights.contains(Rights::IPC_SEND) => KAIROS_WINDOW_NS,
        _ if rights.contains(Rights::WRITE) => 30 * SECOND_NS,
        _ if rights.contains(Rights::IPC_CONNECT) || rights.contains(Rights::IPC_RECV) => 60 * SECOND_NS,
        _ => 300 * SECOND_NS,
    }
}

/// The last moment of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline(u64);

impl Deadline {
    /// For what the kernel holds itself, or takes back itself.
    pub const NEVER: Self = Self(u64::MAX);

    /// Of a token made now. `None` if there is no clock yet: it must not be given.
    pub fn of(rights: Rights) -> Option<Self> {
        let now = now_ns();
        (now != 0).then(|| Self(now.saturating_add(lasts_ns(rights))))
    }

    pub fn is_past(self) -> bool {
        self != Self::NEVER && now_ns() >= self.0
    }
}

#[cfg(not(test))]
fn now_ns() -> u64 {
    crate::scheduler::timer::clock::monotonic_ns()
}

#[cfg(test)]
static TEST_CLOCK_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
pub fn set_test_clock_ns(now_ns: u64) {
    TEST_CLOCK_NS.store(now_ns, core::sync::atomic::Ordering::Release);
}

#[cfg(test)]
fn now_ns() -> u64 {
    TEST_CLOCK_NS.load(core::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A right that is added never makes a token last longer.
    #[test]
    fn the_more_it_allows_the_sooner_it_ends() {
        let all = [Rights::READ, Rights::WRITE, Rights::EXEC, Rights::IPC_SEND, Rights::IPC_RECV, Rights::IPC_CONNECT];
        for first in all {
            for second in all {
                assert!(lasts_ns(first | second) <= lasts_ns(first).min(lasts_ns(second)), "{first:?} {second:?}");
            }
        }
        assert_eq!((lasts_ns(Rights::IPC_SEND), lasts_ns(Rights::READ)), (SECOND_NS, 300 * SECOND_NS));
    }
}
