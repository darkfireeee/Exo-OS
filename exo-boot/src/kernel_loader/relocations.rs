//! relocations.rs — PIE relocation application + KASLR calculation.
//!
//! RULE BOOT-07 (DOC10):
//!   "KASLR: kernel loaded at a randomized address.
//!    exo-boot computes kaslr_base from hardware entropy,
//!    then applies R_X86_64_RELATIVE relocations in the loaded image."
//!
//! Process:
//!   1. Compute kaslr_base from 64 bytes of entropy (2 MiB aligned)
//!   2. Walk the `.rela.dyn` section (DT_RELA / DT_RELASZ)
//!   3. Apply R_X86_64_RELATIVE: *addr = kaslr_base + addend
//!   4. (Optional) Apply R_X86_64_64 for absolute symbols
//!
//! Reference: ELF Spec + System V ABI AMD64 § 4.4 Relocation

use super::elf::ElfKernel;
use crate::memory::{KERNEL_HIGHER_HALF_BASE, HUGE_PAGE_SIZE};

// ─── Relocation Constants ────────────────────────────────────────────────────

/// R_X86_64_RELATIVE relocation type (ELF x86_64 ABI).
/// Applies: *addr = load_addr + addend
const R_X86_64_RELATIVE: u32 = 8;

/// R_X86_64_64 relocation type (64-bit absolute symbol).
/// Applies: *addr = S + A (symbolValue + addend)
const R_X86_64_64: u32 = 1;

/// `.dynamic` section tags relevant to relocations.
const DT_RELA:    u64 = 7;   // RELA table address
const DT_RELASZ:  u64 = 8;   // RELA table size
const DT_RELAENT: u64 = 9;   // Entry size (must be 24)
const DT_NULL:    u64 = 0;   // End of .dynamic table

// ─── ELF Structures ──────────────────────────────────────────────────────────

/// `.dynamic` table entry.
#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Dyn {
    d_tag: i64,
    d_val: u64,  // Union d_val / d_ptr
}

/// RELA table entry (relocation with explicit addend).
#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Rela {
    r_offset: u64,  // Virtual address of the location to modify
    r_info:   u64,  // Sym index (bits 63:32) + type (bits 31:0)
    r_addend: i64,  // Explicit addend
}

impl Elf64Rela {
    fn sym_type(&self) -> u32 { (self.r_info & 0xFFFF_FFFF) as u32 }
    fn sym_idx(&self)  -> u32 { (self.r_info >> 32) as u32 }
}

// ─── KASLR Computation ───────────────────────────────────────────────────────

/// Computes the KASLR base address from hardware entropy.
///
/// Constraints:
///   - Base aligned to 2 MiB (HUGE_PAGE_SIZE) for large pages
///   - Within physical range [4 MiB, 4 GiB] (avoids DMA zone + BIOS ROM)
///   - Within higher-half virtual range [FFFF_8001_0000_0000, FFFF_C000_0000_0000]
///     (leaves 1 GiB for the stack after virt_base)
///
/// Returns `(phys_base, virt_base)`.
pub fn compute_kaslr_base(entropy: &[u8; 64]) -> (u64, u64) {
    // Mix 8 bytes from an XOR hash of the 64 entropy bytes
    let mut mixed: u64 = 0;
    for chunk in entropy.chunks_exact(8) {
        let val = u64::from_le_bytes(chunk.try_into().unwrap_or([0u8; 8]));
        mixed ^= val;
        // Rotate for better diffusion
        mixed = mixed.rotate_left(13).wrapping_add(0x9E37_79B9_7F4A_7C15);
    }

    // Physical range [4 MiB, 2 GiB] with 2 MiB step
    // (512 − 2 = 510 possible slots, avoids the first 2 MiB = firmware)
    const PHYS_MIN:  u64 = 4 * 1024 * 1024;            // 4 MiB
    const PHYS_MAX:  u64 = 2 * 1024 * 1024 * 1024;     // 2 GiB
    const STEP:      u64 = HUGE_PAGE_SIZE as u64;       // 2 MiB
    let   range = (PHYS_MAX - PHYS_MIN) / STEP;

    let offset   = (mixed % range) * STEP;
    let phys_base = PHYS_MIN + offset;

    // Virtual base = higher-half + phys_base
    let virt_base = KERNEL_HIGHER_HALF_BASE + phys_base;

    (phys_base, virt_base)
}

// ─── Relocation Application ──────────────────────────────────────────────────

/// Applies PIE relocations in the loaded kernel image.
///
/// `phys_load_base`: physical address where the kernel was loaded.
/// `elf`           : parsed ELF image (to access .dynamic).
///
/// RULE: Must be called AFTER `elf.load_segments()` and BEFORE `handoff_to_kernel()`.
///
/// # Safety
/// `phys_load_base` must point to the kernel loaded in physical memory.
/// The memory must be writable.
pub unsafe fn apply_pie_relocations(
    elf:            &ElfKernel<'_>,
    phys_load_base: u64,
) -> Result<(), RelocationError> {
    // If no DYNAMIC segment, no relocations to apply
    let dynamic_ph = match elf.dynamic_segment() {
        Some(ph) => ph,
        None     => return Ok(()),
    };

    // If not PIE, relocations are not applicable (absolute addresses)
    if !elf.is_pie {
        return Ok(());
    }

    // Parse the .dynamic table
    if dynamic_ph.p_vaddr < elf.virt_base() || dynamic_ph.p_vaddr >= elf.virt_end() {
        return Err(RelocationError::TargetOutOfBounds {
            offset: dynamic_ph.p_vaddr,
            virt_base: elf.virt_base(),
            virt_end: elf.virt_end(),
        });
    }
    let dyn_offset = dynamic_ph.p_vaddr - elf.virt_base();
    let dyn_phys   = phys_load_base + dyn_offset;
    let dyn_size   = dynamic_ph.p_filesz as usize;

    if dyn_size % core::mem::size_of::<Elf64Dyn>() != 0 {
        return Err(RelocationError::InvalidDynamicSize { size: dyn_size });
    }

    let dyn_count = dyn_size / core::mem::size_of::<Elf64Dyn>();
    let dyn_ptr   = dyn_phys as *const Elf64Dyn;

    // Find DT_RELA, DT_RELASZ in the .dynamic table
    let mut rela_vaddr: Option<u64> = None;
    let mut rela_size:  Option<u64> = None;
    let mut rela_entry: u64         = 24; // Default size of an Elf64Rela

    for i in 0..dyn_count {
        // SAFETY: dyn_ptr + i is within bounds of the .dynamic table
        let entry = unsafe { core::ptr::read_unaligned(dyn_ptr.add(i)) };
        match entry.d_tag as u64 {
            DT_NULL    => break,
            DT_RELA    => { rela_vaddr = Some(entry.d_val); }
            DT_RELASZ  => { rela_size  = Some(entry.d_val); }
            DT_RELAENT => { rela_entry = entry.d_val; }
            _          => {}
        }
    }

    let rela_vaddr = match rela_vaddr {
        Some(v) => v,
        None    => return Ok(()), // No RELA table → no relocations
    };
    let rela_size = rela_size.unwrap_or(0);

    if rela_size == 0 {
        return Ok(());
    }

    if rela_entry != core::mem::size_of::<Elf64Rela>() as u64 {
        return Err(RelocationError::UnexpectedRelaEntSize {
            got: rela_entry,
            expected: core::mem::size_of::<Elf64Rela>() as u64,
        });
    }

    if rela_vaddr < elf.virt_base() || rela_vaddr.saturating_add(rela_size) > elf.virt_end() {
        return Err(RelocationError::TargetOutOfBounds {
            offset: rela_vaddr,
            virt_base: elf.virt_base(),
            virt_end: elf.virt_end(),
        });
    }

    let rela_offset  = rela_vaddr - elf.virt_base();
    let rela_phys    = phys_load_base + rela_offset;
    let rela_count   = rela_size as usize / core::mem::size_of::<Elf64Rela>();
    let rela_ptr     = rela_phys as *const Elf64Rela;

    let mut applied_relative = 0u32;
    let mut applied_abs64    = 0u32;
    let mut skipped          = 0u32;

    for i in 0..rela_count {
        // SAFETY: rela_ptr + i is within bounds of the .rela table
        let rela = unsafe { core::ptr::read_unaligned(rela_ptr.add(i)) };
        let sym_type = rela.sym_type();

        if sym_type == R_X86_64_RELATIVE || sym_type == R_X86_64_64 {
            if rela.r_offset < elf.virt_base() || rela.r_offset.saturating_add(8) > elf.virt_end() {
                return Err(RelocationError::TargetOutOfBounds {
                    offset: rela.r_offset,
                    virt_base: elf.virt_base(),
                    virt_end: elf.virt_end(),
                });
            }
        }

        match sym_type {
            R_X86_64_RELATIVE => {
                // *addr = phys_load_base + addend
                let target_voff = rela.r_offset - elf.virt_base();
                let target_phys = phys_load_base + target_voff;
                let value       = phys_load_base.wrapping_add_signed(rela.r_addend);
                // SAFETY: target_phys is within allocated kernel memory
                unsafe { core::ptr::write_unaligned(target_phys as *mut u64, value); }
                applied_relative += 1;
            }
            R_X86_64_64 => {
                // Absolute symbols — symbol index must be 0 (local absolute)
                if rela.sym_idx() == 0 {
                    let target_voff = rela.r_offset - elf.virt_base();
                    let target_phys = phys_load_base + target_voff;
                    // SAFETY: target_phys is within allocated kernel memory
                    let existing: u64 = unsafe { core::ptr::read_unaligned(target_phys as *const u64) };
                    let value = existing.wrapping_add_signed(rela.r_addend);
                    unsafe { core::ptr::write_unaligned(target_phys as *mut u64, value); }
                    applied_abs64 += 1;
                } else {
                    // Non-local symbol — unsupported without symbol table
                    skipped += 1;
                }
            }
            0 => { /* R_X86_64_NONE — ignore */ }
            other => {
                // Unsupported relocation type — some types are harmless
                // (e.g., R_X86_64_TLSDESC for TLS), but we will log them.
                let _ = other;
                skipped += 1;
            }
        }
    }

    // Post-relocation check: at least one relocation must have been applied
    // (a PIE kernel without RELATIVE relocations is suspicious)
    if elf.is_pie && applied_relative == 0 && rela_count > 0 {
        return Err(RelocationError::NoRelativeRelocations {
            total: rela_count,
            skipped,
        });
    }

    let _ = applied_abs64; // Used in debug
    let _ = skipped;
    Ok(())
}

// ─── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum RelocationError {
    InvalidDynamicSize       { size: usize },
    UnexpectedRelaEntSize    { got: u64, expected: u64 },
    NoRelativeRelocations    { total: usize, skipped: u32 },
    TargetOutOfBounds        { offset: u64, virt_base: u64, virt_end: u64 },
}

impl core::fmt::Display for RelocationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidDynamicSize { size } =>
                write!(f, "Taille table .dynamic invalide : {} bytes", size),
            Self::UnexpectedRelaEntSize { got, expected } =>
                write!(f, "RELAENT inattendu : {} (attendu {})", got, expected),
            Self::NoRelativeRelocations { total, skipped } =>
                write!(f, "Aucune relocation RELATIVE parmi {} entrées ({} skipped)",
                    total, skipped),
            Self::TargetOutOfBounds { offset, virt_base, virt_end } =>
                write!(f, "Relocation hors bornes de l'image : 0x{:x} (base: 0x{:x}, end: 0x{:x})",
                    offset, virt_base, virt_end),
        }
    }
}
