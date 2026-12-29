//! What a program allows itself (`setrlimit`). Only what the kernel keeps can be changed: a program that is told
//! yes may rely on it.

use core::sync::atomic::{AtomicU64, Ordering};

pub const RLIMIT_DATA: u32 = 2;
pub const RLIMIT_STACK: u32 = 3;
pub const RLIMIT_CORE: u32 = 4;
pub const RLIMIT_NPROC: u32 = 6;
pub const RLIMIT_NOFILE: u32 = 7;
pub const RLIMIT_AS: u32 = 9;
pub const COUNT: usize = 16;

pub const RLIM_INFINITY: u64 = u64::MAX;
/// Descriptors of a program until it asks for more, and the most that a table has.
pub const FILES_AT_START: u64 = 1024;
pub const MOST_FILES: u64 = 65_536;

/// Those that something of the kernel looks at.
const KEPT: [u32; 4] = [RLIMIT_DATA, RLIMIT_NPROC, RLIMIT_NOFILE, RLIMIT_AS];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub soft: u64,
    pub hard: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitError {
    /// No such limit, one that is not kept, or a soft one above the hard one.
    Invalid,
    /// Only the administrator raises a hard limit.
    NotAllowed,
}

/// The limits of a program: the same for its children, kept by `execve`.
pub struct Limits([[AtomicU64; 2]; COUNT]);

fn at_start(resource: u32) -> Limit {
    let both = |value| Limit { soft: value, hard: value };
    match resource {
        RLIMIT_NOFILE => Limit { soft: FILES_AT_START, hard: MOST_FILES },
        // The stack of a program has this size, and nothing makes it larger.
        RLIMIT_STACK => both(crate::memory::core::layout::USER_STACK_DEFAULT_SIZE as u64),
        // No memory of a program is ever written to a file.
        RLIMIT_CORE => both(0),
        _ => both(RLIM_INFINITY),
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::new()
    }
}

impl Limits {
    pub fn new() -> Self {
        Limits(core::array::from_fn(|resource| {
            let limit = at_start(resource as u32);
            [AtomicU64::new(limit.soft), AtomicU64::new(limit.hard)]
        }))
    }

    pub fn get(&self, resource: u32) -> Option<Limit> {
        let [soft, hard] = self.0.get(resource as usize)?;
        Some(Limit { soft: soft.load(Ordering::Acquire), hard: hard.load(Ordering::Acquire) })
    }

    pub fn set(&self, resource: u32, new: Limit, may_raise: bool) -> Result<(), LimitError> {
        let old = self.get(resource).ok_or(LimitError::Invalid)?;
        if new.soft > new.hard || (new != old && !KEPT.contains(&resource)) {
            return Err(LimitError::Invalid);
        }
        if new.hard > old.hard && !may_raise || resource == RLIMIT_NOFILE && new.hard > MOST_FILES {
            return Err(LimitError::NotAllowed);
        }
        let [soft, hard] = &self.0[resource as usize];
        soft.store(new.soft, Ordering::Release);
        hard.store(new.hard, Ordering::Release);
        Ok(())
    }

    /// For a child: those of its parent.
    /// Soft and hard, one after the other, for each of them.
    pub fn set_all(&self, values: &[u64]) {
        self.0.iter().flatten().zip(values).for_each(|(limit, &value)| limit.store(value, Ordering::Relaxed));
    }

    pub fn copy_from(&self, parent: &Limits) {
        for (mine, theirs) in self.0.iter().zip(&parent.0) {
            mine[0].store(theirs[0].load(Ordering::Acquire), Ordering::Release);
            mine[1].store(theirs[1].load(Ordering::Acquire), Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::file_table::OpenFileTable;
    use super::*;

    const fn limit(soft: u64, hard: u64) -> Limit {
        Limit { soft, hard }
    }

    #[test]
    fn what_is_not_kept_is_refused() {
        let limits = Limits::new();
        const FSIZE: u32 = 1;
        assert_eq!(limits.set(FSIZE, limit(1 << 20, RLIM_INFINITY), true), Err(LimitError::Invalid));
        // Saying what already is changes nothing, and is true.
        assert_eq!(limits.set(FSIZE, limit(RLIM_INFINITY, RLIM_INFINITY), false), Ok(()));
        assert_eq!(limits.set(RLIMIT_CORE, limit(0, 0), false), Ok(()));
        assert_eq!(limits.set(16, limit(0, 0), true), Err(LimitError::Invalid));
        assert_eq!(limits.get(16), None);
    }

    #[test]
    fn only_the_administrator_raises_a_hard_limit() {
        let limits = Limits::new();
        assert_eq!(limits.set(RLIMIT_NOFILE, limit(65, 64), false), Err(LimitError::Invalid));
        assert_eq!(limits.set(RLIMIT_NOFILE, limit(64, 64), false), Ok(()));
        assert_eq!(limits.set(RLIMIT_NOFILE, limit(64, 128), false), Err(LimitError::NotAllowed));
        assert_eq!(limits.set(RLIMIT_NOFILE, limit(64, 128), true), Ok(()));
        assert_eq!(limits.set(RLIMIT_NOFILE, limit(64, MOST_FILES + 1), true), Err(LimitError::NotAllowed));
        let child = Limits::new();
        child.copy_from(&limits);
        assert_eq!(child.get(RLIMIT_NOFILE), Some(limit(64, 128)));
    }

    /// A limit lowered below what is open: nothing new above it, even in a hole.
    #[test]
    fn no_descriptor_is_given_above_the_limit() {
        let mut table = OpenFileTable::try_new(64).unwrap();
        table.install_std_fds(1, 2, 3);
        for handle in 0..20 {
            assert!(table.install(handle, 0) >= 3);
        }
        table.set_limit(8);
        assert_eq!(table.install(100, 0), -1);
        table.close(12);
        assert_eq!(table.install(101, 0), -1, "a hole above the limit");
        table.close(5);
        assert_eq!(table.install(102, 0), 5);
    }
}
