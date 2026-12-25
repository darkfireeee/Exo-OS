//! # arch/x86_64/power.rs — Real hardware & hypervisor ACPI S5 power-off and CPU reset.

use super::{acpi, disable_interrupts, halt_cpu, inb, inw, io_delay, outb, outw};

const SLEEP_TYPE: u16 = 7 << 10;
const SLEEP_ENABLE: u16 = 1 << 13;
/// The system owns the power registers.
const SCI_ENABLE: u16 = 1;

/// Switches the machine off, as its firmware says to.
#[inline(never)]
pub fn arch_poweroff() -> ! {
    disable_interrupts();
    if let Some(power) = acpi::sleep::power_off() {
        // SAFETY: ports and values that the firmware of this machine gives for this very use.
        unsafe { sleep_for_ever(&power) }
    } else {
        // SAFETY: power registers of the virtual machines whose tables could not be read. Nothing
        // runs any more that these writes could disturb.
        unsafe {
            outw(0x0604, 0x2000); // QEMU Q35
            io_delay();
            outw(0xB004, 0x2000); // QEMU i440fx / Bochs
            io_delay();
            outw(0x4004, 0x3400); // VirtualBox
            io_delay();
        }
    }
    halt_cpu()
}

/// # Safety
/// `power` comes from the tables of this machine, and every file is saved.
unsafe fn sleep_for_ever(power: &acpi::sleep::PowerOff) {
    let first = power.control[0].0;
    // SAFETY: same contract as this function.
    unsafe {
        if let Some((port, value)) = power.enable.filter(|_| inw(first) & SCI_ENABLE == 0) {
            outb(port, value);
            // The firmware answers within three seconds, at worst.
            for _ in 0..3_000 {
                if inw(first) & SCI_ENABLE != 0 {
                    break;
                }
                super::spin_delay_cycles(3_000_000);
            }
        }
        for enable in [0, SLEEP_ENABLE] {
            for (port, kind) in power.control.into_iter().filter(|control| control.0 != 0) {
                let kept = inw(port) & !(SLEEP_TYPE | SLEEP_ENABLE);
                outw(port, kept | (kind as u16) << 10 | enable);
                io_delay();
            }
        }
    }
}

/// Real hardware/hypervisor CPU reset (PCI 0xCF9 Q35 ICH9 -> i8042 0x64/0xFE -> triple-fault).
#[inline(never)]
pub fn arch_reboot() -> ! {
    disable_interrupts();
    // SAFETY: Ring 0 standard x86_64 chipset reset sequence (0xCF9 -> i8042 -> null-IDT triple fault).
    unsafe {
        // 1. PCI Reset Control Register (0xCF9 — Intel ICH9 / Q35 / modern x86_64 chipsets)
        outb(0x0CF9, 0x02);
        io_delay();
        outb(0x0CF9, 0x06); // SYS_RST + RST_CPU (hard reset)
        io_delay();
        outb(0x0CF9, 0x0E); // FULL_RST + SYS_RST + RST_CPU
        io_delay();

        // 2. Legacy PS/2 i8042 controller pulse reset line
        for _ in 0..4096 {
            let st = inb(0x0064);
            if (st & 0x01) != 0 {
                let _ = inb(0x0060);
            }
            if (st & 0x02) == 0 {
                break;
            }
            io_delay();
        }
        outb(0x0064, 0xFE);
        io_delay();

        // 3. Architectural fallback: load empty IDT and trigger triple fault -> platform reset
        let null_idtr: [u8; 10] = [0; 10];
        core::arch::asm!(
            "lidt [{idtr}]",
            "int3",
            idtr = in(reg) null_idtr.as_ptr(),
            options(nostack)
        );
    }
    halt_cpu()
}
