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
