// kernel/src/memory/virtual/page_table/kpti_split.rs
//
// KPTI (Meltdown): while a program runs, its thread has a table of its own. It has the memory of the program,
// and of the kernel only what the processor needs to enter it:
//   - the entry area, the same for all threads: the entry code, the interrupt table, and for each processor its
//     segments, its data and the last page of its interrupt stacks;
//   - the last page of the kernel stack of the thread.
// The entry code changes table before it goes any further.
//
// `arch/x86_64/spectre/kpti.rs` tells each processor which tables its thread has.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::{gdt, idt, smp::percpu, tss};
use crate::memory::core::{AllocError, AllocFlags, Frame, PhysAddr, PAGE_SIZE};
use crate::memory::physical::allocator::buddy;
use crate::memory::virt::address_space::KERNEL_AS;
use crate::memory::virt::page_table::x86_64::{PageTable, PageTableEntry};
use crate::memory::virt::page_table::{phys_to_table_mut, phys_to_table_ref};

extern "C" {
    fn syscall_entry_asm();
    fn syscall_cstar_noop();
}

/// The kernel image, and so the entry area, is all in this entry of the first level.
const IMAGE: usize = 511;
/// The table of the entry area under that entry.
#[link_section = ".data.settled"]
static ENTRY_AREA: AtomicU64 = AtomicU64::new(0);

/// Puts what `cpu_id` needs in the entry area. To be done again if its interrupt stacks change.
///
/// # Safety
/// Ring 0, one processor at a time, once `KERNEL_AS` and the segments of `cpu_id` are ready.
pub unsafe fn share_entry_area(cpu_id: usize) -> Result<(), AllocError> {
    extern "C" {
        static __entry_text_start: u8;
        static __entry_text_end: u8;
    }
    let code = (&raw const __entry_text_start as u64, &raw const __entry_text_end as u64);
    // With the table of a program, a processor only ever goes there: none may be missing.
    let handlers = (0..=255).filter_map(idt::get_handler_addr).filter(|&handler| handler != 0);
    let others = [syscall_entry_asm as *const () as u64, syscall_cstar_noop as *const () as u64];
    if !handlers.chain(others).all(|entry| (code.0..code.1).contains(&entry)) {
        return Err(AllocError::InvalidParams);
    }
    if ENTRY_AREA.load(Ordering::Acquire) == 0 {
        let table = buddy::alloc_page(AllocFlags::ZEROED)?;
        ENTRY_AREA.store(table.start_address().as_u64(), Ordering::Release);
    }
    let level_3 = phys_to_table_mut(PhysAddr::new(ENTRY_AREA.load(Ordering::Acquire)));
    let mut share = |(start, size): (u64, usize), writable, executable| {
        if index(start, 4) != IMAGE || index(start + size as u64 - 1, 4) != IMAGE {
            return Err(AllocError::InvalidParams);
        }
        map_range(level_3, 3, start, size, writable, executable)
    };
    share((code.0, (code.1 - code.0) as usize), false, true)?;
    share(idt::idt_range(), false, false)?;
    // The processor writes there which segments are in use.
    share(gdt::gdt_range(cpu_id), true, false)?;
    let own_data = percpu::per_cpu(cpu_id);
    share((own_data as *const _ as u64, size_of_val(own_data)), true, false)?;
    let tss = tss::tss_ptr(cpu_id);
    share((tss as u64, size_of_val(&*tss)), true, false)?;
    let stacks: [u64; 7] = core::ptr::addr_of!((*tss).ist).read_unaligned();
    stacks.into_iter().filter(|&top| top != 0).try_for_each(|top| share(last_page(top), true, false))
}

/// Makes the table that a thread has while its program runs, for the kernel stack that ends at `stack_top`.
/// The memory of the program comes with [`sync_user_region_to_shadow`].
///
/// # Safety
/// The entry area is ready, and the stack lives as long as the table.
pub unsafe fn new_user_shadow(stack_top: u64) -> Result<u64, AllocError> {
    let area = ENTRY_AREA.load(Ordering::Acquire);
    if area == 0 {
        return Err(AllocError::NotInitialized);
    }
    let root = buddy::alloc_page(AllocFlags::ZEROED)?.start_address();
    let table = phys_to_table_mut(root);
    table[IMAGE] = PageTableEntry::from_raw(area | TABLE_FLAGS);
    let (start, size) = last_page(stack_top);
    if let Err(error) = map_range(table, 4, start, size, true, false) {
        free_user_shadow(root.as_u64());
        return Err(error);
    }
    Ok(root.as_u64())
}

/// Gives back a table made by [`new_user_shadow`]. 0 is no table.
///
/// # Safety
/// No thread goes back to its program with this table any more.
pub unsafe fn free_user_shadow(shadow: u64) {
    unsafe fn free_under(table: &PageTable, entries: core::ops::Range<usize>, level: usize) {
        let mut next = entries.start;
        while let Some(index) = table.next_used(next..entries.end) {
            next = index + 1;
            let entry = table[index];
            if !entry.is_present() {
                continue;
            }
            if level > 2 {
                free_under(phys_to_table_ref(entry.phys_addr()), 0..512, level - 1);
            }
            free_table(entry.phys_addr());
        }
    }
    fn free_table(table: PhysAddr) {
        let freed = buddy::free_pages(Frame::containing(table), 0);
        debug_assert!(freed.is_ok(), "a page table was freed twice");
    }
    if shadow != 0 {
        let root = PhysAddr::new(shadow);
        // The low half belongs to the program, and the last entry to everybody.
        free_under(phys_to_table_ref(root), 256..IMAGE, 4);
        free_table(root);
    }
}

/// Gives a thread the memory of its program as it is now in `source_pml4_phys`. The lower levels are the same
/// tables: only a new entry of the first level needs this.
///
/// # Safety
/// `source_pml4_phys` and `user_pml4_phys` point to valid PML4s (ring0).
#[inline]
pub unsafe fn sync_user_region_to_shadow(source_pml4_phys: PhysAddr, user_pml4_phys: PhysAddr) {
    if source_pml4_phys.as_u64() == 0 || user_pml4_phys.as_u64() == 0 || source_pml4_phys == user_pml4_phys {
        return;
    }
    let source_pml4 = phys_to_table_ref(source_pml4_phys);
    let user_pml4 = phys_to_table_mut(user_pml4_phys);
    user_pml4.copy_user_half(source_pml4);
}

/// The same for the page of `address`, that a thread has just asked for: only its entry can be new.
///
/// # Safety
/// The same.
#[inline]
pub unsafe fn sync_user_page_to_shadow(source_pml4_phys: PhysAddr, user_pml4_phys: PhysAddr, address: u64) {
    phys_to_table_mut(user_pml4_phys).copy_user_entry(phys_to_table_ref(source_pml4_phys), address);
}

const TABLE_FLAGS: u64 = PageTableEntry::FLAG_PRESENT | PageTableEntry::FLAG_WRITABLE;

/// Place of `virt` in its table of this level.
fn index(virt: u64, level: usize) -> usize {
    (virt >> (12 + 9 * (level - 1)) & 0x1FF) as usize
}

/// The end of a stack: what an entry pushes before it changes table.
fn last_page(top: u64) -> (u64, usize) {
    (top - PAGE_SIZE as u64, PAGE_SIZE)
}

/// Every page of `size` bytes from `start`, as the kernel has them, under `table`, which is of level `level`.
unsafe fn map_range(
    table: &mut PageTable,
    level: usize,
    start: u64,
    size: usize,
    writable: bool,
    executable: bool,
) -> Result<(), AllocError> {
    let first = start & !(PAGE_SIZE as u64 - 1);
    for virt in (first..start + size as u64).step_by(PAGE_SIZE) {
        let phys = kernel_virt_to_phys(KERNEL_AS.pml4_phys(), virt).ok_or(AllocError::InvalidParams)?;
        let mut pages = &mut *(table as *mut PageTable);
        for level in (2..=level).rev() {
            let entry = &mut pages[index(virt, level)];
            if !entry.is_present() {
                *entry = PageTableEntry::from_raw(buddy::alloc_page(AllocFlags::ZEROED)?.start_address().as_u64() | TABLE_FLAGS);
            }
            pages = phys_to_table_mut(entry.phys_addr());
        }
        let mut rights = PageTableEntry::FLAG_PRESENT | PageTableEntry::FLAG_GLOBAL;
        rights |= if writable { PageTableEntry::FLAG_WRITABLE } else { 0 };
        rights |= if executable { 0 } else { PageTableEntry::FLAG_NO_EXECUTE };
        pages[index(virt, 1)] = PageTableEntry::from_raw(phys.as_u64() | rights);
    }
    Ok(())
}

unsafe fn kernel_virt_to_phys(kernel_pml4_phys: PhysAddr, virt: u64) -> Option<PhysAddr> {
    let (pml4_i, pdpt_i, pd_i, pt_i) = (index(virt, 4), index(virt, 3), index(virt, 2), index(virt, 1));
    let kernel_pml4 = phys_to_table_ref(kernel_pml4_phys);
    let pml4e = kernel_pml4[pml4_i];
    if !pml4e.is_present() {
        return None;
    }

    let pdpt = phys_to_table_ref(pml4e.phys_addr());
    let pdpte = pdpt[pdpt_i];
    if !pdpte.is_present() {
        return None;
    }
    if pdpte.is_huge() {
        let offset = virt & ((1u64 << 30) - 1);
        return Some(PhysAddr::new(pdpte.phys_addr().as_u64() + offset));
    }

    let pd = phys_to_table_ref(pdpte.phys_addr());
    let pde = pd[pd_i];
    if !pde.is_present() {
        return None;
    }
    if pde.is_huge() {
        let offset = virt & ((1u64 << 21) - 1);
        return Some(PhysAddr::new(pde.phys_addr().as_u64() + offset));
    }

    let pt = phys_to_table_ref(pde.phys_addr());
    let pte = pt[pt_i];
    if !pte.is_present() {
        return None;
    }
    Some(PhysAddr::new(
        pte.phys_addr().as_u64() + (virt & (PAGE_SIZE as u64 - 1)),
    ))
}
