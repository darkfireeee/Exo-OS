//! A piece of memory of a server, through which the kernel exchanges with it more than fits in a message.
//! The server never sees the memory of the program that asked.

use alloc::vec::Vec;
use core::mem::{align_of, size_of};
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use crate::memory::core::{phys_to_virt, PhysAddr, VirtAddr};
use crate::memory::virt::UserAddressSpace;
use crate::scheduler::sync::held;
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::syscall::validation::{user_piece, USER_ADDR_MAX};
use exo_abi::errno::{EFAULT, EINTR, EMSGSIZE, ENETDOWN};

/// Only one program at a time uses a window. The others sleep.
pub struct WindowLock {
    /// 0, or the entry of the one that has it (`scheduler/sync/held.rs`).
    holder: AtomicU64,
    generation: AtomicU64,
    waiters: Mutex<Vec<u64>>,
}

pub struct WindowGuard<'a>(&'a WindowLock);

impl WindowLock {
    pub const fn new() -> Self {
        Self { holder: AtomicU64::new(0), generation: AtomicU64::new(0), waiters: Mutex::new(Vec::new()) }
    }

    /// `EINTR` if a signal comes first. No spinlock is held while a program copies or a server works.
    pub fn lock(&self) -> Result<WindowGuard<'_>, i64> {
        loop {
            let entry = held::want(core::ptr::from_ref(self).cast(), give_back);
            if self.holder.compare_exchange(0, entry, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return Ok(WindowGuard(self));
            }
            held::no_longer(core::ptr::from_ref(self).cast());
            crate::arch::x86_64::smp::kernel_lock::be_alone();
            let observed = self.generation.load(Ordering::Acquire);
            let tcb = crate::scheduler::core::switch::current_thread_raw() as u64;
            if tcb == 0 {
                if !crate::scheduler::timer::sleep::sleep_ns(1_000_000) {
                    return Err(EINTR);
                }
                continue;
            }
            {
                let mut waiters = self.waiters.lock();
                if self.holder.load(Ordering::Acquire) == 0 || self.generation.load(Ordering::Acquire) != observed {
                    continue;
                }
                if !waiters.contains(&tcb) && waiters.try_reserve(1).is_ok() {
                    waiters.push(tcb);
                }
            }
            let slept = crate::scheduler::timer::sleep::sleep_ns_if(10_000_000, || {
                self.holder.load(Ordering::Acquire) != 0 && self.generation.load(Ordering::Acquire) == observed
            });
            self.waiters.lock().retain(|waiter| *waiter != tcb);
            if !slept {
                return Err(EINTR);
            }
        }
    }

    fn unlock(&self) {
        self.holder.store(0, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for tcb in waiters {
            crate::scheduler::timer::sleep::wake_sleeping_tcb(tcb);
        }
    }
}

/// # Safety
/// `lock` is a `WindowLock`, and `entry` that of a work that is given up.
unsafe fn give_back(lock: *const (), entry: u64) -> bool {
    // SAFETY: caller's contract.
    let lock = unsafe { &*lock.cast::<WindowLock>() };
    let is_there = lock.holder.load(Ordering::Acquire) == entry;
    if is_there {
        lock.unlock();
    }
    is_there
}

impl Drop for WindowGuard<'_> {
    fn drop(&mut self) {
        self.0.unlock();
        held::no_longer(core::ptr::from_ref(self.0).cast());
    }
}

struct Pinned(*const UserAddressSpace);

impl core::ops::Deref for Pinned {
    type Target = UserAddressSpace;
    fn deref(&self) -> &Self::Target {
        // SAFETY: pinned by `pin_remote` until `Drop`.
        unsafe { &*self.0 }
    }
}

impl Drop for Pinned {
    fn drop(&mut self) {
        self.unpin_remote();
    }
}

fn pin(pid: u32) -> Option<Pinned> {
    if pid == 0 {
        return None;
    }
    PROCESS_REGISTRY
        .with_pinned_pid(Pid(pid), |pcb| {
            let _space = pcb.as_lock.lock();
            let space = pcb.address_space_ptr() as *const UserAddressSpace;
            if space.is_null() {
                return None;
            }
            // SAFETY: the process is pinned, and `as_lock` keeps its address space until this.
            unsafe { &*space }.pin_remote();
            Some(Pinned(space))
        })
        .flatten()
}

/// Physical address of a byte of a server, and how many bytes follow it in the same page.
fn physical(space: &UserAddressSpace, address: u64, write: bool) -> Option<(u64, usize)> {
    use crate::memory::virt::page_table::{PageTableWalker, WalkResult};
    let walker = PageTableWalker::new(space.pml4_phys());
    let (entry, level) = match walker.walk_read(VirtAddr::new(address)) {
        WalkResult::Leaf { entry, level } | WalkResult::HugePage { entry, level } => (entry, level),
        _ => return None,
    };
    if !entry.is_user() || write && (!entry.is_writable() || entry.is_cow()) {
        return None;
    }
    let page = level.page_size();
    let offset = address as usize & (page - 1);
    Some((entry.phys_addr().as_u64() + offset as u64, page - offset))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerWindow {
    pid: u32,
    address: u64,
    size: usize,
}

impl ServerWindow {
    /// `None` if this cannot be the memory of a program.
    pub fn new(pid: u32, address: u64, size: usize) -> Option<Self> {
        let end = address.checked_add(size as u64)?;
        (pid != 0 && address >= 0x1000 && size >= 4096 && end <= USER_ADDR_MAX).then_some(Self { pid, address, size })
    }

    pub const fn size(&self) -> usize {
        self.size
    }

    /// Whether the server still runs.
    pub fn is_there(&self) -> bool {
        pin(self.pid).is_some()
    }

    /// Whether it is made of whole pages that are there and can be written: the kernel does not make the
    /// pages of a server.
    pub fn is_ready(&self) -> bool {
        self.address % 4096 == 0 && pin(self.pid).is_some_and(|space| {
            let _tables = space.lock_pt();
            (self.address..self.address + self.size as u64).step_by(4096).all(|page| physical(&space, page, true).is_some())
        })
    }

    /// Goes through `len` bytes at `at`, a piece of a page at a time. `other` gives the other side of the copy from
    /// byte `done` on: where it is, and how many bytes follow. `ENETDOWN`: the server is gone.
    fn steps(
        &self,
        at: usize,
        len: usize,
        write: bool,
        mut other: impl FnMut(usize) -> Result<(*mut u8, usize), i64>,
    ) -> Result<(), i64> {
        if at.checked_add(len).is_none_or(|end| end > self.size) {
            return Err(EMSGSIZE);
        }
        if len == 0 {
            return Ok(());
        }
        let space = pin(self.pid).ok_or(ENETDOWN)?;
        let mut done = 0;
        while done < len {
            // First, because it may sleep.
            let (theirs, size) = other(done)?;
            let _tables = space.lock_pt();
            let (place, left) = physical(&space, self.address + (at + done) as u64, write).ok_or(ENETDOWN)?;
            let size = size.min(left).min(len - done);
            let ours = phys_to_virt(PhysAddr::new(place)).as_u64() as *mut u8;
            // SAFETY: `size` bytes of one page of the server, present with the right that is needed; `lock_pt` keeps it
            // mapped. The other side has `size` bytes too. If both are the same page, `copy` allows it.
            unsafe {
                if write {
                    core::ptr::copy(theirs, ours, size);
                } else {
                    core::ptr::copy(ours, theirs, size);
                }
            }
            done += size;
        }
        Ok(())
    }

    pub fn write(&self, at: usize, bytes: &[u8]) -> Result<(), i64> {
        self.steps(at, bytes.len(), true, |done| Ok((bytes[done..].as_ptr().cast_mut(), bytes.len() - done)))
    }

    pub fn read(&self, at: usize, out: &mut [u8]) -> Result<(), i64> {
        let (len, start) = (out.len(), out.as_mut_ptr());
        // SAFETY: `done` is below the size of `out`.
        self.steps(at, len, false, |done| Ok((unsafe { start.add(done) }, len - done)))
    }

    /// From the memory of the current program.
    pub fn write_from_user(&self, at: usize, from: u64, len: usize) -> Result<(), i64> {
        self.steps(at, len, true, |done| piece(from, done, len, false))
    }

    pub fn read_to_user(&self, at: usize, to: u64, len: usize) -> Result<(), i64> {
        self.steps(at, len, false, |done| piece(to, done, len, true))
    }

    /// Lets `f` use the `T` that is at `at`, whose bytes the server may change at any time. `f` must not sleep.
    pub fn with<T: Shared, R>(&self, at: usize, f: impl FnOnce(&T) -> R) -> Result<R, i64> {
        let address = self.address + at as u64;
        if at.checked_add(size_of::<T>()).is_none_or(|end| end > self.size) || address as usize % align_of::<T>() != 0 {
            return Err(EMSGSIZE);
        }
        let space = pin(self.pid).ok_or(ENETDOWN)?;
        let _tables = space.lock_pt();
        let (place, left) = physical(&space, address, true).ok_or(ENETDOWN)?;
        if left < size_of::<T>() {
            return Err(EMSGSIZE);
        }
        // SAFETY: a page of the server, present and writable, that `lock_pt` keeps mapped; the size and the alignment
        // have been checked, and `Shared` allows any bytes that change.
        Ok(f(unsafe { &*(phys_to_virt(PhysAddr::new(place)).as_u64() as *const T) }))
    }
}

/// What the kernel and a server may both use at the same time.
///
/// # Safety
/// Only made of atomic numbers, for which any value is valid.
pub unsafe trait Shared {}

/// Bytes `done..len` of a buffer of the current program.
fn piece(start: u64, done: usize, len: usize, write: bool) -> Result<(*mut u8, usize), i64> {
    let address = start.checked_add(done as u64).ok_or(EFAULT)?;
    user_piece(address, len - done, write).map_err(|_| EFAULT)
}
