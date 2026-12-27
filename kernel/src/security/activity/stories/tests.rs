//! Unit tests of stories.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use crate::fs::exofs::core::types::BlobId;
use super::changes::{CHANGED, note_made, secret_of, was_made_by};
use super::report::{Seen, read};
use super::story::{Did, From, Story, is_kept};
use super::*;

fn story(pid: u32) -> Arc<Story> {
    Arc::new(Story::new(pid, From::Console))
}

fn all_of(pid: u32) -> Option<Seen> {
    let mut seen = [Seen::default(); LISTED];
    let count = read(&mut seen);
    seen[..count].iter().copied().find(|seen| seen.pid == pid)
}

static ONE_AT_A_TIME: spin::Mutex<()> = spin::Mutex::new(());

#[test]
fn a_story_is_told_when_it_changes_and_once_more_at_its_end() {
    let _guard = ONE_AT_A_TIME.lock();
    let own = story(61_001);
    assert_eq!(all_of(61_001), None);
    own.add(Did::Read, 3);
    own.add(Did::ReadBytes, 5000);
    let seen = all_of(61_001).expect("told");
    assert_eq!((seen.counts[Did::Read as usize], seen.counts[Did::ReadBytes as usize]), (3, 5000));
    assert_eq!(all_of(61_001), None);
    own.add(Did::Send, 9);
    drop(own);
    assert_eq!(all_of(61_001).expect("its end").counts[Did::Send as usize], 9);
    assert_eq!(all_of(61_001), None);
    assert!(!CHANGED.lock().iter().any(|story| story.pid == 61_001));
}

#[test]
fn harmless_stories_do_not_push_out_the_one_that_does_harm() {
    let _guard = ONE_AT_A_TIME.lock();
    let bad = story(61_002);
    bad.add(Did::Spoil, 3);
    let crowd: Vec<_> = (0..3 * LISTED as u32).map(|i| story(62_000 + i)).collect();
    crowd.iter().for_each(|story| story.add(Did::Read, 1));
    assert!(CHANGED.lock().len() <= LISTED);
    assert_eq!(all_of(61_002).map(|seen| seen.damage), Some(3));
    drop(crowd);
    all_of(0);
}

#[test]
fn files_lost_are_counted_whatever_the_way() {
    let lost = |what: &[(Did, u64)]| {
        let story = story(61_003);
        what.iter().for_each(|&(what, count)| {
            story.counts[what as usize].fetch_add(count, Ordering::Relaxed);
        });
        story.damage()
    };
    assert_eq!(lost(&[(Did::Spoil, 10)]), 10);
    // Written elsewhere, then the first one removed.
    assert_eq!(lost(&[(Did::MakeNoise, 10), (Did::Remove, 10)]), 12);
    assert_eq!(lost(&[(Did::MakeNoise, 1), (Did::Remove, 40)]), 11);
    // Random keys, or a cache that is emptied: nothing is lost.
    assert_eq!(lost(&[(Did::MakeNoise, 10)]), 0);
    assert_eq!(lost(&[(Did::Erase, 20)]), 10);
    let sent = |bytes: u64| {
        let story = story(61_003);
        for (what, count) in [(Did::Read, 12), (Did::Connect, 1), (Did::Send, bytes)] {
            story.counts[what as usize].fetch_add(count, Ordering::Relaxed);
        }
        story.worry()
    };
    assert_eq!([60_000, 1 << 16, 1 << 17, (1 << 18) - 1, 1 << 30].map(sent), [0, 6, 12, 12, 90]);
    assert_eq!(lost(&[(Did::Remove, 31)]), 0);
    assert_eq!(lost(&[(Did::Remove, 320)]), 10);
}

#[test]
fn a_file_belongs_to_the_story_that_has_made_it() {
    let [one, other] = [story(61_004), story(61_005)];
    for i in 0..200u64 {
        let secret = secret_of(&BlobId(*blake3::hash(&i.to_le_bytes()).as_bytes()));
        note_made(secret, &one);
        assert!(was_made_by(secret, &one) && !was_made_by(secret, &other));
    }
}

#[test]
fn what_is_only_for_a_while_belongs_to_nobody() {
    for path in [&b"/tmp/a"[..], b"/tmp", b"/run/user/x", b"/dev/null", b"/var/tmp/a"] {
        assert!(!is_kept(path));
    }
    for path in [&b"/home/user/a"[..], b"/tmpfile", b"/mnt/usb/a", b"/", b"/var/log/a"] {
        assert!(is_kept(path));
    }
}
