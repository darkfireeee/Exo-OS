//! Unit tests.

use crate::memory::dma::core::types::DmaMapFlags;

use super::memory::alloc_flags_from_dma_flags;
use crate::memory::core::ZoneType;

#[test]
fn the_memory_of_a_driver_is_always_below_4_gib() {
    for flags in [DmaMapFlags::NONE, DmaMapFlags::DMA32, DmaMapFlags::CONTIGUOUS, DmaMapFlags(!DmaMapFlags::DMA16.0)] {
        assert_eq!(alloc_flags_from_dma_flags(flags).required_zone(), ZoneType::Dma32);
    }
    assert_eq!(alloc_flags_from_dma_flags(DmaMapFlags::DMA16).required_zone(), ZoneType::Dma);
}

/// A driver only gives to its device the memory of its own program: the upper half is that of the kernel.
#[test]
fn a_device_never_gets_an_address_of_the_kernel() {
    use super::map::user_pages;
    for (vaddr, size) in [(0xFFFF_C000_0000_0000, 4096), (0x7FFF_FFFF_F000, 8192), (usize::MAX - 10, 4096), (0, 4096)] {
        assert!(user_pages(vaddr, size).is_err(), "{vaddr:#x} + {size}");
    }
    assert_eq!(user_pages(0x40_0000, 4096), Ok((0x40_0000, 1)));
    // A buffer that does not start at a page has one more.
    assert_eq!(user_pages(0x40_0F00, 4096), Ok((0x40_0000, 2)));
}

/// A size is checked before anything is reserved for it.
#[test]
fn a_size_without_measure_is_refused() {
    use crate::memory::dma::core::types::{DmaDirection, DmaError, IommuDomainId};
    for size in [1 << 50, usize::MAX, super::map::MAX_DMA_BYTES + 1] {
        let answer = super::map::sys_dma_map(1, 0x40_0000, size, DmaDirection::ToDevice, IommuDomainId(1));
        assert_eq!(answer.map(|_| ()), Err(DmaError::InvalidParams), "map {size:#x}");
        let answer = super::memory::sys_dma_alloc_for_pid(1, size, DmaDirection::ToDevice, DmaMapFlags::NONE, IommuDomainId(1));
        assert_eq!(answer.map(|_| ()), Err(DmaError::InvalidParams), "alloc {size:#x}");
    }
}
