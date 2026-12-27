// kernel/src/scheduler/smp/affinity.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// CPU affinity — management of allowed CPU masks for each thread
// ═══════════════════════════════════════════════════════════════════════════════

use super::topology::{nr_cpus, MAX_CPUS};
use crate::scheduler::core::task::CpuId;

// ─────────────────────────────────────────────────────────────────────────────
// CpuMask — CPU mask (up to 256 CPUs across 4 × u64)
// ─────────────────────────────────────────────────────────────────────────────

const MASK_WORDS: usize = 4; // 4 × 64 = 256 bits

/// Allowed CPU mask.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuSet {
    pub(crate) bits: [u64; MASK_WORDS],
}

impl CpuSet {
    pub const EMPTY: Self = Self {
        bits: [0; MASK_WORDS],
    };
    pub const ALL: Self = Self {
        bits: [u64::MAX; MASK_WORDS],
    };

    /// Empty mask.
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    #[inline(always)]
    pub const fn new(bits: [u64; MASK_WORDS]) -> Self {
        Self { bits }
    }

    /// Mask with all active CPUs (up to `nr_cpus()`).
    pub fn full() -> Self {
        let mut m = Self::empty();
        for cpu in 0..nr_cpus().min(MAX_CPUS) {
            m.set(CpuId(cpu as u32));
        }
        m
    }

    /// Sets bit for CPU `cpu`.
    pub fn set(&mut self, cpu: CpuId) {
        let cpu = cpu.0 as usize;
        if cpu < MAX_CPUS {
            self.bits[cpu / 64] |= 1u64 << (cpu % 64);
        }
    }

    #[inline(always)]
    pub fn contains(&self, cpu: CpuId) -> bool {
        let cpu = cpu.0 as usize;
        if cpu < MAX_CPUS {
            self.bits[cpu / 64] & (1u64 << (cpu % 64)) != 0
        } else {
            false
        }
    }

    /// Intersection (bitwise AND) of two masks.
    pub fn and(&self, other: &Self) -> Self {
        let mut out = Self::empty();
        for i in 0..MASK_WORDS {
            out.bits[i] = self.bits[i] & other.bits[i];
        }
        out
    }

    /// Returns `true` if mask is empty.
    pub fn is_empty(&self) -> bool {
        self.bits.iter().all(|&w| w == 0)
    }

    /// Returns a mask with a single allowed CPU.
    pub fn single(cpu: CpuId) -> Self {
        let mut out = Self::EMPTY;
        out.set(cpu);
        out
    }
}

const _: () = assert!(
    core::mem::size_of::<CpuSet>() == 32,
    "CpuSet doit faire 32 bytes"
);
