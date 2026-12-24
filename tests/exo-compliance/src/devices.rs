//! A program that holds no device asks for what only a driver may have.

use crate::raw::*;
use exo_abi::numbers::*;

fn call(nr: u64, args: [u64; 6]) -> i64 {
    // SAFETY: the kernel checks every pointer and every address.
    unsafe { syscall6(nr, args[0], args[1], args[2], args[3], args[4], args[5]) }
}

pub fn run() -> Result<(), String> {
    let me = call(SYS_GETPID, [0; 6]) as u64;
    let mut granted = Vec::new();
    let mut ask = |what: String, nr: u64, args: [u64; 6]| {
        let got = call(nr, args);
        if got >= 0 {
            granted.push(what);
        }
        got
    };
    // The keyboard, the cards, and whatever comes through a message.
    for line in (0..24).chain(0x40..0x48) {
        for kind in 0..4 {
            ask(format!("interrupt {line} ({kind})"), SYS_IRQ_REGISTER, [line, 7 << 32 | me, 0, kind, 0, 0]);
        }
    }
    let mut memory = 0u64;
    let iova = ask("memory for a card".into(), SYS_DMA_ALLOC, [64 << 10, 2, &mut memory as *mut _ as u64, 0, 0, 0]);
    if iova >= 0 && memory != 0 {
        // SAFETY: 64 KiB that the kernel has just mapped here.
        let words = unsafe { std::slice::from_raw_parts(memory as *const u64, 8 << 10) };
        let left = words.iter().filter(|&&word| word != 0).count();
        if left != 0 {
            return Err(format!("memory for a card holds {left} words of someone else"));
        }
    }
    let buffer = vec![1u8; 8192];
    ask("own memory for a card".into(), SYS_DMA_MAP, [buffer.as_ptr() as u64, 4096, 2, 0, 0, 0]);
    ask("messages".into(), SYS_MSI_ALLOC, [1, 0, 0, 0, 0, 0]);
    for (what, at) in [("screen", 0xB8000u64), ("local APIC", 0xFEE0_0000), ("I/O APIC", 0xFEC0_0000), ("kernel", 0x10_0000)] {
        ask(format!("registers: {what}"), SYS_MMIO_MAP, [at, 4096, 0, 0, 0, 0]);
    }
    for port in [0x60, 0x64, 0x70, 0xCF8, 0xCF9, 0x604] {
        ask(format!("port {port:#x}"), SYS_IOPORT_READ, [port, 1, 0, 0, 0, 0]);
        ask(format!("port {port:#x}, writing"), SYS_IOPORT_WRITE, [port, 0, 1, 0, 0, 0]);
    }
    ask("settings of a card".into(), SYS_PCI_CFG_READ, [0; 6]);
    ask("settings of a card, writing".into(), SYS_PCI_CFG_WRITE, [4, 0, 0, 0, 0, 0]);
    ask("a card that writes to memory".into(), SYS_PCI_BUS_MASTER, [1, 0, 0, 0, 0, 0]);
    if granted.is_empty() { Ok(()) } else { Err(format!("granted to a program: {}", granted.join(", "))) }
}
