//! # syscall/table/drivers.rs — Hardware driver GI-03 handlers (DMA, PCI, IRQ, MSI, MMIO)

mod arguments;
mod framebuffer;
mod irq;
mod memory;
mod pci;
mod policy;
#[cfg(test)]
mod tests;

pub use framebuffer::sys_framebuffer_info;
pub use irq::{sys_irq_ack, sys_irq_register, sys_msi_alloc, sys_msi_config, sys_msi_free};
pub use memory::{
    sys_dma_alloc, sys_dma_free, sys_dma_map, sys_dma_sync, sys_dma_unmap, sys_ioport_read,
    sys_ioport_write, sys_mmio_map, sys_mmio_unmap,
};
pub use pci::{
    sys_pci_bus_master, sys_pci_cfg_read, sys_pci_cfg_write, sys_pci_claim, sys_pci_find_device,
    sys_pci_set_topology,
};

pub use exo_wire::display::FramebufferInfoWire;
