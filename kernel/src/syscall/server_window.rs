//! A piece of memory of a server, through which the kernel exchanges with it more than fits in a message.
//! The server never sees the memory of the program that asked.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

use crate::memory::core::{phys_to_virt, PhysAddr, VirtAddr};
use crate::memory::virt::UserAddressSpace;
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::syscall::validation::{copy_from_user, copy_to_user, USER_ADDR_MAX};
use exo_abi::errno::{EFAULT, EINTR, EMSGSIZE, ENETDOWN};

/// Only one program at a time uses a window. The others sleep.
pub struct WindowLock {
    is_locked: AtomicBool,
    generation: AtomicU64,
    waiters: Mutex<Vec<u64>>,
}

pub struct WindowGuard<'a>(&'a WindowLock);

impl WindowLock {
    pub const fn new() -> Self {
        Self { is_locked: AtomicBool::new(false), generation: AtomicU64::new(0), waiters: Mutex::new(Vec::new()) }
    }

    /// `EINTR` if a signal comes first. No spinlock is held while a program copies or a server works.
    pub fn lock(&self) -> Result<WindowGuard<'_>, i64> {
        loop {
            if self.is_locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                crate::scheduler::sync::held::lock_acquired();
                return Ok(WindowGuard(self));
            }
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
                if !self.is_locked.load(Ordering::Acquire) || self.generation.load(Ordering::Acquire) != observed {
                    continue;
                }
                if !waiters.contains(&tcb) && waiters.try_reserve(1).is_ok() {
                    waiters.push(tcb);
                }
            }
            let slept = crate::scheduler::timer::sleep::sleep_ns_if(10_000_000, || {
                self.is_locked.load(Ordering::Acquire) && self.generation.load(Ordering::Acquire) == observed
            });
            self.waiters.lock().retain(|waiter| *waiter != tcb);
            if !slept {
                return Err(EINTR);
            }
        }
    }
}

impl Drop for WindowGuard<'_> {
    fn drop(&mut self) {
        self.0.is_locked.store(false, Ordering::Release);
        crate::scheduler::sync::held::lock_released();
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        let waiters = core::mem::take(&mut *self.0.waiters.lock());
        for tcb in waiters {
            crate::scheduler::timer::sleep::wake_sleeping_tcb(tcb);
        }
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

const STEP: usize = 512;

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

    /// Goes through `len` bytes at `at` in small steps. `ENETDOWN`: the server is gone.
    fn steps(
        &self,
        at: usize,
        len: usize,
        write: bool,
        mut before: impl FnMut(usize, &mut [u8]) -> Result<(), i64>,
        mut after: impl FnMut(usize, &[u8]) -> Result<(), i64>,
    ) -> Result<(), i64> {
        if at.checked_add(len).is_none_or(|end| end > self.size) {
            return Err(EMSGSIZE);
        }
        if len == 0 {
            return Ok(());
        }
        let space = pin(self.pid).ok_or(ENETDOWN)?;
        let mut scratch = [0u8; STEP];
        let mut done = 0;
        while done < len {
            let address = self.address + (at + done) as u64;
            let step = (len - done).min(STEP).min(4096 - (address as usize & 4095));
            before(done, &mut scratch[..step])?;
            {
                let _tables = space.lock_pt();
                let (place, left) = physical(&space, address, write).ok_or(ENETDOWN)?;
                debug_assert!(left >= step);
                let memory = phys_to_virt(PhysAddr::new(place)).as_u64() as *mut u8;
                // SAFETY: `step` bytes of one page of the server, present with the right that is needed;
                // `lock_pt` keeps it mapped. `scratch` is ours.
                unsafe {
                    if write {
                        core::ptr::copy_nonoverlapping(scratch.as_ptr(), memory, step);
                    } else {
                        core::ptr::copy_nonoverlapping(memory, scratch.as_mut_ptr(), step);
                    }
                }
            }
            after(done, &scratch[..step])?;
            done += step;
        }
        Ok(())
    }

    pub fn write(&self, at: usize, bytes: &[u8]) -> Result<(), i64> {
        let part = |done: usize, scratch: &mut [u8]| {
            scratch.copy_from_slice(&bytes[done..done + scratch.len()]);
            Ok(())
        };
        self.steps(at, bytes.len(), true, part, |_, _| Ok(()))
    }

    pub fn read(&self, at: usize, out: &mut [u8]) -> Result<(), i64> {
        let len = out.len();
        self.steps(at, len, false, |_, _| Ok(()), |done, scratch| {
            out[done..done + scratch.len()].copy_from_slice(scratch);
            Ok(())
        })
    }

    /// From the memory of the current program.
    pub fn write_from_user(&self, at: usize, from: u64, len: usize) -> Result<(), i64> {
        let part = |done: usize, scratch: &mut [u8]| {
            let from = from.checked_add(done as u64).ok_or(EFAULT)?;
            copy_from_user(scratch.as_mut_ptr(), from as *const u8, scratch.len()).map_err(|_| EFAULT)
        };
        self.steps(at, len, true, part, |_, _| Ok(()))
    }

    pub fn read_to_user(&self, at: usize, to: u64, len: usize) -> Result<(), i64> {
        self.steps(at, len, false, |_, _| Ok(()), |done, scratch| {
            let to = to.checked_add(done as u64).ok_or(EFAULT)?;
            copy_to_user(to as *mut u8, scratch.as_ptr(), scratch.len()).map_err(|_| EFAULT)
        })
    }
}
