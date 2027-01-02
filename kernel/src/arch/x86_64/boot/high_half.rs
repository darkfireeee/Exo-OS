//! # boot/high_half.rs — Where the kernel runs
//!
//! The boot loader puts the kernel at 1 MiB of physical memory, and starts it there. [`rise`] then gives it
//! its place: the last 512 GiB of the address space, at a multiple of 2 MiB drawn at each start (about 18
//! bits). Programs have the whole low half for themselves, and cannot guess where the kernel is.
//!
//! The kernel is linked at its physical address. Its code only has relative references; `.relr.dyn` lists the
//! pointers of its data, and each of them grows by the same amount, the slide. Memory does not move: the
//! fingerprints of `.text` and `.rodata` that ExoPhoenix checks do not depend on the slide.
//!
//! The tables made here are those of the kernel for good. The code and the constants cannot be written, and
//! nothing else can be executed. What the loader had at the low addresses stays until every processor has
//! started: see [`leave_low_addresses`].

use crate::memory::core::layout::{KERNEL_REGION_SIZE, KERNEL_REGION_START};

/// The slide keeps the place in a page of 2 MiB.
const STEP: u64 = 2 << 20;
/// The image ends below 128 MiB: the linker script checks it.
const IMAGE_TABLES: usize = 64;
/// The last GiB stays empty, so that no address of the kernel is close to the end of the space.
const PLACES: u64 = KERNEL_REGION_SIZE / STEP - IMAGE_TABLES as u64 - 512;

/// The slide for a random number.
const fn slide_for(random: u64) -> u64 {
    // The numbers that a machine without a generator has are close to each other: every bit must count.
    let mixed = (random ^ random >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    let place = (mixed ^ mixed >> 31) as u128 * PLACES as u128 >> 64;
    KERNEL_REGION_START.as_u64() + place as u64 * STEP
}

/// Adds `slide` to every pointer that `list` names, in the format of `.relr.dyn`: the address of a pointer,
/// then bitmaps of which of the next 63 words are pointers too.
///
/// # Safety
/// `list` comes from the linker, for an image that is mapped where it was linked.
unsafe fn slide_pointers(list: &[u64], slide: u64) {
    let grow = |pointer: *mut u64| {
        // SAFETY: a pointer of the image, by the contract of this function.
        unsafe { pointer.write_unaligned(pointer.read_unaligned().wrapping_add(slide)) }
    };
    let mut next = core::ptr::null_mut::<u64>();
    for &entry in list {
        if entry & 1 == 0 {
            grow(entry as *mut u64);
            next = (entry as *mut u64).wrapping_add(1);
        } else {
            (0..63).filter(|bit| entry >> (bit + 1) & 1 != 0).for_each(|bit| grow(next.wrapping_add(bit)));
            next = next.wrapping_add(63);
        }
    }
}

/// Physical bounds of the parts of the image, in order.
#[derive(Clone, Copy)]
struct Image {
    start: u64,
    text: (u64, u64),
    /// Constants, with and without addresses.
    constants: (u64, u64),
    data: (u64, u64),
    payloads: (u64, u64),
    bss: (u64, u64),
    /// Inside of `bss`: the copy of the kernel.
    spare: (u64, u64),
}

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
/// Written by the processors, when they use the page.
const ACCESSED: u64 = 1 << 5;
const GLOBAL: u64 = 1 << 8;
const NO_EXECUTE: u64 = 1 << 63;

impl Image {
    /// The entry of a page of the image, 0 for a hole. The one of ExoPhoenix' shared region is a hole: the
    /// kernel reaches it through the physmap.
    fn entry(&self, phys: u64) -> u64 {
        let holds = |(start, end): (u64, u64)| (start..end).contains(&phys);
        let rights = if holds(self.text) {
            0
        } else if holds((self.start, self.text.0)) || holds(self.constants) || holds(self.payloads) || holds(self.spare) {
            NO_EXECUTE
        } else if holds(self.data) || holds(self.bss) {
            NO_EXECUTE | WRITABLE
        } else {
            return 0;
        };
        phys | rights | PRESENT | GLOBAL
    }

    /// The code and the constants: nobody writes to them, by whatever address.
    fn is_constant(&self, phys: u64) -> bool {
        self.entry(phys) & (PRESENT | WRITABLE) == PRESENT
    }
}

#[cfg(target_os = "none")]
pub use machine::{bounds, constants, leave_low_addresses, random, rise, take_used};

#[cfg(target_os = "none")]
mod machine {
    use super::*;
    use crate::arch::x86_64::cpu::msr;
    use crate::memory::core::layout::{set_kernel_slide, KERNEL_LOAD_PHYS_ADDR};
    use core::sync::atomic::{AtomicU64, Ordering};

    #[repr(C, align(4096))]
    struct Table([u64; 512]);

    static mut ROOT: Table = Table([0; 512]);
    static mut LEVEL_3: Table = Table([0; 512]);
    /// The image may lie across two GiB.
    static mut LEVEL_2: [Table; 2] = [const { Table([0; 512]) }; 2];
    static mut LEVEL_1: [Table; IMAGE_TABLES] = [const { Table([0; 512]) }; IMAGE_TABLES];

    extern "C" {
        static __text_start: u8;
        static __text_end: u8;
        static __rodata_start: u8;
        static __relro_end: u8;
        static __data_start: u8;
        static __data_end: u8;
        static __boot_payloads_start: u8;
        static __boot_payloads_end: u8;
        static __bss_start: u8;
        static __empty_start: u8;
        static __kernel_end: u8;
        static __relr_start: u64;
        static __relr_end: u64;
    }

    /// Bounds of the image, before [`rise`]: addresses are still physical.
    fn image() -> Image {
        let up = |address: u64| address.next_multiple_of(4096);
        let spare = crate::exophoenix::spare::untouched();
        Image {
            start: KERNEL_LOAD_PHYS_ADDR,
            text: (&raw const __text_start as u64, up(&raw const __text_end as u64)),
            constants: (&raw const __rodata_start as u64, up(&raw const __relro_end as u64)),
            data: (&raw const __data_start as u64, up(&raw const __data_end as u64)),
            payloads: (&raw const __boot_payloads_start as u64, up(&raw const __boot_payloads_end as u64)),
            bss: (&raw const __bss_start as u64, up(&raw const __kernel_end as u64)),
            spare: (spare.start, spare.end),
        }
    }

    /// What nobody can guess. The firmware may have a better source than the processor.
    pub fn random(magic: u32, info: u64) -> u64 {
        let mut random = crate::arch::x86_64::cpu::tsc::read_tsc();
        let has_generator = crate::arch::x86_64::cpuid(1).2 >> 30 & 1 != 0;
        if has_generator {
            // SAFETY: the processor says that it has the instruction.
            random ^= (0..10).find_map(|_| unsafe { crate::arch::x86_64::rdrand64_once() }).unwrap_or(0);
        }
        if magic == super::super::memory_map::EXOBOOT_MAGIC_U32 && info != 0 {
            // SAFETY: the boot information of exo-boot, that both loaders map at its physical address.
            random ^= unsafe { super::super::memory_map::exoboot_random(info) };
        }
        random
    }

    /// Gives the kernel its place, and returns the slide. The caller then adds it to its stack pointer, and to
    /// the address that it goes on to.
    ///
    /// # Safety
    /// Called once, by `_start64`, before anything else, at the addresses where the kernel was linked.
    pub unsafe extern "C" fn rise(magic: u32, info: u64) -> u64 {
        // SAFETY: caller's contract: nothing of the image has changed yet.
        unsafe { crate::exophoenix::spare::keep(magic, info, KERNEL_LOAD_PHYS_ADDR, &raw const __data_end as u64) };
        let (image, slide) = (image(), slide_for(random(magic, info)));
        // SAFETY: one processor, and nobody else ever has these tables.
        let (root, level_3, level_2, level_1) =
            unsafe { (&mut *&raw mut ROOT, &mut *&raw mut LEVEL_3, &mut *&raw mut LEVEL_2, &mut *&raw mut LEVEL_1) };
        let table = |table: &Table| table.0.as_ptr() as u64 | PRESENT | WRITABLE;
        let first = (slide >> 21 & 0x3_FFFF) as usize;
        for (at, pages) in level_1.iter_mut().enumerate() {
            for (page, entry) in pages.0.iter_mut().enumerate() {
                *entry = image.entry(((at * 512 + page) * 4096) as u64);
            }
            let place = first + at;
            level_2[place / 512 - first / 512].0[place % 512] = table(pages);
        }
        level_3.0[first / 512] = table(&level_2[0]);
        level_3.0[first / 512 + 1] = table(&level_2[1]);
        // SAFETY: the tables of the loader, that it maps at their physical address.
        let of_the_loader = unsafe { &*((crate::arch::x86_64::read_cr3() & 0x000F_FFFF_FFFF_F000) as *const Table) };
        // The low addresses, and the physmap.
        (root.0[0], root.0[256]) = (of_the_loader.0[0], of_the_loader.0[256]);
        root.0[511] = table(level_3);
        // SAFETY: the new tables hold everything that the old ones held. The kernel is where the linker put
        // it: its own list names its pointers.
        unsafe {
            msr::write_msr(msr::MSR_IA32_EFER, msr::read_msr(msr::MSR_IA32_EFER) | msr::EFER_NXE);
            crate::arch::x86_64::write_cr3(root.0.as_ptr() as u64);
            let (list, end) = (&raw const __relr_start, &raw const __relr_end);
            slide_pointers(core::slice::from_raw_parts(list, end.offset_from(list) as usize), slide);
        }
        set_kernel_slide(slide);
        slide
    }

    /// Where the image starts in physical memory, and what is empty when the kernel starts.
    pub struct Bounds {
        pub start: u64,
        pub empty: core::ops::Range<u64>,
    }

    /// To be called after [`rise`].
    pub fn bounds() -> Bounds {
        let slide = crate::memory::core::layout::kernel_slide();
        Bounds { start: KERNEL_LOAD_PHYS_ADDR, empty: &raw const __empty_start as u64 - slide..&raw const __kernel_end as u64 - slide }
    }

    /// Tells whether a page of physical memory holds code or constants of the kernel.
    pub fn constants() -> impl Fn(u64) -> bool {
        let slide = crate::memory::core::layout::kernel_slide();
        let mut image = image();
        // The bounds have moved with the kernel. The first one is a number.
        for (start, end) in [&mut image.text, &mut image.constants, &mut image.data, &mut image.payloads, &mut image.bss, &mut image.spare] {
            *start -= slide;
            *end -= slide;
        }
        move |phys| image.is_constant(phys)
    }

    /// Which of `count` pages of the code, 64 at most, from the page number `first` on, some processor has used since the last time that
    /// this was asked: one bit for each. The calling processor forgets where they are, and says so again when it uses them; what the
    /// others know of them is theirs to forget.
    pub fn take_used(first: usize, count: usize) -> u64 {
        let start = &raw const __text_start as u64;
        let slide = crate::memory::core::layout::kernel_slide();
        (0..count.min(64)).fold(0, |used, i| {
            let virt = start + ((first + i) * 4096) as u64;
            let page = ((virt - slide) / 4096) as usize;
            // SAFETY: a table of the image, that is there for good. The processors write this bit in the same way.
            let entry = unsafe { AtomicU64::from_ptr((&raw mut LEVEL_1).cast::<u64>().add(page)) };
            let is_used = page < IMAGE_TABLES * 512 && entry.load(Ordering::Relaxed) & ACCESSED != 0;
            if is_used {
                entry.fetch_and(!ACCESSED, Ordering::Relaxed);
            }
            crate::arch::x86_64::invlpg(virt);
            used | u64::from(is_used) << i
        })
    }

    /// The low half belongs to programs from now on: every processor has started, and the kernel has moved what
    /// it needs. A null pointer, or a physical address taken for a pointer, faults.
    pub fn leave_low_addresses() {
        use crate::memory::virt::address_space::{tlb, KERNEL_AS};
        use crate::memory::virt::page_table::phys_to_table_mut;
        // SAFETY: the table that `rise` has made. Nothing of the kernel is at these addresses any more.
        unsafe {
            phys_to_table_mut(KERNEL_AS.pml4_phys())[0].clear();
            tlb::shootdown_sync(tlb::TlbFlushType::All, crate::arch::x86_64::smp::init::smp_cpu_count());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_place_is_in_the_region_of_the_kernel() {
        let (first, end) = (KERNEL_REGION_START.as_u64(), KERNEL_REGION_START.as_u64() + (KERNEL_REGION_SIZE - 1));
        let mut seen = alloc::collections::BTreeSet::new();
        for random in (0..100_000).chain([u64::MAX, 1 << 63]) {
            let slide = slide_for(random);
            assert!(slide >= first && slide % STEP == 0 && slide + IMAGE_TABLES as u64 * STEP < end - (1 << 30) + 2);
            seen.insert(slide);
        }
        // Numbers that follow each other, as a clock gives them, go everywhere.
        assert!(seen.len() > 80_000, "{}", seen.len());
        let half = first + KERNEL_REGION_SIZE / 2;
        assert!((40_000..60_000).contains(&seen.iter().filter(|&&slide| slide < half).count()));
    }

    #[test]
    fn the_pointers_that_the_list_names_move() {
        let mut words = [100u64; 200];
        let start = words.as_mut_ptr() as u64;
        let at = |i: usize| start + i as u64 * 8;
        // 3 alone; then 4 and 66 in the first bitmap, 67 in the second; then 150.
        let list = [at(3), 1 | 1 << 1 | 1 << 63, 1 | 1 << 1, at(150)];
        // SAFETY: words of this array.
        unsafe { slide_pointers(&list, 7) };
        let moved: alloc::vec::Vec<usize> = (0..200).filter(|&i| words[i] != 100).collect();
        assert_eq!((moved, words[66]), (alloc::vec![3, 4, 66, 67, 150], 107));
    }

    #[test]
    fn nothing_can_be_written_and_executed() {
        let image = Image {
            start: 0x10_0000,
            text: (0x10_2000, 0x20_0000),
            constants: (0x20_0000, 0x21_0000),
            data: (0x21_0000, 0x22_0000),
            payloads: (0x101_0000, 0x102_0000),
            bss: (0x102_0000, 0x200_0000),
            spare: (0x103_0000, 0x104_0000),
        };
        let rights = |phys: u64| (image.entry(phys) & PRESENT != 0, image.entry(phys) & WRITABLE != 0, image.entry(phys) & NO_EXECUTE == 0);
        assert_eq!(rights(0x10_0000), (true, false, false));
        assert_eq!(rights(0x10_2000), (true, false, true));
        assert_eq!(rights(0x20_F000), (true, false, false));
        assert_eq!(rights(0x21_0000), (true, true, false));
        assert_eq!(rights(0x101_0000), (true, false, false));
        assert_eq!(rights(0x1FF_F000), (true, true, false));
        assert_eq!((rights(0x102_F000), rights(0x103_F000), rights(0x104_0000)), ((true, true, false), (true, false, false), (true, true, false)));
        // Below the kernel, in the region shared by ExoPhoenix, and after the end: nothing.
        for hole in [0, 0xF_F000, 0x22_0000, 0x100_0000, 0x200_0000] {
            assert_eq!(image.entry(hole), 0, "{hole:#x}");
        }
        assert_eq!(image.entry(0x10_3000) & 0x000F_FFFF_FFFF_F000, 0x10_3000);
        // What the map of the whole memory must not let anybody write to: neither the holes, that are memory as any other.
        let constants: alloc::vec::Vec<u64> = [0, 0x10_0000, 0x10_2000, 0x20_F000, 0x21_0000, 0x22_0000, 0x100_0000, 0x101_F000, 0x102_0000, 0x103_0000, 0x200_0000]
            .into_iter()
            .filter(|&phys| image.is_constant(phys))
            .collect();
        assert_eq!(constants, [0x10_0000, 0x10_2000, 0x20_F000, 0x101_F000, 0x103_0000]);
    }
}
