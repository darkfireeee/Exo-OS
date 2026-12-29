//! One command and all that it has started: what is counted, and who waits.

mod changes;
mod codes;
mod held;
mod report;
mod story;
#[cfg(test)]
mod tests;

pub use changes::{
    closed, has_another_name, has_moved, key, made, mapped, opening, removing, renaming, secret_of,
    unmapped,
};
pub(super) use changes::{read_file, size_of_file};
pub use codes::{code_of, name_of, now_runs};
pub use held::{allow, are_together, end, go_on, is_ending, is_held, pause, wait_for_a_person};
pub(super) use held::{held, is_there_again, that_have_lost_something};
#[cfg(test)]
pub(super) use held::forget_those_held;
pub use report::{Seen, looked, read, wait_for_a_look, wake_the_shield};
pub use story::{Did, From, Story, begin, connected, of_child, sent, started_a_program, story_of};
pub(super) use story::now_ns;

pub const COUNTERS: usize = 13;
const NAME: usize = crate::process::core::pcb::PROCESS_NAME_LEN;

/// Files spoiled between two looks. A person who protects a few files of theirs never waits.
const PATIENCE: u64 = 6;
/// Longest wait for a look. Without `exo_shield`, a program goes on: slowly, if it is one that spoils files.
const LONGEST_WAIT_MS: u64 = 600;
/// Stories that wait to be read. A new one beyond that takes the place of one that has harmed nothing.
const LISTED: usize = 256;

pub const SEEN_SIZE: usize = size_of::<Seen>();
