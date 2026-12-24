use exo_syscall_abi as syscall;

pub const E1000_VENDOR_ID: u16 = 0x8086;
/// Cards with the registers and the legacy descriptors that this driver uses. QEMU emulates
/// the 82540EM and the 82574L: the others were never tried.
pub const E1000_DEVICES: &[u16] = &[
    0x100E, 0x100F, 0x1004, // 82540EM, 82545EM, 82543GC: virtual machines
    0x10D3, 0x10F6, // 82574L
    0x150C, // 82583V
    0x1502, 0x1503, // 82579
    0x153A, 0x153B, // I217
    0x155A, 0x1559, 0x15A0, 0x15A1, 0x15A2, 0x15A3, // I218
    0x156F, 0x1570, 0x15B7, 0x15B8, 0x15B9, 0x15D6, 0x15D7, 0x15D8, 0x15E3, // I219, 2015 to 2017
    0x15BB, 0x15BC, 0x15BD, 0x15BE, 0x15DF, 0x15E0, 0x15E1, 0x15E2, // I219, 2018 to 2019
    0x0D4C, 0x0D4D, 0x0D4E, 0x0D4F, 0x0D53, 0x0D55, 0x15F4, 0x15F5, 0x15F9, 0x15FA, 0x15FB, 0x15FC, // I219, 2020
    0x1A1C, 0x1A1D, 0x1A1E, 0x1A1F, 0x550A, 0x550B, 0x550C, 0x550D, // I219, 2021 to 2022
];
pub const E1000_MMIO_SIZE_FALLBACK: u64 = 128 * 1024;

#[derive(Clone, Copy)]
pub struct PciDevice {
    pub bdf_raw: u32,
    pub bar0_phys: u64,
    pub bar0_size: u64,
    pub bar0_virt: *mut u8,
    pub irq_line: u8,
}

/// The first Ethernet card of the machine that this driver knows.
fn find_card() -> Option<syscall::PciDeviceInfo> {
    const NETWORK: u64 = 2;
    const ETHERNET: u64 = 0;
    for index in 0..16u64 {
        let mut info = syscall::PciDeviceInfo::default();
        let to = &mut info as *mut syscall::PciDeviceInfo as u64;
        // SAFETY: the kernel fills `info`.
        let rc = unsafe {
            syscall::syscall6(syscall::SYS_PCI_FIND_DEVICE, E1000_VENDOR_ID as u64, 0, NETWORK, ETHERNET, index, to)
        };
        if rc < 0 {
            return None;
        }
        if E1000_DEVICES.contains(&info.device_id) {
            return Some(info);
        }
    }
    None
}

pub fn discover_and_map() -> Result<PciDevice, i64> {
    let info = find_card().ok_or(syscall::ENOENT)?;
    if info.bar0_phys == 0 || info.bar0_kind != 0 {
        return Err(syscall::ENODEV);
    }

    let bdf_raw = ((info.segment as u32) << 16)
        | ((info.bus as u32) << 8)
        | ((info.device as u32) << 3)
        | info.function as u32;
    let size = if info.bar0_size == 0 {
        E1000_MMIO_SIZE_FALLBACK
    } else {
        info.bar0_size
    };
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid <= 0 {
        return Err(syscall::EACCES);
    }

    let claim = unsafe {
        syscall::syscall5(
            syscall::SYS_PCI_CLAIM,
            info.bar0_phys,
            size,
            pid as u64,
            bdf_raw as u64,
            1,
        )
    };
    if claim < 0 {
        return Err(claim);
    }

    let mapped = unsafe { syscall::syscall2(syscall::SYS_MMIO_MAP, info.bar0_phys, size) };
    if mapped < 0 {
        return Err(mapped);
    }

    // TLA+ Invariant S24: SYS_PCI_SET_TOPOLOGY must strictly precede SYS_IRQ_REGISTER
    let _ = unsafe {
        syscall::syscall3(
            syscall::SYS_PCI_SET_TOPOLOGY,
            bdf_raw as u64,
            0,
            1,
        )
    };

    Ok(PciDevice {
        bdf_raw,
        bar0_phys: info.bar0_phys,
        bar0_size: size,
        bar0_virt: mapped as u64 as *mut u8,
        irq_line: info.irq_line,
    })
}

/// Lets the device reach memory, once it is reset: the firmware may have left it at work, and the kernel
/// stops a driver whose device goes where it may not.
pub fn start_dma() -> Result<(), i64> {
    // SAFETY: no pointer; about the device that this process has claimed.
    let rc = unsafe { syscall::syscall1(syscall::SYS_PCI_BUS_MASTER, 1) };
    if rc < 0 { Err(rc) } else { Ok(()) }
}

pub fn set_topology(bdf_raw: u32, parent_bdf_raw: u32) -> Result<(), i64> {
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_PCI_SET_TOPOLOGY,
            bdf_raw as u64,
            parent_bdf_raw as u64,
            1,
        )
    };
    if rc < 0 {
        Err(rc)
    } else {
        Ok(())
    }
}
