//! # process/core/pcb/file_table.rs — Per-process open file table
//!
//! Manages allocation and tracking of file descriptors for a process.
//! Opaque with respect to FS: descriptors hold integer handles without direct fs/ imports.

extern crate alloc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Once;

use crate::scheduler::sync::spinlock::SpinLock;

pub type ForkDupHandleHook = fn(handle: u64) -> Option<u64>;
pub type CloseHandleHook = fn(pid: u32, handle: u64);

#[link_section = ".data.settled"]
static FORK_DUP_HANDLE_HOOK: Once<ForkDupHandleHook> = Once::new();
#[link_section = ".data.settled"]
static CLOSE_HANDLE_HOOK: Once<CloseHandleHook> = Once::new();

pub fn register_fork_dup_handle_hook(hook: ForkDupHandleHook) {
    let _ = FORK_DUP_HANDLE_HOOK.call_once(|| hook);
}

pub fn register_close_handle_hook(hook: CloseHandleHook) {
    let _ = CLOSE_HANDLE_HOOK.call_once(|| hook);
}

/// Closes all the descriptors of a program that ends, without allocation. The table is free each time a
/// file is closed: closing a connection waits for another program.
pub fn close_all_files(pid: u32, files: &SpinLock<OpenFileTable>) {
    loop {
        let Some(taken) = files.lock().take_any() else { return };
        if let Some(close) = CLOSE_HANDLE_HOOK.get() {
            close(pid, taken.handle);
        }
        crate::scheduler::core::switch::make_room(0);
    }
}

/// Closes those that a new program does not get. One at a time: if a fault of the kernel cuts this, it is made again, and what
/// was closed stays so.
pub fn close_files_for_exec(pid: u32, files: &SpinLock<OpenFileTable>) {
    let mut next = 0;
    loop {
        let Some(taken) = files.lock().take_one_for_exec(&mut next) else { return };
        if let Some(close) = CLOSE_HANDLE_HOOK.get() {
            close(pid, taken.handle);
        }
        crate::scheduler::core::switch::make_room(0);
    }
}

/// A file descriptor: opaque (managed by fs/ via integer handle).
#[derive(Copy, Clone, Debug)]
pub struct FileDescriptor {
    /// Opaque handle to fs/ entry (index in vfs table).
    pub handle: u64,
    /// O_CLOEXEC, O_NONBLOCK flags...
    pub flags: u32,
}

/// Open file table of a process (shared between threads via fork+CLONE_FILES).
pub struct OpenFileTable {
    /// Per-process fd_limit (configurable via rlimit RLIMIT_NOFILE).
    fd_limit: usize,
    /// Active descriptors. Index = fd number.
    descriptors: Vec<Option<FileDescriptor>>,
    /// Next fd to try first (hint, not guaranteed).
    next_hint: usize,
    /// Cumulative open counter.
    open_count: AtomicU64,
    /// Cumulative close counter.
    close_count: AtomicU64,
}

impl OpenFileTable {

    /// Fallible variant used by kernel paths that must remain OOM-safe.
    pub fn try_new(fd_limit: usize) -> Option<Self> {
        let mut descriptors = Vec::new();
        descriptors
            .try_reserve_exact(32.min(fd_limit).max(3))
            .ok()?;
        // Allocate slots 0, 1, 2 for stdin/stdout/stderr (initially None).
        descriptors.push(None); // stdin
        descriptors.push(None); // stdout
        descriptors.push(None); // stderr
        Some(Self {
            fd_limit,
            descriptors,
            next_hint: 3,
            open_count: AtomicU64::new(0),
            close_count: AtomicU64::new(0),
        })
    }

    /// `RLIMIT_NOFILE`: what is open above stays, nothing new goes there.
    pub fn set_limit(&mut self, limit: usize) {
        self.fd_limit = limit;
    }

    /// Installs the stdin/stdout/stderr triplet.
    pub fn install_std_fds(&mut self, stdin: u64, stdout: u64, stderr: u64) {
        self.descriptors[0] = Some(FileDescriptor {
            handle: stdin,
            flags: 0,
        });
        self.descriptors[1] = Some(FileDescriptor {
            handle: stdout,
            flags: 1,
        });
        self.descriptors[2] = Some(FileDescriptor {
            handle: stderr,
            flags: 1,
        });
        self.open_count
            .store(self.open_fd_count() as u64, Ordering::Relaxed);
    }

    /// Installs or replaces a specific fd with an opaque handle.
    pub fn install_at(&mut self, fd: i32, handle: u64, flags: u32) -> bool {
        if fd < 0 || fd as usize >= self.fd_limit {
            return false;
        }
        let idx = fd as usize;
        while self.descriptors.len() <= idx {
            if self.descriptors.try_reserve(1).is_err() {
                return false;
            }
            self.descriptors.push(None);
        }

        if self.descriptors[idx].is_none() {
            self.open_count.fetch_add(1, Ordering::Relaxed);
        }
        self.descriptors[idx] = Some(FileDescriptor { handle, flags });
        if idx == self.next_hint {
            while self.next_hint < self.descriptors.len()
                && self.descriptors[self.next_hint].is_some()
            {
                self.next_hint += 1;
            }
        }
        true
    }

    /// Allocates the next available fd and associates the handle with it.
    /// Returns the allocated fd number, or -1 if the table is full.
    pub fn install(&mut self, handle: u64, flags: u32) -> i32 {
        let start = self.next_hint;
        let limit = self.fd_limit;

        // Scan starting from hint.
        for idx in start..limit {
            if idx < self.descriptors.len() {
                if self.descriptors[idx].is_none() {
                    self.descriptors[idx] = Some(FileDescriptor {
                        handle,
                        flags,
                    });
                    self.next_hint = idx + 1;
                    self.open_count.fetch_add(1, Ordering::Relaxed);
                    return idx as i32;
                }
            } else {
                // Extend vector.
                if self.descriptors.try_reserve(1).is_err() {
                    return -1;
                }
                self.descriptors.push(Some(FileDescriptor {
                    handle,
                    flags,
                }));
                self.next_hint = idx + 1;
                self.open_count.fetch_add(1, Ordering::Relaxed);
                return idx as i32;
            }
        }
        // Rescan from 0 in case there are gaps before start.
        for idx in 3..start.min(limit) {
            if idx < self.descriptors.len() && self.descriptors[idx].is_none() {
                self.descriptors[idx] = Some(FileDescriptor {
                    handle,
                    flags,
                });
                self.next_hint = idx + 1;
                self.open_count.fetch_add(1, Ordering::Relaxed);
                return idx as i32;
            }
        }
        -1 // EMFILE
    }

    /// Closes the given fd. Returns associated handle so fs/ can close the file.
    pub fn close(&mut self, fd: i32) -> Option<u64> {
        if fd < 0 || fd as usize >= self.descriptors.len() {
            return None;
        }
        let entry = self.descriptors[fd as usize].take()?;
        if (fd as usize) < self.next_hint {
            self.next_hint = fd as usize;
        }
        self.close_count.fetch_add(1, Ordering::Relaxed);
        Some(entry.handle)
    }

    /// Reads handle associated with an fd (without closing).
    #[inline(always)]
    pub fn get(&self, fd: i32) -> Option<&FileDescriptor> {
        self.descriptors.get(fd as usize)?.as_ref()
    }

    /// Updates descriptor flags (FD_CLOEXEC, O_NONBLOCK mirror...).
    pub fn set_flags(&mut self, fd: i32, flags: u32) -> bool {
        let Some(Some(entry)) = self.descriptors.get_mut(fd as usize) else {
            return false;
        };
        entry.flags = flags;
        true
    }

    /// Takes out of the table the first descriptor marked O_CLOEXEC from `*next` on, that then follows it.
    // Not inline: the benches of the faults stop there, where the table is locked.
    #[inline(never)]
    fn take_one_for_exec(&mut self, next: &mut usize) -> Option<FileDescriptor> {
        const O_CLOEXEC: u32 = 0x80000;
        let ends = |slot: &Option<FileDescriptor>| slot.as_ref().is_some_and(|fd| fd.flags & O_CLOEXEC != 0);
        let at = *next + self.descriptors.get(*next..)?.iter().position(ends)?;
        *next = at + 1;
        self.close_count.fetch_add(1, Ordering::Relaxed);
        self.next_hint = 3;
        self.descriptors[at].take()
    }

    /// Gives the number, the handle and the flags of each of them to `see`.
    pub fn each(&self, see: &mut dyn FnMut(usize, u64, u32)) {
        self.descriptors.iter().enumerate().filter_map(|(number, slot)| slot.map(|fd| (number, fd))).for_each(|(number, fd)| see(number, fd.handle, fd.flags));
    }

    /// Takes any descriptor out of the table.
    fn take_any(&mut self) -> Option<FileDescriptor> {
        let taken = self.descriptors.iter_mut().find_map(Option::take)?;
        self.close_count.fetch_add(1, Ordering::Relaxed);
        self.next_hint = 3;
        Some(taken)
    }

    /// Fallible clone of the table for fork().
    pub fn try_clone_for_fork(&self) -> Option<Self> {
        let hook = FORK_DUP_HANDLE_HOOK.get().copied();
        let mut descriptors = Vec::new();
        descriptors.try_reserve_exact(self.descriptors.len()).ok()?;
        let mut idx = 0usize;
        while idx < self.descriptors.len() {
            let mut desc = self.descriptors[idx];
            if let (Some(h), Some(d)) = (hook, desc.as_mut()) {
                let Some(handle) = h(d.handle) else {
                    // Those that the child has already got.
                    if let Some(close) = CLOSE_HANDLE_HOOK.get() {
                        // The copies hold no lock: the child has never run.
                        descriptors.iter().flatten().for_each(|copied: &FileDescriptor| close(0, copied.handle));
                    }
                    return None;
                };
                d.handle = handle;
            }
            descriptors.push(desc);
            idx += 1;
        }
        Some(Self {
            fd_limit: self.fd_limit,
            descriptors,
            next_hint: self.next_hint,
            open_count: AtomicU64::new(self.open_count.load(Ordering::Relaxed)),
            close_count: AtomicU64::new(0),
        })
    }

    /// Number of currently open fds.
    pub fn open_fd_count(&self) -> usize {
        self.descriptors.iter().filter(|s| s.is_some()).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cut anywhere and made again, the end is the same: the others stay, each of those goes once.
    #[test]
    fn a_new_program_gets_the_files_that_it_should() {
        const O_CLOEXEC: u32 = 0x80000;
        for cut in 0..5 {
            let mut files = OpenFileTable::try_new(64).unwrap();
            let fds: Vec<_> = (0..9u64).map(|handle| files.install(handle, if handle % 2 == 0 { O_CLOEXEC } else { 0 })).collect();
            let mut gone = Vec::new();
            let mut next = 0;
            gone.extend((0..cut).filter_map(|_| files.take_one_for_exec(&mut next)).map(|fd| fd.handle));
            next = 0;
            while let Some(fd) = files.take_one_for_exec(&mut next) {
                gone.push(fd.handle);
            }
            assert_eq!(gone, [0, 2, 4, 6, 8], "{cut}");
            for (handle, &fd) in fds.iter().enumerate() {
                assert_eq!(files.get(fd).is_some(), handle % 2 == 1);
            }
        }
    }
}
