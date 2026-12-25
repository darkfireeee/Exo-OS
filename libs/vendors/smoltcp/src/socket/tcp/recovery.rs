//! What is lost, and what has to be sent again. Added by Exo-OS: see `EXO-OS.md`.
//!
//! The remote says which pieces it has received beyond its acknowledgement (RFC 2018). Everything between them is
//! taken for lost after three duplicates, and sent again once, as the congestion window allows, without waiting for a
//! round trip for each loss (RFC 6675). Without these pieces, one loss is repaired per round trip (RFC 6582).
//!
//! All the places are distances from the first byte that is not acknowledged. The remote may write anything in its
//! packets: nothing here can overflow, and wrong pieces only slow its own connection.

use crate::time::{Duration, Instant};

/// More pieces than this are forgotten: what they hold is sent again for nothing. A router that is full loses one packet
/// in two, for as long as the window.
const PIECES: usize = 256;
const DUPLICATES: u8 = 3;

/// From the first byte to the one after the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Piece {
    start: usize,
    end: usize,
}

#[derive(Debug)]
pub(super) struct Recovery {
    /// Received by the remote, in order, and apart from each other.
    pieces: [Piece; PIECES],
    len: usize,
    /// Losses are being repaired, until everything before this place is acknowledged.
    until: Option<usize>,
    /// What is lost before this place has been sent again.
    next: usize,
    /// The bytes after this place left after all those that were sent again. Once one of them has come, what is still
    /// missing before `next` is lost for the second time.
    newer: usize,
    /// The remote says what it receives.
    has_sack: bool,
    /// From then on, what it does not have before `until` is lost: all of it left a round trip ago.
    known_at: Instant,
    is_all_known: bool,
    /// The next segment goes whatever the congestion window says.
    is_forced: bool,
    /// After a timeout, everything goes again, and the duplicates that follow say nothing before this place.
    quiet_until: usize,
}

impl Recovery {
    pub const fn new() -> Self {
        let pieces = [Piece { start: 0, end: 0 }; PIECES];
        Self {
            pieces,
            len: 0,
            until: None,
            next: 0,
            newer: usize::MAX,
            has_sack: false,
            known_at: Instant::ZERO,
            is_all_known: false,
            is_forced: false,
            quiet_until: 0,
        }
    }

    fn pieces(&self) -> &[Piece] {
        &self.pieces[..self.len]
    }

    pub fn is_active(&self) -> bool {
        self.until.is_some()
    }

    /// Whether the remote says what it has received.
    pub fn is_told(&self) -> bool {
        self.len != 0
    }

    /// The remote has these pieces, as sequence numbers, beyond `acknowledged`. `sent` bytes are on their way. Says
    /// whether some of it is new.
    pub fn hear(&mut self, acknowledged: u32, blocks: &[Option<(u32, u32)>], sent: usize) -> bool {
        let most = sent.max(self.quiet_until);
        let mut is_new = false;
        for &(left, right) in blocks.iter().flatten() {
            let [start, end] = [left, right].map(|number| number.wrapping_sub(acknowledged) as usize);
            // One that is before what is acknowledged is very far after it.
            if start < end && end <= most {
                is_new |= self.add(Piece { start, end });
                if self.is_active() && end > self.newer {
                    (self.next, self.newer, self.is_forced) = (0, usize::MAX, true);
                }
            }
        }
        is_new
    }

    fn add(&mut self, new: Piece) -> bool {
        let first = self.pieces().partition_point(|piece| piece.end < new.start);
        let after = self.pieces().partition_point(|piece| piece.start <= new.end);
        if first == after {
            if self.len == PIECES {
                return false;
            }
            self.pieces.copy_within(first..self.len, first + 1);
            self.pieces[first] = new;
            self.len += 1;
            return true;
        }
        let (start, end) = (self.pieces[first].start.min(new.start), self.pieces[after - 1].end.max(new.end));
        let is_new = after - first > 1 || self.pieces[first] != Piece { start, end };
        self.pieces[first] = Piece { start, end };
        self.pieces.copy_within(after..self.len, first + 1);
        self.len -= after - first - 1;
        is_new
    }

    /// `count` more bytes are acknowledged. `true`: this repairs the last loss.
    pub fn acknowledge(&mut self, count: usize, now: Instant) -> bool {
        if count == 0 {
            return false;
        }
        let kept = self.pieces().partition_point(|piece| piece.end <= count);
        self.pieces.copy_within(kept..self.len, 0);
        self.len -= kept;
        for piece in &mut self.pieces[..self.len] {
            *piece = Piece { start: piece.start.saturating_sub(count), end: piece.end - count };
        }
        self.next = self.next.saturating_sub(count);
        if self.newer != usize::MAX {
            self.newer = self.newer.saturating_sub(count);
        }
        self.quiet_until = self.quiet_until.saturating_sub(count);
        let Some(until) = self.until else { return false };
        self.until = until.checked_sub(count).filter(|&left| left != 0);
        self.is_all_known = self.has_sack && self.is_active() && now >= self.known_at;
        if !self.has_sack {
            // The next loss starts here.
            self.next = 0;
        }
        self.is_forced = self.is_active() && self.next == 0;
        !self.is_active()
    }

    /// Whether enough duplicates have come, or enough bytes after a hole, to say that it is a loss. When the remote
    /// says what it receives, only the duplicates that say something new count: a packet that comes twice makes one
    /// too.
    pub fn is_needed(&self, duplicates: u8, mss: usize) -> bool {
        let received: usize = self.pieces().iter().map(|piece| piece.end - piece.start).sum();
        !self.is_active() && self.quiet_until == 0 && (duplicates >= DUPLICATES || received > usize::from(DUPLICATES - 1) * mss)
    }

    /// Repairs what is lost among the `sent` bytes on their way.
    pub fn start(&mut self, sent: usize, has_sack: bool, now: Instant, round_trip: Duration) {
        (self.until, self.next, self.is_forced) = (Some(sent), 0, sent != 0);
        (self.has_sack, self.is_all_known, self.newer) = (has_sack, false, usize::MAX);
        self.known_at = now + round_trip + round_trip / 4;
    }

    /// The place before which what the remote does not have is lost.
    fn known_until(&self) -> usize {
        let told = self.pieces().last().map_or(0, |piece| piece.end);
        told.max(self.until.filter(|_| self.is_all_known).unwrap_or(0))
    }

    /// Nothing has come for too long. The remote may have thrown away what it had received: everything goes again.
    pub fn time_out(&mut self, sent: usize) {
        *self = Self { quiet_until: self.quiet_until.max(sent), ..Self::new() };
    }

    /// Among the `sent` bytes, those that are no longer on their way.
    pub fn absent(&self, sent: usize) -> usize {
        let mut absent = 0;
        let mut at = if self.is_active() { self.next } else { usize::MAX };
        for piece in self.pieces() {
            absent += piece.start.saturating_sub(at) + (piece.end.min(sent) - piece.start.min(sent));
            at = at.max(piece.end);
        }
        (absent + self.known_until().min(sent).saturating_sub(at)).min(sent)
    }

    /// Place and size of the next piece to send again, and whether the congestion window has a say.
    pub fn next_loss(&self, mss: usize) -> Option<(usize, usize, bool)> {
        let until = self.until?;
        let mut start = self.next;
        for piece in self.pieces() {
            if start < piece.start {
                return Some((start, mss.min(piece.start - start), !self.is_forced));
            }
            start = start.max(piece.end);
        }
        // A remote that says nothing more than its acknowledgement: only the first byte is known to be missing.
        let first = if self.next == 0 && !self.has_sack { until.min(mss) } else { 0 };
        let end = self.known_until().max(first);
        (start < end).then(|| (start, mss.min(end - start), !self.is_forced))
    }

    /// What is lost before `end` has been sent again, after `sent` bytes.
    pub fn repeat(&mut self, end: usize, sent: usize) {
        (self.next, self.newer, self.is_forced) = (self.next.max(end), sent, false);
    }

    /// The first byte from `place` on that the remote does not have.
    pub fn skip(&self, place: usize) -> usize {
        self.pieces().iter().find(|piece| (piece.start..piece.end).contains(&place)).map_or(place, |piece| piece.end)
    }

    /// Bytes from `place` on before some that the remote has.
    pub fn room(&self, place: usize) -> usize {
        self.pieces().iter().find(|piece| piece.start > place).map_or(usize::MAX, |piece| piece.start - place)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::vec::Vec;

    const LATER: Instant = Instant::from_millis_const(200);

    fn blocks(recovery: &Recovery) -> Vec<(usize, usize)> {
        recovery.pieces().iter().map(|piece| (piece.start, piece.end)).collect()
    }

    /// Against an array of bytes, with random pieces, acknowledgements and timeouts.
    #[test]
    fn as_an_array_of_bytes() {
        const SENT: usize = 300;
        let mut seed = 7u32;
        let mut below = |end: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as usize % end
        };
        let (mut recovery, mut model) = (Recovery::new(), [false; SENT]);
        let mut acknowledged = u32::MAX - 5000;
        for _ in 0..50_000 {
            match below(12) {
                0 => {
                    // As a real one: up to a hole.
                    let mut count = below(40);
                    while count < SENT && model[count] {
                        count += 1;
                    }
                    model.copy_within(count.., 0);
                    model[SENT - count..].fill(false);
                    recovery.acknowledge(count, LATER);
                    acknowledged = acknowledged.wrapping_add(count as u32);
                }
                1 if below(20) == 0 => {
                    recovery.time_out(SENT);
                    model.fill(false);
                    // `quiet_until` lets pieces be heard up to there only.
                    recovery.quiet_until = 0;
                }
                _ => {
                    let start = below(SENT - 1);
                    let end = start + 1 + below((SENT - start - 1).clamp(1, 20));
                    let is_new = model[start..end].iter().any(|has_it| !has_it);
                    let number = |place: usize| acknowledged.wrapping_add(place as u32);
                    let had = recovery.len;
                    let heard = recovery.hear(acknowledged, &[Some((number(start), number(end)))], SENT);
                    if heard || !is_new || had < PIECES {
                        assert_eq!(heard, is_new);
                        model[start..end].fill(true);
                    }
                }
            }
            let mut expected = Vec::new();
            let mut at = 0;
            while at < SENT {
                let end = (at..SENT).find(|&i| model[i] != model[at]).unwrap_or(SENT);
                if model[at] {
                    expected.push((at, end));
                }
                at = end;
            }
            assert_eq!(blocks(&recovery), expected);
            assert_eq!(recovery.absent(SENT), model.iter().filter(|&&has_it| has_it).count());
            for place in 0..SENT {
                assert_eq!(recovery.skip(place), (place..SENT).find(|&i| !model[i]).unwrap_or(SENT));
            }
        }
    }

    /// Whatever the remote writes.
    #[test]
    fn pieces_that_make_no_sense() {
        let mut recovery = Recovery::new();
        for block in [(0, 0), (100, 50), (0, 1001), (1000, 1001), (u32::MAX, 10), (u32::MAX - 100, u32::MAX), (5, u32::MAX)] {
            assert!(!recovery.hear(0, &[Some(block)], 1000), "{block:?}");
        }
        assert_eq!((recovery.len, recovery.absent(1000)), (0, 0));
        // Everything, the first byte included, and more pieces than there is room for.
        assert!(recovery.hear(0, &[Some((0, 1000))], 1000));
        recovery.start(1000, true, Instant::ZERO, Duration::from_millis(100));
        assert_eq!((recovery.next_loss(100), recovery.absent(1000)), (None, 1000));
        recovery = Recovery::new();
        assert_eq!((0..1000).filter(|i| recovery.hear(0, &[Some((i * 4 + 1, i * 4 + 2))], 10_000)).count(), PIECES);
    }

    #[test]
    fn each_hole_is_sent_once() {
        let mut recovery = Recovery::new();
        assert!(!recovery.is_needed(2, 100) && recovery.is_needed(3, 100));
        assert!(recovery.hear(0, &[Some((300, 500)), Some((700, 800))], 1000));
        assert!(recovery.is_needed(1, 100));
        recovery.start(1000, true, Instant::ZERO, Duration::from_millis(100));
        assert!(recovery.is_active() && !recovery.is_needed(9, 100));
        // Neither what is received, nor the two holes.
        assert_eq!(recovery.absent(1000), 800);
        let mut sent = Vec::new();
        while let Some((start, size, may_wait)) = recovery.next_loss(150) {
            assert_eq!(may_wait, !sent.is_empty());
            sent.push((start, size));
            recovery.repeat(start + size, 1000);
        }
        assert_eq!(sent, [(0, 150), (150, 150), (500, 150), (650, 50)]);
        assert_eq!(recovery.absent(1000), 300);
        // The first hole is repaired. What is after the second one had left before, and has not come: it is lost.
        assert!(!recovery.acknowledge(500, LATER));
        assert_eq!((recovery.next_loss(150), recovery.absent(500)), (Some((300, 150, true)), 300));
        assert!(recovery.hear(0, &[Some((400, 450))], 500));
        assert_eq!((recovery.next_loss(150), recovery.absent(500)), (Some((300, 100, true)), 300));
        recovery.repeat(400, 500);
        assert_eq!((recovery.next_loss(150), recovery.absent(500)), (Some((450, 50, true)), 200));
        // Bytes sent since then are not lost.
        assert_eq!(recovery.absent(900), 200);
        recovery.repeat(500, 900);
        assert_eq!((recovery.next_loss(150), recovery.absent(900)), (None, 150));
        assert!(recovery.acknowledge(500, LATER));
        assert!(!recovery.is_active() && !recovery.is_told());
    }

    /// The second time, a byte that left later says so.
    #[test]
    fn a_piece_that_is_lost_twice() {
        let mut recovery = Recovery::new();
        assert!(recovery.hear(0, &[Some((100, 400)), Some((500, 600))], 1000));
        recovery.start(1000, true, Instant::ZERO, Duration::from_millis(100));
        recovery.repeat(100, 1000);
        recovery.repeat(500, 1000);
        // These left before.
        assert!(recovery.hear(0, &[Some((600, 1000))], 1200));
        assert_eq!((recovery.next_loss(100), recovery.absent(1200)), (None, 800));
        assert!(recovery.hear(0, &[Some((400, 500)), Some((1100, 1200))], 1200));
        assert_eq!((recovery.next_loss(100), recovery.absent(1200)), (Some((0, 100, false)), 1200));
        recovery.repeat(100, 1200);
        assert_eq!(recovery.next_loss(100), Some((1000, 100, true)));
    }

    /// What has just left may still come: a loss that was not one is not followed by everything else.
    #[test]
    fn not_all_is_lost_before_a_round_trip() {
        let mut recovery = Recovery::new();
        assert!(recovery.hear(0, &[Some((100, 400))], 1000));
        recovery.start(1000, true, Instant::ZERO, Duration::from_millis(100));
        recovery.repeat(100, 1000);
        assert!(!recovery.acknowledge(500, Instant::from_millis(10)));
        assert_eq!((recovery.next_loss(100), recovery.absent(500)), (None, 0));
        assert!(!recovery.acknowledge(100, LATER));
        assert_eq!((recovery.next_loss(100), recovery.absent(400)), (Some((0, 100, false)), 400));
    }

    /// A remote that only acknowledges.
    #[test]
    fn one_loss_for_each_round_trip() {
        let mut recovery = Recovery::new();
        recovery.start(1000, false, Instant::ZERO, Duration::from_millis(100));
        assert_eq!(recovery.next_loss(100), Some((0, 100, false)));
        recovery.repeat(100, 1000);
        assert_eq!((recovery.next_loss(100), recovery.absent(1000)), (None, 0));
        assert!(!recovery.acknowledge(400, LATER));
        assert_eq!(recovery.next_loss(100), Some((0, 100, false)));
        recovery.repeat(100, 1000);
        assert!(recovery.acknowledge(600, LATER));
    }

    #[test]
    fn after_a_timeout_duplicates_say_nothing() {
        let mut recovery = Recovery::new();
        assert!(recovery.hear(0, &[Some((300, 900))], 1000));
        recovery.start(1000, true, Instant::ZERO, Duration::from_millis(100));
        recovery.time_out(1000);
        assert!(!recovery.is_active() && !recovery.is_told() && !recovery.is_needed(9, 100));
        // What the remote still has is not sent again.
        assert!(recovery.hear(0, &[Some((300, 900))], 100));
        assert_eq!((recovery.skip(100), recovery.room(100), recovery.skip(300), recovery.room(900)), (100, 200, 900, usize::MAX));
        assert_eq!(recovery.absent(1000), 600);
        assert!(!recovery.acknowledge(999, LATER) && !recovery.is_needed(9, 100));
        recovery.acknowledge(1, LATER);
        assert!(recovery.is_needed(3, 100));
    }
}
