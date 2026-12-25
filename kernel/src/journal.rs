//! journal.rs — What the kernel and the servers say, kept in `/var/log/system.log`.
//!
//! Messages first go to a ring in memory: writing there takes no lock, and works from an exception.
//! A kernel thread copies them to the disk a moment later. What was said in the last seconds before
//! the machine stops on its own is lost; that it did not stop properly is told at the next start.
//!
//! What programs and people write on the console is private, and never comes here.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use crate::fs::exofs::syscall::epoch_commit::commit_and_wait;
use crate::process::lifecycle::create::{create_kthread, KthreadParams};
use crate::scheduler::core::task::Priority;
use crate::scheduler::timer::{monotonic_ns, realtime_ns, sleep_ns};
use crate::syscall::fs_bridge::{self, journal_file};

const RING: usize = 64 * 1024;
/// The file is then renamed, and a new one starts: two of them at most.
const MAX_FILE: usize = 256 * 1024;
const PERIOD_NS: u64 = 2_000_000_000;
const CLEAN_STOP: &[u8] = b"=== clean stop ===\n";

static BYTES: [AtomicU8; RING] = [const { AtomicU8::new(0) }; RING];
/// Bytes said since the start.
static SAID: AtomicU64 = AtomicU64::new(0);
/// Bytes of them already in the file.
static WRITTEN: AtomicU64 = AtomicU64::new(0);

/// Adds a message, or a part of one.
pub fn say(bytes: &[u8]) {
    let start = SAID.fetch_add(bytes.len() as u64, Ordering::Relaxed);
    for (i, byte) in bytes.iter().enumerate() {
        BYTES[(start as usize + i) % RING].store(*byte, Ordering::Relaxed);
    }
}

/// Messages from `from` to now, and where they end. What the ring no longer has is counted.
fn since(from: u64) -> (Vec<u8>, u64) {
    let end = SAID.load(Ordering::Acquire);
    let first = from.max(end.saturating_sub(RING as u64));
    let mut text = Vec::new();
    if text.try_reserve((end - first) as usize + 64).is_err() {
        return (text, from);
    }
    if first > from {
        text.extend_from_slice(b"[... ");
        push_number(&mut text, first - from);
        text.extend_from_slice(b" bytes lost ...]\n");
    }
    let said = (first..end).map(|at| BYTES[at as usize % RING].load(Ordering::Relaxed));
    // Colours and cursor moves mean nothing in a file.
    text.extend(said.filter(|byte| matches!(byte, b'\n' | b'\t' | b' '..=b'~' | 0x80..)));
    (text, end)
}

fn push_number(text: &mut Vec<u8>, mut number: u64) {
    let start = text.len();
    loop {
        text.push(b'0' + (number % 10) as u8);
        number /= 10;
        if number == 0 {
            break;
        }
    }
    text[start..].reverse();
}

/// Copies `before`, the new messages, then `after` to the file. Tells whether they are on the disk:
/// if not, the messages stay in the ring for the next time.
fn write_out(before: &[u8], after: &[u8]) -> bool {
    let (messages, to) = since(WRITTEN.load(Ordering::Acquire));
    let text = [before, &messages, after].concat();
    if journal_file::append(&text, MAX_FILE).is_err() || commit_and_wait().is_err() {
        return false;
    }
    WRITTEN.store(to, Ordering::Release);
    true
}

fn work(_: usize) -> ! {
    // Messages of the start of the system come first.
    let mut title = Vec::new();
    title.extend_from_slice(b"\n=== start, ");
    push_number(&mut title, realtime_ns() / 1_000_000_000);
    title.extend_from_slice(b" s after 1970, ");
    push_number(&mut title, monotonic_ns() / 1_000_000);
    title.extend_from_slice(b" ms after the kernel ===\n");
    if journal_file::last_bytes(CLEAN_STOP.len()).is_some_and(|last| last != CLEAN_STOP) {
        title.extend_from_slice(b"=== the machine did not stop properly last time ===\n");
        crate::arch::x86_64::terminal::debug_write(b"journal: the machine did not stop properly last time\n");
    }
    loop {
        let is_late = SAID.load(Ordering::Acquire) != WRITTEN.load(Ordering::Acquire);
        if (is_late || !title.is_empty()) && write_out(&title, b"") {
            title.clear();
        }
        let _ = sleep_ns(PERIOD_NS);
    }
}

/// Starts the thread, once files can be written.
pub fn start() {
    if !fs_bridge::is_fs_ready() {
        return;
    }
    let _ = create_kthread(&KthreadParams { name: "journal", entry: work, arg: 0, target_cpu: 0, priority: Priority::NORMAL_MIN });
}

/// Writes what is left, before the machine is stopped on purpose.
pub fn stop() {
    write_out(b"", CLEAN_STOP);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_keeps_the_end_and_counts_what_it_lost() {
        let start = SAID.load(Ordering::Relaxed);
        say(b"\x1b[31mred\x07\tand\n");
        let (text, end) = since(start);
        assert_eq!(text, b"[31mred\tand\n");
        assert_eq!(since(end).0, b"");
        for _ in 0..RING / 8 + 100 {
            say(b"message\n");
        }
        let (text, end) = since(end);
        assert!(text.starts_with(b"[... 800 bytes lost ...]\n") && text.ends_with(b"message\n"));
        assert_eq!((text.len(), end), (25 + RING, SAID.load(Ordering::Relaxed)));
    }
}
