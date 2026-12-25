//! From the answers of several servers to one correction of the clock.

use crate::packet::Reply;

const NS: u64 = 1_000_000_000;
/// From 1900, where NTP starts, to 1970.
const NTP_TO_UNIX: u64 = 2_208_988_800;

/// The clocks of this machine around one question, in nanoseconds.
#[derive(Clone, Copy, Debug)]
pub struct Exchange {
    /// Date of this machine when the question left.
    pub sent: u64,
    /// Time until the answer came, from a clock that nobody sets.
    pub elapsed: u64,
}

/// What one server says of this machine: its clock is late by `offset`, plus or minus `error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub offset: i64,
    pub error: u64,
}

/// Date of a time of NTP, whose seconds start again from 0 every 136 years: the first one that is not
/// before `not_before`, a date that is known to be past.
fn to_unix(time: u64, not_before: u64) -> u64 {
    const ERA: u64 = 1 << 32;
    let mut seconds = (time >> 32) + ERA - NTP_TO_UNIX % ERA;
    seconds %= ERA;
    while seconds < not_before / NS {
        seconds += ERA;
    }
    seconds * NS + (((time & 0xFFFF_FFFF) * NS) >> 32)
}

impl Sample {
    /// `not_before`: date that is known to be past, such as the one of this software.
    pub fn new(exchange: Exchange, reply: &Reply, not_before: u64) -> Option<Self> {
        let (received, sent) = (to_unix(reply.received, not_before), to_unix(reply.sent, not_before));
        let inside = sent.checked_sub(received)?;
        // The time spent on the way, in both directions.
        let way = exchange.elapsed.checked_sub(inside)?;
        let middle = i128::from(received) - i128::from(exchange.sent) - i128::from(way / 2);
        Some(Self { offset: i64::try_from(middle).ok()?, error: way / 2 + reply.root_error_ns })
    }

    fn ends(self) -> (i64, i64) {
        let error = i64::try_from(self.error).unwrap_or(i64::MAX);
        (self.offset.saturating_sub(error), self.offset.saturating_add(error))
    }
}

/// The correction that most of `servers` agree on: the middle of what they all allow. `None` if no more
/// than half of them agree. Those that do not answer count: who can silence the others must not be
/// able to impose the one that is left.
pub fn agree(samples: &[Sample], servers: usize) -> Option<Sample> {
    let best = samples
        .iter()
        .map(|sample| {
            let low = sample.ends().0;
            // The part common to all those that allow `low`.
            let high = samples.iter().map(|s| s.ends()).filter(|&(l, h)| l <= low && low <= h).map(|(_, h)| h);
            (high.clone().count(), low, high.min().unwrap_or(low))
        })
        // Of two groups of the same size, the most precise.
        .max_by_key(|&(count, low, high)| (count, i128::from(low) - i128::from(high)))?;
    let (count, low, high) = best;
    let half = (i128::from(high) - i128::from(low)) / 2;
    (count * 2 > servers.max(samples.len())).then_some(Sample { offset: (i128::from(low) + half) as i64, error: half as u64 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// 24 December 2026.
    const NOW: u64 = 1_798_070_400 * NS;
    const MS: u64 = 1_000_000;

    fn ntp(unix_ns: u64) -> u64 {
        ((unix_ns / NS + NTP_TO_UNIX) % (1 << 32)) << 32 | (((unix_ns % NS) << 32) / NS)
    }

    fn reply(received: u64, sent: u64) -> Reply {
        Reply { received: ntp(received), sent: ntp(sent), root_error_ns: MS, cookies: Vec::new() }
    }

    fn close(a: i64, b: i64) -> bool {
        a.abs_diff(b) < 10
    }

    #[test]
    fn the_difference_is_measured_in_both_directions_of_time() {
        // This machine is one hour late; 10 ms on the way, twice, and 5 ms in the server.
        let real = NOW + 3600 * NS;
        let sample = Sample::new(Exchange { sent: NOW, elapsed: 25 * MS }, &reply(real + 10 * MS, real + 15 * MS), NOW / 2).unwrap();
        assert!(close(sample.offset, 3600 * NS as i64), "{sample:?}");
        assert_eq!(sample.error / MS, 11);
        // One hour ahead.
        let sample = Sample::new(Exchange { sent: real, elapsed: 25 * MS }, &reply(NOW + 10 * MS, NOW + 15 * MS), NOW / 2).unwrap();
        assert!(close(sample.offset, -3600 * NS as i64), "{sample:?}");
    }

    #[test]
    fn a_clock_that_has_forgotten_everything_is_repaired() {
        for wrong in [0, 946_684_800 * NS, NOW + 50 * 365 * 86_400 * NS] {
            let sample = Sample::new(Exchange { sent: wrong, elapsed: MS }, &reply(NOW, NOW), 1_780_000_000 * NS).unwrap();
            assert!((wrong as i64 + sample.offset).abs_diff(NOW as i64) <= MS, "{wrong}");
        }
    }

    #[test]
    fn the_seconds_of_ntp_start_again_in_2036() {
        for date in [2_085_978_495, 2_085_978_496, 2_085_978_497, 4_000_000_000u64] {
            assert_eq!(to_unix(ntp(date * NS), NOW), date * NS);
        }
    }

    #[test]
    fn a_server_that_answers_before_the_question_is_refused() {
        // More time inside the server than between the question and the answer.
        assert_eq!(Sample::new(Exchange { sent: NOW, elapsed: MS }, &reply(NOW, NOW + 2 * MS), 0), None);
        assert_eq!(Sample::new(Exchange { sent: NOW, elapsed: MS }, &reply(NOW + 2 * MS, NOW), 0), None);
    }

    #[test]
    fn one_wrong_server_does_not_set_the_clock() {
        let s = |offset: i64, error: u64| Sample { offset, error };
        let agree = |samples: &[Sample]| super::agree(samples, samples.len());
        assert_eq!(agree(&[]), None);
        assert_eq!(agree(&[s(100, 10)]), Some(s(100, 10)));
        assert_eq!(agree(&[s(100, 10), s(105, 10)]).unwrap().offset, 102);
        assert_eq!(agree(&[s(100, 10), s(900, 10)]), None, "nobody can say which one is right");
        assert_eq!(agree(&[s(100, 10), s(105, 10), s(-90_000, 10)]).unwrap().offset, 102);
        assert_eq!(agree(&[s(0, 5), s(100, 5), s(200, 5)]), None);
        // The others have been silenced.
        assert_eq!(super::agree(&[s(900, 10)], 3), None);
        assert_eq!(super::agree(&[s(900, 10)], 2), None);
        assert_eq!(super::agree(&[s(100, 10), s(105, 10)], 3).unwrap().offset, 102);
        // A server that claims to know nothing agrees with everybody, and changes nothing.
        assert_eq!(agree(&[s(100, 10), s(105, 10), s(0, u64::MAX)]).unwrap().offset, 102);
        // No overflow at the ends.
        let _ = agree(&[s(i64::MIN, u64::MAX), s(i64::MAX, u64::MAX)]);
    }
}
