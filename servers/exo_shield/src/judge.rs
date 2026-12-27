//! What each program has tried lately, and what is done about it.
//!
//! The kernel refuses: nothing here protects a file or a message. But a refusal is only told to the program that gets it.
//! This remembers who insists, confines a program that looks for a hole, and keeps a list that people can read. The rules are
//! few, and an alert says which one was broken: somebody who did nothing wrong must be able to see it, and to be released.
//!
//! No clock and no call to the kernel in here: `main.rs` gives the time, and carries out the verdicts.

use crate::conduct::{Seen, COUNTERS};

/// What the kernel tells (`kernel/src/security/shield_feed.rs`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub pid: u32,
    pub kind: u8,
    pub severity: u8,
    pub _pad: [u8; 2],
    pub opcode: u32,
    pub _pad2: u32,
    pub arg0: u64,
    pub arg1: u64,
    pub seq: u64,
}

const _: () = assert!(size_of::<Event>() == 40);

pub mod kind {
    pub const PROCESS: u8 = 0;
    pub const SYSCALL: u8 = 1;
    pub const MEMORY: u8 = 2;
    pub const NETWORK: u8 = 3;
    pub const IPC: u8 = 4;
    pub const CAPABILITY: u8 = 5;
    pub const GONE: u8 = 6;
    pub const FILESYSTEM: u8 = 7;
}

/// `opcode` of `kind::MEMORY` for a program that dies of a bad address. `arg1`: who started it.
pub const CRASH: u32 = 0xDE;
/// Three crashes in a row are a bug. Ten children of the same program in a minute are somebody who guesses addresses: each
/// child of a program has the memory of its parent, so each crash tells which place is wrong.
const CRASHES: u32 = 10;
const CRASH_WINDOW_MS: u64 = 60_000;

// `kind::NETWORK`: nobody answers to a connection. `arg0`: a number made from the address and the port, `arg1`: who started
// the program.

/// This many different doors (an address and a port) in ten seconds are a search.
const DOORS: u32 = 24;
/// Twice as many for the one whose children do it: when a single one is enough to be found, its parent has done nothing.
const DOORS_OF_CHILDREN: u32 = 48;
const DOOR_WINDOW_MS: u64 = 10_000;

/// Points of one refusal, by severity. A program that is wrong about its rights gets a few: it would have to try dozens of
/// times in a few seconds to look like one that searches for a hole.
const POINTS: [u32; 4] = [0, 1, 10, 30];
const CONFINE_AT: u32 = 30;
const STOP_AT: u32 = 50;
/// A point is forgotten each second: a mistake a day never adds up to an attack.
const POINT_LASTS_MS: u64 = 1000;

/// What a program has done, in the order of the texts that the shell shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Why {
    SystemFile = 1,
    PrivateFile = 2,
    NotSigned = 3,
    ForbiddenCall = 4,
    ForbiddenMessage = 5,
    CodeInData = 6,
    TokenOfAnother = 7,
    Crash = 8,
    GuessesAddresses = 9,
    SearchesDoors = 10,
    ShellForTheNetwork = 11,
    // What it does with the rights that it has: `conduct.rs`.
    TakesHostages = 12,
    SendsFilesAway = 13,
    Destroys = 15,
    /// What the model has learned from real commands. `Alert::rule`: what weighs the most.
    LooksLikeAnAttack = 16,
    /// It was changing files when the machine stopped, and nobody had judged it.
    WasCut = 17,
    /// A file, and not a program: `rules.rs`. The line has the name of the file, and the number of the rule.
    DangerousFile = 14,
}

impl Why {
    fn of(event: &Event) -> Option<Self> {
        Some(match (event.kind, event.opcode) {
            (kind::FILESYSTEM, 1) => Self::SystemFile,
            (kind::FILESYSTEM, 3) => Self::NotSigned,
            (kind::FILESYSTEM, _) => Self::PrivateFile,
            (kind::SYSCALL, _) => Self::ForbiddenCall,
            (kind::IPC, _) => Self::ForbiddenMessage,
            (kind::CAPABILITY, _) => Self::TokenOfAnother,
            (kind::MEMORY, CRASH) => Self::Crash,
            (kind::MEMORY, _) => Self::CodeInData,
            (kind::NETWORK, _) => Self::SearchesDoors,
            (kind::PROCESS, _) => Self::ShellForTheNetwork,
            _ => return None,
        })
    }
}

/// What can be done to a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Program,
    /// `init` starts it again: it is stopped rather than confined. A server without rights is a server that is missing.
    Server,
    /// What the person at the console works with, and what everything needs: only an alert.
    Kept,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Verdict {
    #[default]
    Nothing = 0,
    /// It is on the list.
    Told = 1,
    /// It goes on without any right.
    Confine = 2,
    Stop = 3,
    /// It is held where it is, with all that it has started. Nothing is lost, and a person decides.
    Pause = 4,
}

#[derive(Clone, Copy)]
struct Record {
    pid: u32,
    points: u32,
    since: u64,
    is_confined: bool,
    /// It waits for a person.
    is_paused: bool,
    /// One bit for each place that did not answer.
    doors: u64,
    doors_since: u64,
    /// Children that have crashed.
    crashes: u32,
    crashes_since: u64,
}

impl Record {
    const NONE: Self =
        Self { pid: 0, points: 0, since: 0, is_confined: false, is_paused: false, doors: 0, doors_since: 0, crashes: 0, crashes_since: 0 };

    /// What is left of the points by now.
    fn points_at(&self, now: u64) -> u32 {
        let forgotten = now.saturating_sub(self.since) / POINT_LASTS_MS;
        self.points.saturating_sub(forgotten.min(u32::MAX.into()) as u32)
    }

    fn add(&mut self, points: u32, now: u64) -> u32 {
        // What is left of the second that has begun is given back: nobody gets a new second by insisting.
        let started = now - now.saturating_sub(self.since) % POINT_LASTS_MS;
        let left = self.points_at(now);
        *self = Self { points: left.saturating_add(points), since: if left == 0 { now } else { started }, ..*self };
        self.points
    }
}

pub const NAME: usize = 24;

// `Alert::is_over`.
pub const WAITS: u8 = 0;
/// On its own, or somebody has killed it.
pub const HAS_ENDED: u8 = 1;
/// A person has let it go on.
pub const GOES_ON: u8 = 2;
/// A person has ended it, and has the files back.
pub const WAS_ENDED: u8 = 3;

/// One line of the list.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alert {
    pub pid: u32,
    pub times: u32,
    /// The last time.
    pub at_ms: u64,
    pub why: u8,
    pub verdict: u8,
    /// `WAITS`, and what follows.
    pub is_over: u8,
    pub _pad: u8,
    /// The rule that a dangerous file is right for, or what weighs the most for the model.
    pub rule: u32,
    pub name: [u8; NAME],
}

const _: () = assert!(size_of::<Alert>() == 48);

impl Alert {
    pub const NONE: Self = Self { pid: 0, times: 0, at_ms: 0, why: 0, verdict: 0, is_over: 0, _pad: 0, rule: 0, name: [0; NAME] };
}

const RECORDS: usize = 128;
const ALERTS: usize = 64;
/// Commands whose work people can look at.
pub const STORIES: usize = 64;

/// What one command has done, whether anything is wrong with it or not.
#[derive(Clone, Copy)]
pub struct Story {
    pub seen: Seen,
    pub at_ms: u64,
    pub name: [u8; NAME],
    /// A person has decided: it is not held again.
    is_decided: bool,
}

impl Story {
    const NONE: Self = Self { seen: Seen { pid: 0, folders: 0, age_ms: 0, damage: 0, counts: [0; COUNTERS] }, at_ms: 0, name: [0; NAME], is_decided: false };
}

pub struct Judge {
    records: [Record; RECORDS],
    alerts: [Alert; ALERTS],
    stories: [Story; STORIES],
    /// Events heard since the start.
    pub heard: u64,
}

impl Default for Judge {
    fn default() -> Self {
        Self::new()
    }
}

impl Judge {
    pub const fn new() -> Self {
        Self { records: [Record::NONE; RECORDS], alerts: [Alert::NONE; ALERTS], stories: [Story::NONE; STORIES], heard: 0 }
    }

    fn record(&mut self, pid: u32, now: u64) -> &mut Record {
        let known = self.records.iter().position(|record| record.pid == pid);
        // Otherwise the place of the one that there is the least to say about. One that is confined keeps its place.
        let weight = |record: &Record| match record.pid {
            0 => 0,
            _ => 1 + u64::from(record.points_at(now)) + u64::from(record.doors.count_ones() + record.crashes) + (u64::from(record.is_confined || record.is_paused) << 32),
        };
        let place = known.unwrap_or_else(|| {
            let lightest = (0..RECORDS).min_by_key(|&i| weight(&self.records[i])).unwrap_or(0);
            self.records[lightest] = Record { pid, since: now, doors_since: now, crashes_since: now, ..Record::NONE };
            lightest
        });
        &mut self.records[place]
    }

    /// One more thing that the kernel has told. The caller does what the answer says to the process of `event`.
    ///
    /// `name` is only asked for the first line about a process.
    pub fn hear(&mut self, event: &Event, now: u64, role: Role, name: impl FnOnce() -> [u8; NAME]) -> Verdict {
        self.heard += 1;
        if event.kind == kind::GONE {
            self.forget(event.pid);
            return Verdict::Nothing;
        }
        let Some(why) = Why::of(event).filter(|_| event.pid != 0) else { return Verdict::Nothing };
        match why {
            // It is dying: `child_crashed` judges who started it.
            Why::Crash => {
                self.tell(event.pid, why, Verdict::Told, now, name);
                Verdict::Told
            }
            Why::SearchesDoors => self.door(event.pid, event.arg0, DOORS, now, role, name),
            _ => self.judge(event.pid, why, POINTS[usize::from(event.severity).min(3)], now, role, name),
        }
    }

    fn judge(&mut self, pid: u32, why: Why, points: u32, now: u64, role: Role, name: impl FnOnce() -> [u8; NAME]) -> Verdict {
        if points == 0 {
            return Verdict::Nothing;
        }
        let record = self.record(pid, now);
        // Without any right, everything is refused: only what is grave still counts.
        if record.is_confined && points < CONFINE_AT {
            return Verdict::Nothing;
        }
        let verdict = match (record.add(points, now), role) {
            (_, Role::Kept) => Verdict::Told,
            (STOP_AT.., _) => Verdict::Stop,
            (CONFINE_AT.., Role::Program) if !record.is_confined => Verdict::Confine,
            _ => Verdict::Told,
        };
        record.is_confined |= verdict == Verdict::Confine;
        self.tell(pid, why, verdict, now, name);
        verdict
    }

    /// A child of `parent` gets no answer at the place `door`.
    pub fn door_of_child(&mut self, parent: u32, door: u64, now: u64, role: Role, name: impl FnOnce() -> [u8; NAME]) -> Verdict {
        self.door(parent, door, DOORS_OF_CHILDREN, now, role, name)
    }

    fn door(&mut self, pid: u32, door: u64, most: u32, now: u64, role: Role, name: impl FnOnce() -> [u8; NAME]) -> Verdict {
        let place = door.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let record = self.record(pid, now);
        if now.saturating_sub(record.doors_since) > DOOR_WINDOW_MS {
            (record.doors, record.doors_since) = (0, now);
        }
        record.doors |= 1 << (place >> 58);
        if record.doors.count_ones() < most {
            return Verdict::Nothing;
        }
        (record.doors, record.doors_since) = (0, now);
        self.judge(pid, Why::SearchesDoors, CONFINE_AT, now, role, name)
    }

    /// What a command does with its rights: see `conduct.rs`. It is paused once: whoever lets it go on knows what it does.
    /// `accepts`: whether a person has accepted this for ever, of this program. The answer is then `Told`, and all the rest is
    /// still looked at.
    pub fn watch(&mut self, seen: &Seen, now: u64, name: impl Fn() -> [u8; NAME], accepts: impl Fn(Why) -> bool) -> Verdict {
        let is_decided = self.note_story(seen, now, &name);
        let Some(first) = seen.attack().filter(|_| seen.pid > 1 && !is_decided) else { return Verdict::Nothing };
        let Some(why) = seen.attack_but(accepts) else {
            self.tell(seen.pid, first, Verdict::Told, now, name);
            return Verdict::Told;
        };
        let record = self.record(seen.pid, now);
        if record.is_paused {
            return Verdict::Nothing;
        }
        record.is_paused = true;
        self.tell(seen.pid, why, Verdict::Pause, now, name);
        if why == Why::LooksLikeAnAttack {
            let is_it = |alert: &&mut Alert| alert.pid == seen.pid && alert.why == why as u8 && alert.is_over == WAITS;
            self.alerts.iter_mut().filter(is_it).for_each(|alert| alert.rule = seen.above_all());
        }
        Verdict::Pause
    }

    /// It was held before this server started, or before the machine did. `why`: a `Why`, or 0.
    pub fn is_held_already(&mut self, pid: u32, why: u8, now: u64, name: impl FnOnce() -> [u8; NAME]) {
        let known = [Why::TakesHostages, Why::SendsFilesAway, Why::Destroys, Why::LooksLikeAnAttack];
        let why = known.into_iter().find(|&known| known as u8 == why).unwrap_or(Why::WasCut);
        self.record(pid, now).is_paused = true;
        self.tell(pid, why, Verdict::Pause, now, name);
    }

    fn note_story(&mut self, seen: &Seen, now: u64, name: impl Fn() -> [u8; NAME]) -> bool {
        // The number of a process serves again: the same one that is younger is another one.
        let is_same = |story: &Story| story.seen.pid == seen.pid && story.seen.age_ms <= seen.age_ms;
        let known = self.stories.iter().position(is_same);
        let oldest = || (0..STORIES).min_by_key(|&i| self.stories[i].at_ms).unwrap_or(0);
        let place = known.unwrap_or_else(oldest);
        let before = known.map_or(Story::NONE, |place| self.stories[place]);
        let name = if before.name[0] == 0 { name() } else { before.name };
        self.stories[place] = Story { seen: *seen, at_ms: now, name, ..before };
        before.is_decided
    }

    /// The command number `rank`, the one that has done something last first.
    pub fn story(&self, rank: usize) -> Option<Story> {
        let mut order: [u8; STORIES] = core::array::from_fn(|i| i as u8);
        order.sort_unstable_by_key(|&i| u64::MAX - self.stories[usize::from(i)].at_ms);
        order.get(rank).map(|&i| self.stories[usize::from(i)]).filter(|story| story.seen.pid != 0)
    }

    /// A child of `parent` has died of a bad address.
    pub fn child_crashed(&mut self, parent: u32, now: u64, role: Role, name: impl FnOnce() -> [u8; NAME]) -> Verdict {
        if parent == 0 {
            return Verdict::Nothing;
        }
        let record = self.record(parent, now);
        if now.saturating_sub(record.crashes_since) > CRASH_WINDOW_MS {
            (record.crashes, record.crashes_since) = (0, now);
        }
        record.crashes += 1;
        if record.crashes < CRASHES {
            return Verdict::Nothing;
        }
        (record.crashes, record.crashes_since) = (0, now);
        self.judge(parent, Why::GuessesAddresses, CONFINE_AT, now, role, name)
    }

    fn tell(&mut self, pid: u32, why: Why, verdict: Verdict, now: u64, name: impl FnOnce() -> [u8; NAME]) {
        let same = |alert: &&mut Alert| alert.pid == pid && alert.why == why as u8 && alert.is_over == 0;
        if let Some(alert) = self.alerts.iter_mut().find(same) {
            alert.times = alert.times.saturating_add(1);
            alert.at_ms = now;
            alert.verdict = alert.verdict.max(verdict as u8);
            return;
        }
        // The place of the oldest line, and first among those that nothing followed: a program that makes noise does not
        // hide what was done to another one.
        let place = self.alerts.iter_mut().min_by_key(|alert| (alert.times != 0, alert.verdict > Verdict::Told as u8, alert.at_ms));
        if let Some(alert) = place {
            *alert = Alert { pid, times: 1, at_ms: now, why: why as u8, verdict: verdict as u8, is_over: 0, _pad: 0, rule: 0, name: name() };
        }
    }

    /// A file is right for a rule, and nobody opens it any more. `pid`: who has written it.
    pub fn dangerous_file(&mut self, pid: u32, name: [u8; NAME], rule: u32, now: u64) {
        let place = self.alerts.iter_mut().min_by_key(|alert| (alert.times != 0, alert.verdict > Verdict::Told as u8, alert.at_ms));
        if let Some(alert) = place {
            *alert = Alert { pid, times: 1, at_ms: now, why: Why::DangerousFile as u8, verdict: Verdict::Confine as u8, is_over: 1, _pad: 0, rule, name };
        }
    }

    /// The administrator has opened a dangerous file again.
    pub fn file_is_back(&mut self, name: [u8; NAME]) {
        for alert in self.alerts.iter_mut().filter(|alert| alert.why == Why::DangerousFile as u8 && alert.name == name) {
            alert.is_over = GOES_ON;
        }
    }

    /// The process has ended: its number will be given to another one, that has done nothing.
    pub fn forget(&mut self, pid: u32) {
        for record in self.records.iter_mut().filter(|record| record.pid == pid) {
            *record = Record::NONE;
        }
        for alert in self.alerts.iter_mut().filter(|alert| alert.pid == pid && alert.is_over == WAITS) {
            alert.is_over = HAS_ENDED;
        }
    }

    /// Somebody who may do it lets a program go on. What it was held by, `None` if it was not.
    pub fn release(&mut self, pid: u32) -> Option<Verdict> {
        let record = self.records.iter_mut().find(|record| record.pid == pid && (record.is_confined || record.is_paused))?;
        let held_by = if record.is_paused { Verdict::Pause } else { Verdict::Confine };
        *record = Record::NONE;
        self.decide(pid, held_by, GOES_ON);
        Some(held_by)
    }

    /// Whether a person may end it: it is held, or has ended on its own and its files wait.
    pub fn waits(&self, pid: u32) -> bool {
        self.alerts.iter().any(|alert| alert.pid == pid && alert.verdict == Verdict::Pause as u8 && [WAITS, HAS_ENDED].contains(&alert.is_over))
    }

    /// A person ends a program that is held, or one that has ended on its own: its files wait to be given back.
    pub fn end(&mut self, pid: u32) -> bool {
        self.records.iter_mut().filter(|record| record.pid == pid && record.is_paused).for_each(|record| *record = Record::NONE);
        self.decide(pid, Verdict::Pause, WAS_ENDED)
    }

    fn decide(&mut self, pid: u32, held_by: Verdict, is_over: u8) -> bool {
        // The last story that has this number.
        let story = self.stories.iter_mut().filter(|story| story.seen.pid == pid).max_by_key(|story| story.at_ms);
        if let Some(story) = story.filter(|_| held_by == Verdict::Pause) {
            story.is_decided = true;
        }
        let mut is_found = false;
        let waits = |alert: &&mut Alert| alert.pid == pid && alert.verdict == held_by as u8 && [WAITS, HAS_ENDED].contains(&alert.is_over);
        for alert in self.alerts.iter_mut().filter(waits) {
            alert.is_over = is_over;
            is_found = true;
        }
        is_found
    }

    /// How many lines there are, and how many programs are held.
    pub fn count(&self) -> (u32, u32) {
        let lines = self.alerts.iter().filter(|alert| alert.times != 0).count();
        let confined = self.records.iter().filter(|record| record.pid != 0 && (record.is_confined || record.is_paused)).count();
        (lines as u32, confined as u32)
    }

    /// The last line about a process.
    pub fn last_about(&self, pid: u32) -> Option<Alert> {
        self.alerts.iter().filter(|alert| alert.pid == pid && alert.times != 0).max_by_key(|alert| alert.at_ms).copied()
    }

    /// The line number `rank`, the newest first.
    pub fn line(&self, rank: usize) -> Option<Alert> {
        let mut alerts = self.alerts;
        alerts.sort_unstable_by_key(|alert| (alert.times == 0, u64::MAX - alert.at_ms));
        alerts.get(rank).copied().filter(|alert| alert.times != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH: u8 = 2;
    const CRITICAL: u8 = 3;

    fn event(pid: u32, kind: u8, severity: u8, opcode: u32) -> Event {
        Event { pid, kind, severity, opcode, ..Event::default() }
    }

    fn never(_: Why) -> bool {
        false
    }

    fn nobody() -> [u8; NAME] {
        [0; NAME]
    }

    fn hear(judge: &mut Judge, event: Event, now: u64) -> Verdict {
        judge.hear(&event, now, Role::Program, nobody)
    }

    #[test]
    fn a_program_that_insists_is_confined_then_stopped() {
        let mut judge = Judge::new();
        let refused = event(70, kind::IPC, HIGH, 0);
        assert_eq!([0, 10, 20].map(|now| hear(&mut judge, refused, now)), [Verdict::Told, Verdict::Told, Verdict::Confine]);
        // Everything is refused to it now: that is not a crime.
        for now in 30..200 {
            assert_eq!(hear(&mut judge, refused, now), Verdict::Nothing);
        }
        assert_eq!(hear(&mut judge, event(70, kind::PROCESS, CRITICAL, 1), 300), Verdict::Stop);
        assert_eq!(judge.count(), (2, 1));
    }

    #[test]
    fn a_mistake_a_day_never_adds_up() {
        let mut judge = Judge::new();
        for day in 0..1000 {
            assert_eq!(hear(&mut judge, event(70, kind::FILESYSTEM, HIGH, 1), day * 86_400_000), Verdict::Told);
        }
        // Even one each ten seconds, for as long as it wants.
        let mut judge = Judge::new();
        for i in 0..10_000 {
            assert_eq!(hear(&mut judge, event(70, kind::FILESYSTEM, HIGH, 1), i * 10_000), Verdict::Told, "{i}");
        }
        assert_eq!(judge.line(0).unwrap().times, 10_000);
    }

    /// A program that spreads its tries just under a second apart gets no more than the others.
    #[test]
    fn no_rhythm_makes_points_last_longer_or_shorter() {
        for step in [1, 7, 333, 999, 1000, 1001, 1500] {
            let mut judge = Judge::new();
            let mut confined_at = None;
            for i in 0..5000u64 {
                if hear(&mut judge, event(70, kind::FILESYSTEM, 1, 2), i * step) == Verdict::Confine {
                    confined_at = Some(i);
                    break;
                }
            }
            // One point each time, and one forgotten each second: under a second, it always adds up.
            assert_eq!(confined_at.is_some(), step < 1000 - 1, "{step}: {confined_at:?}");
        }
    }

    #[test]
    fn servers_are_never_confined_and_the_console_never_stopped() {
        let mut judge = Judge::new();
        let refused = event(65, kind::CAPABILITY, HIGH, 0);
        let verdicts = core::array::from_fn::<_, 5, _>(|i| judge.hear(&refused, i as u64, Role::Server, nobody));
        assert_eq!(verdicts, [Verdict::Told, Verdict::Told, Verdict::Told, Verdict::Told, Verdict::Stop]);
        for now in 0..1000 {
            assert_eq!(judge.hear(&event(66, kind::MEMORY, CRITICAL, 1), now, Role::Kept, nobody), Verdict::Told);
        }
    }

    #[test]
    fn a_number_that_serves_again_has_done_nothing() {
        let mut judge = Judge::new();
        for now in 0..3 {
            hear(&mut judge, event(70, kind::IPC, HIGH, 0), now);
        }
        assert_eq!(judge.count(), (1, 1));
        hear(&mut judge, event(70, kind::GONE, 0, 0), 5);
        assert_eq!(hear(&mut judge, event(70, kind::IPC, HIGH, 0), 6), Verdict::Told);
        // Two lines: what the first one did is not told about the second one.
        assert_eq!(judge.count(), (2, 0));
        assert_eq!(judge.release(70), None);
        let lines = [0, 1].map(|rank| judge.line(rank).map(|alert| (alert.times, alert.verdict, alert.is_over)));
        assert_eq!(lines, [Some((1, Verdict::Told as u8, 0)), Some((3, Verdict::Confine as u8, 1))]);
    }

    fn door(pid: u32, address: u64, port: u16) -> Event {
        Event { arg0: address << 16 | u64::from(port), ..event(pid, kind::NETWORK, 0, 0) }
    }

    #[test]
    fn whoever_tries_every_door_is_found() {
        // The ports of one machine; the same port of many machines.
        for all in [|i: u64| door(70, 0x0A00_0001, i as u16), |i: u64| door(70, 0x0A00_0000 + i, 22)] {
            let mut judge = Judge::new();
            let found = (0..200).position(|i| hear(&mut judge, all(i), i * 40) == Verdict::Confine);
            assert!(found.is_some_and(|found| (23..60).contains(&found)), "{found:?}");
            assert_eq!(judge.line(0).unwrap().why, Why::SearchesDoors as u8);
        }
        // One server that is away, asked again and again; and a slow walk through a list of old addresses.
        let mut judge = Judge::new();
        assert!((0..10_000).all(|i| hear(&mut judge, door(70, 0x0A00_0001, 443), i) == Verdict::Nothing));
        assert!((0..1000).all(|i| hear(&mut judge, door(71, i, 443), i * 1000) == Verdict::Nothing));
    }

    #[test]
    fn a_search_shared_between_children_is_found_too() {
        let mut judge = Judge::new();
        let mut confined = None;
        for i in 0..200u64 {
            // Five tries each, then another child.
            assert_eq!(hear(&mut judge, door(100 + i as u32 / 5, 1, i as u16), i * 10), Verdict::Nothing);
            if judge.door_of_child(70, 1 << 16 | i, i * 10, Role::Program, nobody) == Verdict::Confine {
                confined = Some(i);
                break;
            }
        }
        assert!(confined.is_some());
        // When one child does it all, only this one is confined.
        let mut judge = Judge::new();
        let verdicts = (0..200u64).map(|i| (hear(&mut judge, door(71, 1, i as u16), i), judge.door_of_child(70, 1 << 16 | i, i, Role::Program, nobody)));
        assert_eq!(verdicts.into_iter().find(|verdicts| *verdicts != (Verdict::Nothing, Verdict::Nothing)), Some((Verdict::Confine, Verdict::Nothing)));
    }

    #[test]
    fn whoever_guesses_addresses_with_its_children_is_found() {
        let mut judge = Judge::new();
        let crash = |judge: &mut Judge, i: u64, step: u64| judge.child_crashed(70, i * step, Role::Program, nobody);
        let verdicts: [Verdict; 10] = core::array::from_fn(|i| crash(&mut judge, i as u64, 100));
        assert_eq!(verdicts[9], Verdict::Confine);
        assert!(verdicts[..9].iter().all(|&verdict| verdict == Verdict::Nothing));
        // A shell where a program with a bug is started ten times in an evening.
        let mut judge = Judge::new();
        assert!((0..100).all(|i| crash(&mut judge, i, 10_000) == Verdict::Nothing));
    }

    /// A program that has children do its noise, to push itself out of the tables.
    #[test]
    fn noise_does_not_hide_anybody() {
        let mut judge = Judge::new();
        for now in 0..3 {
            hear(&mut judge, event(70, kind::IPC, HIGH, 0), now);
        }
        for i in 0..100_000u32 {
            hear(&mut judge, event(1000 + i % 30_000, kind::FILESYSTEM, 1, 2), 10 + u64::from(i));
        }
        assert!((0..ALERTS).any(|rank| judge.line(rank).is_some_and(|alert| alert.pid == 70 && alert.verdict == Verdict::Confine as u8)));
        assert_eq!([judge.release(70), judge.release(70)], [Some(Verdict::Confine), None]);
    }

    #[test]
    fn whoever_takes_hostages_waits_for_a_person() {
        let mut judge = Judge::new();
        let mut seen = Seen { pid: 70, ..Seen::default() };
        seen.counts[5] = 5;
        assert_eq!(judge.watch(&seen, 1, nobody, never), Verdict::Nothing);
        seen.counts[5] = 6;
        assert_eq!(judge.watch(&seen, 2, nobody, never), Verdict::Pause);
        assert_eq!(judge.watch(&seen, 3, nobody, never), Verdict::Nothing);
        let line = judge.line(0).unwrap();
        assert_eq!((line.pid, line.why, line.verdict, line.is_over), (70, Why::TakesHostages as u8, Verdict::Pause as u8, 0));
        assert_eq!((judge.count(), judge.release(70), judge.count()), ((1, 1), Some(Verdict::Pause), (1, 0)));
        assert_eq!(judge.line(0).unwrap().is_over, 2);
        let hostages = seen;
        // It is judged, and is not held again: nor is one that a person has ended, whatever is left of it.
        assert_eq!(judge.watch(&Seen { counts: hostages.counts.map(|count| 2 * count), ..hostages }, 60, nobody, never), Verdict::Nothing);
        let other = Seen { pid: 71, ..hostages };
        assert_eq!((judge.watch(&other, 70, nobody, never), judge.end(71), judge.watch(&other, 80, nobody, never), judge.end(71)), (Verdict::Pause, true, Verdict::Nothing, false));
        assert_eq!(judge.line(0).map(|line| line.is_over), Some(WAS_ENDED));
        // One that has ended on its own still has files to give back, once.
        let gone = Seen { pid: 72, ..hostages };
        assert_eq!(judge.watch(&gone, 90, nobody, never), Verdict::Pause);
        judge.forget(72);
        assert_eq!((judge.count().1, judge.line(0).unwrap().is_over, judge.end(72), judge.end(72)), (0, HAS_ENDED, true, false));
        // What was held before a start is held after it, and a person decides once.
        judge.is_held_already(1_000_000, Why::Destroys as u8, 90, nobody);
        judge.is_held_already(1_000_001, 0, 90, nobody);
        assert_eq!([1_000_000, 1_000_001].map(|pid| judge.last_about(pid).map(|alert| alert.why)), [Some(Why::Destroys as u8), Some(Why::WasCut as u8)]);
        assert!(judge.waits(1_000_000) && judge.end(1_000_000) && !judge.waits(1_000_000) && judge.release(1_000_001) == Some(Verdict::Pause) && judge.release(1_000_001).is_none());
        // Accepted for ever: told, and not held. For something else, it is.
        let known = Seen { pid: 73, ..hostages };
        assert_eq!(judge.watch(&known, 91, nobody, |why| why == Why::TakesHostages), Verdict::Told);
        // It is an answer for ever, and not only for this command: taken back, it is held.
        assert_eq!(judge.watch(&known, 92, nobody, never), Verdict::Pause);
        assert!(judge.release(73).is_some());
        assert_eq!(judge.watch(&Seen { pid: 74, ..hostages }, 93, nobody, |why| why == Why::SendsFilesAway), Verdict::Pause);
        assert!(judge.release(74).is_some());
        // What each command has done, the last one first.
        for pid in 100..300 {
            judge.watch(&Seen { pid, age_ms: 5, ..Seen::default() }, u64::from(pid), nobody, never);
        }
        judge.watch(&Seen { pid: 250, age_ms: 9, folders: 3, ..Seen::default() }, 1000, nobody, never);
        assert_eq!([0, 1, 63, 64].map(|rank| judge.story(rank).map(|story| (story.seen.pid, story.seen.folders))), [Some((250, 3)), Some((299, 0)), Some((236, 0)), None]);
    }

    /// Every way in a small measure: no rule names it.
    #[test]
    fn a_little_of_everything_is_an_attack_and_says_why() {
        let mut judge = Judge::new();
        let mut seen = Seen { pid: 70, folders: 3, ..Seen::default() };
        for (what, count) in [(0, 1), (1, 9), (2, 200 << 10), (4, 17), (5, 4), (6, 3), (12, 9)] {
            seen.counts[what] = count;
        }
        assert_eq!(judge.watch(&seen, 1, nobody, never), Verdict::Pause);
        let line = judge.line(0).unwrap();
        assert_eq!(line.why, Why::LooksLikeAnAttack as u8);
        assert!((1..=COUNTERS as u32).contains(&line.rule), "{}", line.rule);
    }

    #[test]
    fn nonsense_changes_nothing() {
        let mut judge = Judge::new();
        for kind in 0..=255u8 {
            for severity in [0, 1, 2, 3, 4, 255] {
                for pid in [0, 1, u32::MAX] {
                    judge.hear(&event(pid, kind, severity, u32::MAX), u64::MAX - u64::from(kind), Role::Kept, nobody);
                    judge.hear(&event(pid, kind, severity, 0), 0, Role::Program, nobody);
                }
            }
        }
        assert!(judge.line(usize::MAX).is_none());
    }
}
