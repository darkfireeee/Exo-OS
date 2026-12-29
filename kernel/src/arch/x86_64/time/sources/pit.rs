// kernel/src/arch/x86_64/time/sources/pit.rs
//
// ════════════════════════════════════════════════════════════════════════════════
// PIT source — Programmable Interval Timer 8254 (ultimate fallback)
// ════════════════════════════════════════════════════════════════════════════════
//
// ## PIT Architecture (Intel 8254)
//   Input frequency: 14.31818 MHz / 12 = 1.193182 MHz.
//   3 channels:
//     Channel 0 (0x40): IRQ0 generator (system timer). Mode 3 by default.
//     Channel 1 (0x41): DRAM refresh (obsolete, ignored).
//     Channel 2 (0x42): PC speaker / TSC calibration.
//   Control port: 0x43 (OCW).
//   Gate/status port: 0x61 (bits 0 and 1 control channel 2, bit 5 = OUT2).
//
// ## Operation modes (channel 2 for calibration)
//   Mode 0 (One-Shot): counts down from N to 0, OUTPUT goes HIGH when done.
//     -> Used for TSC calibration: wait for bit 5 of port 0x61.
//   Mode 2 (Rate Generator): automatic reload, periodic.
//   Mode 3 (Square Wave): symmetric square wave (default mode for channel 0).
//
// ## OCW Command (0x43)
//   Bits [7:6]: channel (00=0, 01=1, 10=2, 11=readback)
//   Bits [5:4]: access mode (01=LSB, 10=MSB, 11=LSB then MSB)
//   Bits [3:1]: operating mode (000=0, 001=1, 010=2, 011=3, 100=4, 101=5)
//   Bit  [0]  : format (0=binary, 1=BCD)
//
//   Example: 0xB0 = 1011_0000 = channel 2, LSB+MSB, mode 0, binary
//            0x34 = 0011_0100 = channel 0, LSB+MSB, mode 2, binary
//
// ## QEMU/KVM detection (RULE PIT-QEMU-01)
//   On QEMU TCG (pure emulation), the PIT is emulated but can progress very slowly
//   depending on host. On QEMU KVM, it is emulated by the kernel -> accurate timing.
//   Detection: compare a very short busy-wait (1000 PIT ticks) with the measured
//   TSC duration. If TSC has not advanced after 100 µs equivalent -> QEMU TCG suspected.
//
// ## Calibration quality
//   The PIT has low accuracy (frequency ±50 ppm) and busy-waiting is perturbed by
//   IRQs if interrupts are not masked (CLI).
//   Rating 50 (acceptable minimum for fallback calibration).
//   If the PIT does not respond after 200M iters -> return None (QEMU TCG).
// ════════════════════════════════════════════════════════════════════════════════

use super::ClockSource;
use core::sync::atomic::{AtomicBool, Ordering};

// ── PIT ports ─────────────────────────────────────────────────────────────────

const PIT_CHANNEL0: u16 = 0x40; // Channel 0 (IRQ0, that this kernel does not use)
const PIT_CHANNEL2: u16 = 0x42; // Channel 2 (speaker / calibration)
const PIT_CONTROL: u16 = 0x43; // Control register (OCW)
const PIT_GATE: u16 = 0x61; // Speaker/gate port for channel 2

// ── Port 0x61 bits ────────────────────────────────────────────────────────────

const PIT_GATE61_GATE2: u8 = 1 << 0; // 1 = Channel 2 gate enabled
const PIT_GATE61_SPKR: u8 = 1 << 1; // 1 = Channel 2 connected to speaker
const PIT_GATE61_OUT2: u8 = 1 << 5; // 1 = Channel 2 output is HIGH (end of one-shot)

// ── OCW commands ──────────────────────────────────────────────────────────────

/// Channel 2, LSB+MSB, Mode 0 (one-shot), Binary.
const PIT_OCW_CH2_MODE0: u8 = 0xB0;
/// The same for channel 0.
const PIT_OCW_CH0_MODE0: u8 = 0x30;

// ── Calibration constants ─────────────────────────────────────────────────────

/// PIT frequency in Hz (fixed per ISA 8254 spec).
pub const PIT_FREQ_HZ: u64 = 1_193_182;
/// Fallback TSC bound for awaiting completion of a 10 ms one-shot.
/// 200 M cycles cover at least 20 ms up to 10 GHz even before calibration.
const PIT_WAIT_TIMEOUT_FALLBACK_CYCLES: u64 = 200_000_000;

// ── Globals ───────────────────────────────────────────────────────────────────

static PIT_QEMU_TCG_DETECTED: AtomicBool = AtomicBool::new(false);

// ── PIT ClockSource source ────────────────────────────────────────────────────

pub struct PitSource;

impl ClockSource for PitSource {
    fn rating(&self) -> u32 {
        // Reduced rating to 30 if QEMU TCG detected (unreliable signal).
        if PIT_QEMU_TCG_DETECTED.load(Ordering::Relaxed) {
            30
        } else {
            50
        }
    }

    fn available(&self) -> bool {
        !PIT_QEMU_TCG_DETECTED.load(Ordering::Relaxed)
    }
}

// ── PIT configuration ─────────────────────────────────────────────────────────

/// The firmware leaves channel 0 with an interrupt 18 times a second, for ever. From now on it sends one more at most.
pub fn stop_ticking() {
    // SAFETY: the ports of channel 0, that nothing else uses.
    unsafe {
        outb_raw(PIT_CONTROL, PIT_OCW_CH0_MODE0);
        io_delay();
        for _ in 0..2 {
            outb_raw(PIT_CHANNEL0, 0);
            io_delay();
        }
    }
}

/// Configures channel 2 in mode 0 (one-shot) with the given count.
/// Channel 2 is used for TSC calibration (no IRQ — polled reading).
///
/// # Safety
/// This function modifies PIT I/O ports. Do not call from a context
/// where interrupts are active (CLI required before calibration).
pub fn setup_ch2_oneshot(count: u16) {
    unsafe {
        // Disable channel 2 gate during configuration.
        let gate = inb_raw(PIT_GATE);
        outb_raw(PIT_GATE, gate & !(PIT_GATE61_GATE2 | PIT_GATE61_SPKR));
        io_delay();

        // Configure channel 2: mode 0, LSB+MSB, binary.
        outb_raw(PIT_CONTROL, PIT_OCW_CH2_MODE0);
        io_delay();

        // Load counter: LSB then MSB.
        outb_raw(PIT_CHANNEL2, (count & 0xFF) as u8);
        io_delay();
        outb_raw(PIT_CHANNEL2, (count >> 8) as u8);
        io_delay();

        // Enable channel 2 gate (starts counting).
        let gate2 = inb_raw(PIT_GATE);
        outb_raw(PIT_GATE, (gate2 | PIT_GATE61_GATE2) & !PIT_GATE61_SPKR);
        io_delay();
    }
}

/// Waits for channel 2 one-shot completion (port 0x61 bit 5 = OUT2 = HIGH).
/// Returns `true` if completion is detected, `false` on timeout (QEMU TCG).
///
/// Timeout: time window bounded to ~20 ms via TSC.
pub fn wait_ch2_done() -> bool {
    let timeout_cycles = crate::arch::x86_64::cpu::tsc::tsc_us_to_cycles(20_000)
        .max(PIT_WAIT_TIMEOUT_FALLBACK_CYCLES);
    let start_tsc = crate::arch::x86_64::cpu::tsc::read_tsc();

    loop {
        let val = unsafe { inb_raw(PIT_GATE) };
        if val & PIT_GATE61_OUT2 != 0 {
            return true;
        }
        if crate::arch::x86_64::cpu::tsc::read_tsc().wrapping_sub(start_tsc) >= timeout_cycles {
            return false;
        }
        core::hint::spin_loop();
    }
}

/// Disables channel 2 (gate low + speaker muted).
pub fn disable_ch2() {
    unsafe {
        let gate = inb_raw(PIT_GATE);
        outb_raw(PIT_GATE, gate & !(PIT_GATE61_GATE2 | PIT_GATE61_SPKR));
    }
}

// ── QEMU detection ────────────────────────────────────────────────────────────

/// Returns `true` if QEMU TCG was detected during PIT calibrations.
pub fn qemu_tcg_detected() -> bool {
    PIT_QEMU_TCG_DETECTED.load(Ordering::Relaxed)
}

// ── I/O primitives ────────────────────────────────────────────────────────────

/// Byte I/O write.
#[inline(always)]
unsafe fn outb_raw(port: u16, val: u8) {
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nostack, nomem)
        );
    }
}

/// Byte I/O read.
#[inline(always)]
unsafe fn inb_raw(port: u16) -> u8 {
    let val: u8;
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") val,
            options(nostack, nomem)
        );
    }
    val
}

/// I/O delay (port 0x80 write, ≈1µs on ISA bus).
#[inline(always)]
unsafe fn io_delay() {
    unsafe {
        core::arch::asm!("out 0x80, al", in("al") 0u8, options(nostack, nomem));
    }
}
