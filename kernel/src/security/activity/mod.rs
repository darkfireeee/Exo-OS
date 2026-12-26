//! What programs do with the rights that they have. `shield_feed` tells what they were refused: a program that takes the files
//! of a person hostage is refused nothing.
//!
//! Here the kernel only counts, and keeps nobody waiting for it: a few additions in calls that open, close or send. The counts
//! belong to a *story*: one command, with everything that it starts. A program cannot have its children do what it does not
//! want to be seen doing. `exo_shield` reads the stories that have changed and judges them (`servers/exo_shield`).
//!
//! When a story has spoiled a few files more, its next call waits until `exo_shield` has looked: a person loses a few files
//! before somebody reacts, not all of them.

pub mod before;
pub mod files;
pub(crate) mod on_disk;
pub mod shape;
mod stories;

pub use stories::*;
