//! bios/ — Legacy BIOS path for exo-boot.
//!
//! This module handles booting on machines without UEFI (legacy BIOS, legacy VMs).
//!
//! BIOS boot architecture (see also linker/bios.ld):
//!
//!   [BIOS]
//!     └─→ MBR @ 0x7C00 (mbr.asm, 512 bytes, 16-bit real mode)
//!           └─→ Stage 2 @ 0x1000 (stage2.asm, 32-bit → 64-bit)
//!                 └─→ exoboot_main_bios() in Rust (main.rs)
//!
//! Modules:
//!   - `vga`  : 80×25 VGA text output (debug, progress display)
//!   - `disk` : Disk reading via BIOS INT 13h ext. (48-bit LBA)
//!   - `mbr`  : 512-byte MBR (stage 1, pure assembly)
//!   - `stage2`: Stage 2 real→protected→long mode transitions

pub mod disk;
pub mod vga;

// MBR and Stage2 are assembly files (mbr.asm, stage2.asm)
// integrated into the build via the assembler compilation process.
// They are not Rust modules, but their presence is documented here.

// ─── Re-export of frequently used types ───────────────────────────────────────
pub use vga::{Color, VgaWriter};
pub use disk::BiosDisk;

// ─── BIOS Entropy ─────────────────────────────────────────────────────────────

/// Collects 64 bytes of entropy in BIOS mode.
///
/// Preference order:
///   1. RDSEED (hardware entropy, available Haswell+/Excavator+)
///   2. RDRAND (hardware PRNG, available Sandy Bridge+/Bulldozer+)
///   3. TSC + heuristic diversification (weak fallback)
///
/// WARNING: The TSC fallback produces INSUFFICIENT entropy
/// for effective KASLR against adversaries controlling boot timing.
/// It is used only as a last resort.
pub fn collect_entropy_bios() -> [u8; 64] {
    // Try RDSEED first (best hardware entropy source)
    if let Some(buf) = collect_via_rdseed(64) {
        return buf;
    }
    // Fallback to RDRAND
    if let Some(buf) = collect_via_rdrand_bios(64) {
        return buf;
    }
    // Last resort: TSC
    collect_via_tsc_bios(64)
}

/// Collects entropy via RDSEED (x86 True Random Number Generator).
///
/// RDSEED extracts directly from the hardware entropy source
/// (unlike RDRAND which is a CSPRNG seeded from the HW source).
///
/// RDSEED availability is checked via CPUID.
fn collect_via_rdseed(count: usize) -> Option<[u8; 64]> {
    if !cpu_has_rdseed() { return None; }

    let mut buf = [0u8; 64];
    let mut i = 0usize;

    while i < count {
        let to_fill = (count - i).min(8);
        match rdseed_u64() {
            Some(val) => {
                buf[i..i + to_fill].copy_from_slice(&val.to_le_bytes()[..to_fill]);
                i += to_fill;
            }
            None => return None,
        }
    }
    Some(buf)
}

fn rdseed_u64() -> Option<u64> {
    // RDSEED may be "busy" — retry up to 512 times per Intel documentation
    for _ in 0..512 {
        let (val, carry): (u64, u8);
        // SAFETY: RDSEED is available if cpu_has_rdseed() == true.
        unsafe {
            core::arch::asm!(
                "rdseed {val}",
                "setc {carry}",
                val   = out(reg) val,
                carry = out(reg_byte) carry,
                options(nomem, nostack)
            );
        }
        if carry != 0 { return Some(val); }
        unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
    }
    None
}

fn cpu_has_rdseed() -> bool {
    // CPUID Leaf 7, Sub-leaf 0, EBX[18] = RDSEED
    let ebx: u32;
    // SAFETY: CPUID is always safe in x86_64 long mode.
    // Must save/restore rbx via push/pop because LLVM reserves this register.
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "mov {ebx:e}, ebx",
            "pop rbx",
            inout("eax") 7u32 => _,
            inout("ecx") 0u32 => _,
            ebx = out(reg) ebx,
            out("edx") _,
            options(nomem, nostack, preserves_flags)
        );
    }
    (ebx >> 18) & 1 == 1
}

fn collect_via_rdrand_bios(count: usize) -> Option<[u8; 64]> {
    // Check RDRAND via CPUID ECX[30]
    let ecx: u32;
    // SAFETY: CPUID is safe.
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "pop rbx",
            inout("eax") 1u32 => _,
            out("ecx") ecx,
            out("edx") _,
            options(nomem, nostack, preserves_flags)
        );
    }
    if (ecx >> 30) & 1 == 0 { return None; }

    let mut buf = [0u8; 64];
    let mut i = 0usize;
    while i < count {
        let (mut val, mut carry): (u64, u8) = (0, 0);
        let mut ok = false;
        for _ in 0..10 {
            // SAFETY: RDRAND is available if CPUID ECX[30] = 1.
            unsafe {
                core::arch::asm!(
                    "rdrand {0}",
                    "setc {1}",
                    out(reg) val,
                    out(reg_byte) carry,
                    options(nomem, nostack)
                );
            }
            if carry != 0 { ok = true; break; }
            unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
        }
        if !ok { return None; }
        let to_fill = (count - i).min(8);
        buf[i..i + to_fill].copy_from_slice(&val.to_le_bytes()[..to_fill]);
        i += to_fill;
    }
    Some(buf)
}

fn collect_via_tsc_bios(count: usize) -> [u8; 64] {
    let mut buf = [0u8; 64];
    let mut offset = 0usize;
    for chunk_idx in 0..8usize {
        let tsc: u64;
        // SAFETY: RDTSC is available in x86_64 long mode.
        unsafe {
            // cpuid(0) serializes the pipeline before rdtsc
            core::arch::asm!(
                "push rbx",
                "cpuid",
                "pop rbx",
                inout("eax") 0u32 => _,
                out("ecx") _,
                out("edx") _,
                options(nomem, nostack, preserves_flags)
            );
            let lo: u32;
            let hi: u32;
            core::arch::asm!(
                "rdtsc",
                out("eax") lo,
                out("edx") hi,
                options(nomem, nostack)
            );
            tsc = ((hi as u64) << 32) | (lo as u64);
        }
        let mixed = tsc.wrapping_mul(0x6c62272e07bb0142).wrapping_add(0x62b821756295c58d);
        let bytes = mixed.to_le_bytes();
        let to_copy = 8usize.min(count.saturating_sub(offset));
        if to_copy == 0 { break; }
        buf[offset..offset + to_copy].copy_from_slice(&bytes[..to_copy]);
        offset += to_copy;
        for _ in 0..(chunk_idx + 1) * 200 {
            // SAFETY: pause is safe.
            unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
        }
    }
    buf
}
