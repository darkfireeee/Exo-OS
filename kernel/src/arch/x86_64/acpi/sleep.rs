//! # arch/x86_64/acpi/sleep.rs — How this machine is switched off
//!
//! The firmware says in its tables which registers to write (FADT), and which value means "off"
//! (`_S5_`, in the DSDT). That value changes from one machine to another: 0 in QEMU, often 7 on PCs.
//!
//! The DSDT is a program, that the kernel does not run: `_S5_` is a constant, found by its name.
//! `_PTS`, that a few machines want to be called before, is not.

use alloc::vec::Vec;
use spin::Once;

use super::parser::{acpi_phys_accessible, acpi_phys_ptr, acpi_read_unaligned};

const HEADER: usize = 36;
const MAX_DSDT: usize = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerOff {
    /// `PM1a_CNT` and `PM1b_CNT`, with the sleep type to write in each. The second may be absent.
    pub control: [(u16, u8); 2],
    /// Port and value that give the power registers to the system.
    pub enable: Option<(u16, u8)>,
}

static POWER_OFF: Once<PowerOff> = Once::new();

/// What the firmware says, `None` if it does not.
pub fn power_off() -> Option<PowerOff> {
    POWER_OFF.get().copied()
}

/// Reads the tables, once the whole memory can be read.
pub fn init(fadt_phys: u64) {
    let read32 = |offset: u64| acpi_read_unaligned::<u32>(fadt_phys + offset).unwrap_or(0);
    if fadt_phys == 0 {
        return;
    }
    let length = read32(4) as usize;
    let dsdt_64 = if length >= 148 { acpi_read_unaligned::<u64>(fadt_phys + 140).unwrap_or(0) } else { 0 };
    let dsdt = if dsdt_64 != 0 { dsdt_64 } else { read32(40) as u64 };
    let Some(types) = table(dsdt, b"DSDT").and_then(|aml| sleep_types(&aml)) else {
        return;
    };
    let port = |offset| u16::try_from(read32(offset)).unwrap_or(0);
    let enable = acpi_read_unaligned::<u8>(fadt_phys + 52).unwrap_or(0);
    let found = PowerOff {
        control: [(port(64), types[0]), (port(68), types[1])],
        enable: Some((port(48), enable)).filter(|&(port, value)| port != 0 && value != 0),
    };
    if found.control[0].0 != 0 {
        POWER_OFF.call_once(|| found);
    }
}

/// What follows the header of a table, if its sum is right.
fn table(phys: u64, signature: &[u8; 4]) -> Option<Vec<u8>> {
    let length = acpi_read_unaligned::<u32>(phys.checked_add(4)?)? as usize;
    if acpi_read_unaligned::<[u8; 4]>(phys)? != *signature || !(HEADER..=MAX_DSDT).contains(&length) || !acpi_phys_accessible(phys, length) {
        return None;
    }
    let start = acpi_phys_ptr::<u8>(phys)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).ok()?;
    // SAFETY: the `length` bytes from `start` are memory that the kernel maps, checked above.
    bytes.extend((0..length).map(|i| unsafe { start.add(i).read_volatile() }));
    let sum = bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    bytes.drain(..HEADER);
    (sum == 0).then_some(bytes)
}

/// Finds `Name (_S5_, Package () { a, b, … })` and gives `a` and `b`.
fn sleep_types(aml: &[u8]) -> Option<[u8; 2]> {
    const NAME: u8 = 0x08;
    const PACKAGE: u8 = 0x12;
    let at = |i: usize| aml.get(i).copied();
    let start = aml.windows(4).enumerate().find_map(|(i, name)| {
        let is_name = i >= 1 && aml[i - 1] == NAME || i >= 2 && aml[i - 1] == b'\\' && aml[i - 2] == NAME;
        (name == b"_S5_" && is_name && at(i + 4) == Some(PACKAGE)).then_some(i + 5)
    })?;
    // The size takes one to four bytes: the two high bits of the first tell how many follow.
    let mut next = start + 1 + (at(start)? >> 6) as usize;
    let count = at(next)?;
    next += 1;
    let mut types = [0; 2];
    for (i, kind) in types.iter_mut().enumerate() {
        if i >= count as usize {
            break;
        }
        let (value, size) = match at(next)? {
            small @ 0..=1 => (small, 1),
            0x0A => (at(next + 1)?, 2),
            0x0B => (at(next + 1)?, 3),
            0x0C => (at(next + 1)?, 5),
            _ => return None,
        };
        if value > 7 {
            return None;
        }
        *kind = value;
        next += size;
    }
    (count != 0).then_some(types)
}

#[cfg(test)]
mod tests {
    use super::sleep_types;

    #[test]
    fn sleep_types_of_known_machines() {
        // QEMU: Package (4) { 0, 0, 0, 0 }.
        assert_eq!(sleep_types(b"\x10\x08_S5_\x12\x06\x04\x00\x00\x00\x00"), Some([0, 0]));
        // Intel PCs: Name (\_S5, Package (4) { 7, 0, 0, 0 }).
        assert_eq!(sleep_types(b"\x08\\_S5_\x12\x07\x04\x0A\x07\x00\x00\x00"), Some([7, 0]));
        // AMD: { 5, 5, 0, 0 }, and a size on two bytes.
        assert_eq!(sleep_types(b"zz\x08_S5_\x12\x48\x00\x04\x0A\x05\x0A\x05\x00\x00"), Some([5, 5]));
        // One value only.
        assert_eq!(sleep_types(b"\x08_S5_\x12\x04\x01\x0A\x05"), Some([5, 0]));
        // The name used elsewhere, before the right one.
        assert_eq!(sleep_types(b"\x70_S5_\x12\x08_S5_\x12\x06\x02\x01\x01"), Some([1, 1]));
    }

    #[test]
    fn broken_tables_give_nothing() {
        let good = b"\x08_S5_\x12\x07\x04\x0A\x07\x0A\x07";
        for length in 0..good.len() {
            assert_eq!(sleep_types(&good[..length]), None, "{length}");
        }
        for wrong in [&b"\x08_S5_\x12\x04\x00"[..], b"\x08_S5_\x12\x06\x02\x0A\x08\x00", b"\x08_S5_\x12\x06\x02\x5B\x00", b"\x08_S5_\x14\x06\x02\x00\x00"] {
            assert_eq!(sleep_types(wrong), None);
        }
        // Any byte anywhere: never a panic.
        for i in 0..good.len() {
            for byte in 0..=255 {
                let mut aml = *good;
                aml[i] = byte;
                let _ = sleep_types(&aml);
            }
        }
    }
}
