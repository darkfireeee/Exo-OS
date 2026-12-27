//! stack.rs — Initial user stack construction and argument passing

use alloc::vec::Vec;
use crate::memory::core::layout::{
    USER_STACK_BOOTSTRAP_PAGES, USER_STACK_BOOTSTRAP_SIZE,
};
use crate::memory::core::PageFlags;
use crate::memory::physical::allocator::buddy;
use crate::memory::virt::page_table::builder::PageTableBuilder;
use crate::memory::virt::page_table::walker::FrameAllocatorForWalk;
use crate::memory::{phys_to_virt, AllocFlags, Frame, PhysAddr, VirtAddr, PAGE_SIZE};
use crate::process::auxv::{build_auxv, AuxvParams};
use crate::process::lifecycle::exec::ElfLoadError;

#[derive(Clone, Copy, Debug, Default)]
pub struct StackAuxvConfig<'a> {
    pub phdr_vaddr: u64,
    pub phnum: u64,
    pub entry_vaddr: u64,
    pub interp_base: u64,
    pub vdso_ehdr_vaddr: u64,
    pub signal_tcb_vaddr: u64,
    /// User that the program runs for: the real one, then the one that counts. Then its groups.
    pub uids: [u32; 2],
    pub gids: [u32; 2],
    pub execfn: &'a str,
    pub secure: u64,
}

/// Names the program, and gives no right by itself: random numbers only, none of the kernel.
pub fn build_initial_cap_token() -> [u8; 64] {
    let mut cap = [0u8; 64];
    // CapToken (libs/exo_types/src/cap.rs, 48 bytes padded to 64 bytes on stack):
    // [0..8]   generation: u64 = 1 (active, non-revoked)
    // [8..40]  object_id: [u8; 32]
    // [40..44] rights: u32 = 0x1F (Rights::ALL)
    // [44..46] type_id: u16 = 5 (CapabilityType::ExoFsAccess)
    // [46..48] _pad: [u8; 2] = 0
    cap[0..8].copy_from_slice(&1u64.to_le_bytes());
    crate::security::crypto::rng_fill(&mut cap[8..40]);
    cap[40..44].copy_from_slice(&0x1Fu32.to_le_bytes());
    cap[44..46].copy_from_slice(&5u16.to_le_bytes());
    cap
}

/// Allocates and maps user stack pages (all ZEROED, USER_DATA).
pub fn map_stack_pages<A: FrameAllocatorForWalk>(
    builder: &mut PageTableBuilder<A>,
    _alloc: &A,
    stack_base: u64,
    stack_size: usize,
) -> Result<[Frame; USER_STACK_BOOTSTRAP_PAGES], ElfLoadError> {
    let n_pages = stack_size / PAGE_SIZE;
    if n_pages != USER_STACK_BOOTSTRAP_PAGES {
        return Err(ElfLoadError::InvalidElf);
    }
    let mut frames = [Frame::containing(PhysAddr::new(0)); USER_STACK_BOOTSTRAP_PAGES];
    for page_idx in 0..n_pages {
        let frame =
            buddy::alloc_pages(0, AllocFlags::ZEROED).map_err(|_| ElfLoadError::OutOfMemory)?;
        let virt = VirtAddr::new(stack_base.saturating_add((page_idx * PAGE_SIZE) as u64));
        builder
            .map_page(virt, frame, PageFlags::USER_DATA)
            .map_err(|_| ElfLoadError::OutOfMemory)?;
        frames[page_idx] = frame;
    }
    Ok(frames)
}

/// Allocates and maps `n_pages` arbitrary-sized ZEROED anonymous user pages (`USER_DATA`).
pub fn map_anon_pages<A: FrameAllocatorForWalk>(
    builder: &mut PageTableBuilder<A>,
    _alloc: &A,
    base_vaddr: u64,
    size_bytes: usize,
) -> Result<Vec<Frame>, ElfLoadError> {
    let n_pages = size_bytes.div_ceil(PAGE_SIZE);
    let mut frames = Vec::new();
    frames
        .try_reserve(n_pages)
        .map_err(|_| ElfLoadError::OutOfMemory)?;
    for page_idx in 0..n_pages {
        let frame =
            buddy::alloc_pages(0, AllocFlags::ZEROED).map_err(|_| ElfLoadError::OutOfMemory)?;
        let virt = VirtAddr::new(base_vaddr.saturating_add((page_idx * PAGE_SIZE) as u64));
        builder
            .map_page(virt, frame, PageFlags::USER_DATA)
            .map_err(|_| ElfLoadError::OutOfMemory)?;
        frames.push(frame);
    }
    Ok(frames)
}

pub fn write_anon_bytes(
    frames: &[Frame],
    base_vaddr: u64,
    user_vaddr: u64,
    bytes: &[u8],
) -> Result<(), ElfLoadError> {
    let region_len = (frames.len() * PAGE_SIZE) as u64;
    let start_off = user_vaddr
        .checked_sub(base_vaddr)
        .ok_or(ElfLoadError::InvalidElf)?;
    let end_off = start_off
        .checked_add(bytes.len() as u64)
        .ok_or(ElfLoadError::InvalidElf)?;
    if end_off > region_len {
        return Err(ElfLoadError::InvalidElf);
    }

    let mut copied = 0usize;
    while copied < bytes.len() {
        let off = start_off as usize + copied;
        let page_idx = off / PAGE_SIZE;
        let page_off = off % PAGE_SIZE;
        let n = (bytes.len() - copied).min(PAGE_SIZE - page_off);
        let dst_virt = phys_to_virt(frames[page_idx].start_address());

        let dst = unsafe {
            core::slice::from_raw_parts_mut((dst_virt.as_u64() as usize + page_off) as *mut u8, n)
        };
        dst.copy_from_slice(&bytes[copied..copied + n]);
        copied += n;
    }
    Ok(())
}

pub fn write_stack_bytes(
    stack_frames: &[Frame; USER_STACK_BOOTSTRAP_PAGES],
    stack_base: u64,
    user_vaddr: u64,
    bytes: &[u8],
) -> Result<(), ElfLoadError> {
    let stack_len = USER_STACK_BOOTSTRAP_SIZE as u64;
    let start_off = user_vaddr
        .checked_sub(stack_base)
        .ok_or(ElfLoadError::InvalidElf)?;
    let end_off = start_off
        .checked_add(bytes.len() as u64)
        .ok_or(ElfLoadError::InvalidElf)?;
    if end_off > stack_len {
        return Err(ElfLoadError::InvalidElf);
    }

    let mut copied = 0usize;
    while copied < bytes.len() {
        let off = start_off as usize + copied;
        let page_idx = off / PAGE_SIZE;
        let page_off = off % PAGE_SIZE;
        let n = (bytes.len() - copied).min(PAGE_SIZE - page_off);
        let dst_virt = phys_to_virt(stack_frames[page_idx].start_address());

        let dst = unsafe {
            core::slice::from_raw_parts_mut((dst_virt.as_u64() as usize + page_off) as *mut u8, n)
        };
        dst.copy_from_slice(&bytes[copied..copied + n]);
        copied += n;
    }
    Ok(())
}

pub fn write_stack_u64(
    stack_frames: &[Frame; USER_STACK_BOOTSTRAP_PAGES],
    stack_base: u64,
    user_vaddr: u64,
    value: u64,
) -> Result<(), ElfLoadError> {
    write_stack_bytes(stack_frames, stack_base, user_vaddr, &value.to_ne_bytes())
}

pub fn push_stack_bytes(
    stack_frames: &[Frame; USER_STACK_BOOTSTRAP_PAGES],
    stack_base: u64,
    sp: &mut u64,
    bytes: &[u8],
) -> Result<u64, ElfLoadError> {
    let len = bytes.len().checked_add(1).ok_or(ElfLoadError::InvalidElf)? as u64;
    *sp = sp.checked_sub(len).ok_or(ElfLoadError::InvalidElf)?;
    write_stack_bytes(stack_frames, stack_base, *sp, bytes)?;
    write_stack_bytes(stack_frames, stack_base, *sp + bytes.len() as u64, &[0])?;
    Ok(*sp)
}

#[inline]
pub(crate) const fn sysv_stack_needs_padding(
    argv_len: usize,
    envp_len: usize,
    auxv_len: usize,
) -> bool {
    let pointer_slots = argv_len + envp_len + (auxv_len * 2) + 3;
    (pointer_slots & 1) != 0
}

pub fn push_stack_u64(
    stack_frames: &[Frame; USER_STACK_BOOTSTRAP_PAGES],
    stack_base: u64,
    sp: &mut u64,
    value: u64,
) -> Result<(), ElfLoadError> {
    *sp = sp.checked_sub(8).ok_or(ElfLoadError::InvalidElf)?;
    write_stack_u64(stack_frames, stack_base, *sp, value)
}

pub fn build_initial_process_stack_with_auxv(
    stack_frames: &[Frame; USER_STACK_BOOTSTRAP_PAGES],
    stack_base: u64,
    stack_top: u64,
    argv: &[&str],
    envp: &[&str],
    auxv_cfg: &StackAuxvConfig<'_>,
) -> Result<u64, ElfLoadError> {
    let mut sp = stack_top;
    let mut argv_ptrs: Vec<u64> = Vec::new();
    let mut envp_ptrs: Vec<u64> = Vec::new();
    argv_ptrs
        .try_reserve(argv.len())
        .map_err(|_| ElfLoadError::OutOfMemory)?;
    envp_ptrs
        .try_reserve(envp.len())
        .map_err(|_| ElfLoadError::OutOfMemory)?;

    for arg in argv {
        argv_ptrs.push(push_stack_bytes(
            stack_frames,
            stack_base,
            &mut sp,
            arg.as_bytes(),
        )?);
    }
    for env in envp {
        envp_ptrs.push(push_stack_bytes(
            stack_frames,
            stack_base,
            &mut sp,
            env.as_bytes(),
        )?);
    }

    // Push AT_PLATFORM ("x86_64\0") and AT_EXECFN (executable path) strings.
    let platform_ptr = push_stack_bytes(stack_frames, stack_base, &mut sp, b"x86_64")?;
    let execfn_ptr = if !auxv_cfg.execfn.is_empty() {
        push_stack_bytes(stack_frames, stack_base, &mut sp, auxv_cfg.execfn.as_bytes())?
    } else {
        0
    };

    // Push 16-byte AT_RANDOM cookie and 64-byte initial CapToken (AT_CAP_TOKEN = 52)
    let mut random_16 = [0; 16];
    crate::security::crypto::rng_fill(&mut random_16);
    sp = (sp.checked_sub(16).ok_or(ElfLoadError::InvalidElf)?) & !15u64;
    write_stack_bytes(stack_frames, stack_base, sp, &random_16)?;
    let random_ptr = sp;

    let cap_token_bytes = build_initial_cap_token();
    sp = (sp.checked_sub(64).ok_or(ElfLoadError::InvalidElf)?) & !15u64;
    write_stack_bytes(stack_frames, stack_base, sp, &cap_token_bytes)?;
    let cap_token_ptr = sp;

    let auxv_params = AuxvParams {
        phdr_vaddr: auxv_cfg.phdr_vaddr,
        phnum: auxv_cfg.phnum,
        entry_vaddr: auxv_cfg.entry_vaddr,
        interp_base: auxv_cfg.interp_base,
        vdso_ehdr_vaddr: auxv_cfg.vdso_ehdr_vaddr,
        signal_tcb_vaddr: auxv_cfg.signal_tcb_vaddr,
        cap_token: cap_token_ptr,
        uids: auxv_cfg.uids,
        gids: auxv_cfg.gids,
        random_ptr,
        platform_ptr,
        execfn_ptr,
        secure: auxv_cfg.secure,
        hwcap2: 0,
    };
    let auxv_entries = build_auxv(&auxv_params).map_err(|_| ElfLoadError::OutOfMemory)?;

    sp &= !15u64;

    // Each AuxEntry occupies 2 u64 slots (type, val), hence an even number of u64s.
    // Pad by one u64 when total slot count is odd so that RSP % 16 == 0 at SysV _start entry.
    if sysv_stack_needs_padding(argv_ptrs.len(), envp_ptrs.len(), auxv_entries.len()) {
        push_stack_u64(stack_frames, stack_base, &mut sp, 0)?;
    }

    let mut aux_idx = auxv_entries.len();
    while aux_idx != 0 {
        aux_idx -= 1;
        let entry = &auxv_entries[aux_idx];
        push_stack_u64(stack_frames, stack_base, &mut sp, entry.a_val)?;
        push_stack_u64(stack_frames, stack_base, &mut sp, entry.a_type)?;
    }

    push_stack_u64(stack_frames, stack_base, &mut sp, 0)?;
    let mut idx = envp_ptrs.len();
    while idx != 0 {
        idx -= 1;
        push_stack_u64(stack_frames, stack_base, &mut sp, envp_ptrs[idx])?;
    }

    push_stack_u64(stack_frames, stack_base, &mut sp, 0)?;
    idx = argv_ptrs.len();
    while idx != 0 {
        idx -= 1;
        push_stack_u64(stack_frames, stack_base, &mut sp, argv_ptrs[idx])?;
    }
    push_stack_u64(stack_frames, stack_base, &mut sp, argv.len() as u64)?;
    Ok(sp)
}
