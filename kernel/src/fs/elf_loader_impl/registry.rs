//! registry.rs — What the parts of the loader tell each other

use crate::memory::core::AllocError;
use crate::memory::physical::allocator::buddy;
use crate::memory::virt::page_table::walker::FrameAllocatorForWalk;
use crate::memory::{AllocFlags, Frame};

pub const DYNAMIC_LOADER_PATH_MAX: usize = 128;

#[derive(Clone, Copy)]
pub struct LoadedElfImage {
    pub entry_point: u64,
    pub base: u64,
    pub phdr_vaddr: u64,
    pub phnum: u64,
    pub phent: u64,
    pub dynamic_vaddr: u64,
    pub dynamic_count: u64,
    pub brk_end: u64,
    pub tls_vaddr: u64,
    pub tls_offset: u64,
    pub tls_filesz: u64,
    pub tls_memsz: u64,
    pub tls_align: u64,
}

#[derive(Clone, Copy)]
pub struct InterpreterPath {
    pub bytes: [u8; DYNAMIC_LOADER_PATH_MAX],
    pub len: usize,
}

impl InterpreterPath {

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

pub struct ElfWalkAllocator;

impl FrameAllocatorForWalk for ElfWalkAllocator {
    fn alloc_frame(&self, flags: AllocFlags) -> Result<Frame, AllocError> {
        buddy::alloc_pages(0, flags)
    }
}
