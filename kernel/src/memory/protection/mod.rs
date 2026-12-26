// kernel/src/memory/protection/mod.rs
//
// Protection module — NX / SMEP / SMAP / UMIP / PKU.
//
// Initialization order on each CPU:
//   1. nx::init()     — EFER.NXE
//   2. smep::init()   — CR4.SMEP
//   3. smap::init()   — CR4.SMAP + initial CLAC
//   4. umip::init()   — CR4.UMIP
//   5. pku::init()    — CR4.PKE + initial PKRU
//
// Layer 0: no imports of scheduler/process/ipc/fs.

pub mod nx;
pub mod pku;
pub mod smap;
pub mod smep;
pub mod umip;

// NX re-exports

// SMEP re-exports

// SMAP re-exports

// UMIP re-exports

// PKU re-exports

/// Initializes all protection subsystems on current CPU.
///
/// Must be called on BSP + each AP, after activation of NX page tables.
///
/// # Safety
/// CPL 0. Interrupts disabled recommended for full sequence.
pub unsafe fn init() {
    nx::init();
    smep::init();
    smap::init();
    umip::init();
    pku::init();
    // A program must not give itself a GS base in the upper half with `wrgsbase`: the entry of an NMI
    // knows by its sign whose base it is. A firmware could have left the instruction allowed.
    const CR4_FSGSBASE: u64 = 1 << 16;
    let cr4 = crate::arch::x86_64::read_cr4();
    if cr4 & CR4_FSGSBASE != 0 {
        crate::arch::x86_64::write_cr4(cr4 & !CR4_FSGSBASE);
    }
}
