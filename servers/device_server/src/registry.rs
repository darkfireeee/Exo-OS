//! Bounded PCI device registry for `device_server` (no heap allocation).

use exo_syscall_abi as syscall;

use crate::protocol::{DEVICE_REG_FLAG_SET_TOPOLOGY, DEVICE_REG_VALID_FLAGS};

pub const MAX_PCI_DEVICES: usize = 128;

#[derive(Clone, Copy)]
struct DeviceRecord {
    active: bool,
    phys_base: u64,
    size: u64,
    bdf_raw: u32,
    parent_bdf_raw: u32,
    vendor_device: u32,
    class_code: u32,
    owner_pid: u32,
    flags: u32,
}

impl DeviceRecord {
    const fn empty() -> Self {
        Self {
            active: false,
            phys_base: 0,
            size: 0,
            bdf_raw: 0,
            parent_bdf_raw: 0,
            vendor_device: 0,
            class_code: 0,
            owner_pid: 0,
            flags: 0,
        }
    }
}

/// Parameters for registering or updating a PCI device record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceRegistration {
    pub phys_base: u64,
    pub size: u64,
    pub bdf_raw: u32,
    pub parent_bdf_raw: u32,
    pub vendor_device: u32,
    pub class_code: u32,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceSnapshot {
    pub phys_base: u64,
    pub size: u64,
    pub bdf_raw: u32,
    pub parent_bdf_raw: u32,
    pub vendor_device: u32,
    pub class_code: u32,
    pub owner_pid: u32,
    pub flags: u32,
}

pub struct PciRegistry {
    devices: [DeviceRecord; MAX_PCI_DEVICES],
}

#[inline]
fn ranges_overlap(base_a: u64, size_a: u64, base_b: u64, size_b: u64) -> bool {
    let Some(end_a) = base_a.checked_add(size_a) else {
        return true;
    };
    let Some(end_b) = base_b.checked_add(size_b) else {
        return true;
    };
    !(end_a <= base_b || end_b <= base_a)
}

impl PciRegistry {
    pub const fn new() -> Self {
        Self {
            devices: [DeviceRecord::empty(); MAX_PCI_DEVICES],
        }
    }

    /// Pre-validates a registration request without mutating state so the caller
    /// can gate kernel side effects (`SYS_PCI_SET_TOPOLOGY`) on registry validity.
    pub fn can_register_device(
        &self,
        phys_base: u64,
        size: u64,
        bdf_raw: u32,
        parent_bdf_raw: u32,
        flags: u32,
    ) -> Result<(), i64> {
        if phys_base == 0 || size == 0 || phys_base.checked_add(size).is_none() {
            return Err(syscall::EINVAL);
        }
        if (flags & !DEVICE_REG_VALID_FLAGS) != 0 {
            return Err(syscall::EINVAL);
        }
        if (flags & DEVICE_REG_FLAG_SET_TOPOLOGY) != 0 && parent_bdf_raw == bdf_raw {
            return Err(syscall::EINVAL);
        }

        // Prevent physical MMIO BAR aliasing across distinct PCI BDFs.
        for device in &self.devices {
            if device.active
                && device.bdf_raw != bdf_raw
                && ranges_overlap(device.phys_base, device.size, phys_base, size)
            {
                return Err(syscall::EBUSY);
            }
        }

        if let Some(idx) = self
            .devices
            .iter()
            .position(|device| device.active && device.bdf_raw == bdf_raw)
        {
            // Refuse to mutate an actively claimed device under a running driver.
            if self.devices[idx].owner_pid != 0 {
                return Err(syscall::EBUSY);
            }
            return Ok(());
        }

        if self.devices.iter().any(|device| !device.active) {
            Ok(())
        } else {
            Err(syscall::ENOSPC)
        }
    }

    pub fn register_device(&mut self, reg: &DeviceRegistration) -> Result<DeviceSnapshot, i64> {
        self.can_register_device(
            reg.phys_base,
            reg.size,
            reg.bdf_raw,
            reg.parent_bdf_raw,
            reg.flags,
        )?;

        if let Some(idx) = self
            .devices
            .iter()
            .position(|device| device.active && device.bdf_raw == reg.bdf_raw)
        {
            self.devices[idx] = DeviceRecord {
                active: true,
                phys_base: reg.phys_base,
                size: reg.size,
                bdf_raw: reg.bdf_raw,
                parent_bdf_raw: reg.parent_bdf_raw,
                vendor_device: reg.vendor_device,
                class_code: reg.class_code,
                owner_pid: 0,
                flags: reg.flags,
            };
            return Ok(self.snapshot(idx));
        }

        let Some(idx) = self.devices.iter().position(|device| !device.active) else {
            return Err(syscall::ENOSPC);
        };

        self.devices[idx] = DeviceRecord {
            active: true,
            phys_base: reg.phys_base,
            size: reg.size,
            bdf_raw: reg.bdf_raw,
            parent_bdf_raw: reg.parent_bdf_raw,
            vendor_device: reg.vendor_device,
            class_code: reg.class_code,
            owner_pid: 0,
            flags: reg.flags,
        };
        Ok(self.snapshot(idx))
    }

    pub fn assign_owner(&mut self, owner_pid: u32, bdf_raw: u32) -> Result<DeviceSnapshot, i64> {
        if owner_pid == 0 {
            return Err(syscall::EINVAL);
        }
        let Some(idx) = self
            .devices
            .iter()
            .position(|device| device.active && device.bdf_raw == bdf_raw)
        else {
            return Err(syscall::ENOENT);
        };
        if self.devices[idx].owner_pid != 0 {
            return Err(syscall::EBUSY);
        }
        self.devices[idx].owner_pid = owner_pid;
        Ok(self.snapshot(idx))
    }

    /// Releases every device currently owned by `owner_pid`, recording released BDFs
    /// into `out_bdfs`. Returns `(released_count, first_released_snapshot)`.
    pub fn release_all_for_owner(
        &mut self,
        owner_pid: u32,
        out_bdfs: &mut [u32],
    ) -> (usize, Option<DeviceSnapshot>) {
        if owner_pid == 0 {
            return (0, None);
        }
        let mut count = 0usize;
        let mut first = None;
        for idx in 0..MAX_PCI_DEVICES {
            if self.devices[idx].active && self.devices[idx].owner_pid == owner_pid {
                self.devices[idx].owner_pid = 0;
                let snap = self.snapshot(idx);
                if first.is_none() {
                    first = Some(snap);
                }
                if count < out_bdfs.len() {
                    out_bdfs[count] = snap.bdf_raw;
                }
                count += 1;
            }
        }
        (count, first)
    }

    /// Releases all devices owned by `owner_pid` and returns the first released snapshot.
    pub fn release_owner(&mut self, owner_pid: u32) -> Option<DeviceSnapshot> {
        let mut scratch = [0u32; 1];
        let (_, first) = self.release_all_for_owner(owner_pid, &mut scratch);
        first
    }

    pub fn snapshot_by_bdf(&self, bdf_raw: u32) -> Option<DeviceSnapshot> {
        let idx = self
            .devices
            .iter()
            .position(|device| device.active && device.bdf_raw == bdf_raw)?;
        Some(self.snapshot(idx))
    }

    pub fn bdf_of_owner(&self, owner_pid: u32) -> Option<u32> {
        if owner_pid == 0 {
            return None;
        }
        self.devices
            .iter()
            .find(|device| device.active && device.owner_pid == owner_pid)
            .map(|device| device.bdf_raw)
    }

    pub fn owns_any(&self, owner_pid: u32) -> bool {
        self.bdf_of_owner(owner_pid).is_some()
    }

    pub fn owned_count(&self, owner_pid: u32) -> usize {
        if owner_pid == 0 {
            return 0;
        }
        self.devices
            .iter()
            .filter(|device| device.active && device.owner_pid == owner_pid)
            .count()
    }

    /// Returns `(registered_devices, claimed_devices)`.
    pub fn counts(&self) -> (u32, u32) {
        let mut registered = 0u32;
        let mut claimed = 0u32;
        for device in &self.devices {
            if device.active {
                registered += 1;
                if device.owner_pid != 0 {
                    claimed += 1;
                }
            }
        }
        (registered, claimed)
    }

    fn snapshot(&self, idx: usize) -> DeviceSnapshot {
        let device = self.devices[idx];
        DeviceSnapshot {
            phys_base: device.phys_base,
            size: device.size,
            bdf_raw: device.bdf_raw,
            parent_bdf_raw: device.parent_bdf_raw,
            vendor_device: device.vendor_device,
            class_code: device.class_code,
            owner_pid: device.owner_pid,
            flags: device.flags,
        }
    }
}

impl Default for PciRegistry {
    fn default() -> Self {
        Self::new()
    }
}
