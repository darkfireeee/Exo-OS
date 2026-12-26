//! # syscall/together/memory.rs — A program that changes its own memory
//!
//! These calls only touch the areas and the tables of the program, and the allocators, that have their own locks. They
//! run here when no other thread of the program does: no processor has to forget anything, and nobody else reads what
//! they change. See `arch/x86_64/together.rs`.

use crate::arch::x86_64::together;
use crate::syscall::numbers::SYS_MUNMAP;
use crate::syscall::table::memory;

const PROT_EXEC: u64 = 4;
const MAP_SHARED: u64 = 0x01;
const MAP_ANONYMOUS: u64 = 0x20;

fn is_alone_in_program() -> Option<()> {
    together::memory().filter(|space| together::may_change(space)).map(|_| ())
}

/// New memory of its own: no file, nothing shared, no instructions, whose refusal is written in the journal.
pub fn is_ordinary_mmap(&[_, _, prot, flags, ..]: &[u64; 6]) -> bool {
    prot & PROT_EXEC == 0 && flags & (MAP_ANONYMOUS | MAP_SHARED) == MAP_ANONYMOUS
}

pub fn mmap([addr, len, prot, flags, fd, off]: [u64; 6]) -> Option<i64> {
    is_alone_in_program()?;
    Some(memory::sys_mmap(addr, len, prot, flags, fd, off))
}

pub fn unmap_or_brk(nr: u64, [a, b, c, d, e, f]: [u64; 6]) -> Option<i64> {
    is_alone_in_program()?;
    Some(if nr == SYS_MUNMAP { memory::sys_munmap(a, b, c, d, e, f) } else { memory::sys_brk(a, b, c, d, e, f) })
}

pub fn is_ordinary_mprotect(&[_, _, prot, ..]: &[u64; 6]) -> bool {
    prot & PROT_EXEC == 0
}

pub fn mprotect([a, b, c, d, e, f]: [u64; 6]) -> Option<i64> {
    is_alone_in_program()?;
    Some(memory::sys_mprotect(a, b, c, d, e, f))
}
