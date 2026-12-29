//! The clock of the machine (MC146818), that a battery keeps running while the machine is off.
//!
//! It is read at start. When somebody sets the date, it follows, or the next start would be wrong
//! again: a wrong date refuses good certificates, and accepts old ones.

const SECOND: u8 = 0x00;
const MINUTE: u8 = 0x02;
const HOUR: u8 = 0x04;
const DAY: u8 = 0x07;
const MONTH: u8 = 0x08;
const YEAR: u8 = 0x09;
const STATUS_A: u8 = 0x0A;
const STATUS_B: u8 = 0x0B;
const CENTURY: u8 = 0x32;

const UPDATING: u8 = 0x80;
const STOP: u8 = 0x80;
const BINARY: u8 = 0x04;
const HOURS_24: u8 = 0x02;
const PM: u8 = 0x80;

/// The registers as they are, whatever the format.
#[derive(PartialEq, Eq, Copy, Clone, Debug)]
struct Registers {
    second: u8,
    minute: u8,
    hour: u8,
    day: u8,
    month: u8,
    year: u8,
    century: u8,
    status_b: u8,
}

unsafe fn read(register: u8) -> u8 {
    // SAFETY: ring 0; the clock is there on every PC, and reading has no effect.
    unsafe {
        crate::arch::x86_64::outb(0x70, register);
        crate::arch::x86_64::inb(0x71)
    }
}

unsafe fn write(register: u8, value: u8) {
    // SAFETY: ring 0; the caller only writes the date, and the bit that stops the clock.
    unsafe {
        crate::arch::x86_64::outb(0x70, register);
        crate::arch::x86_64::outb(0x71, value);
    }
}

fn wait_for_update() {
    for _ in 0..10_000 {
        // SAFETY: see `read`.
        let status = unsafe { read(STATUS_A) };
        if status == 0xFF || status & UPDATING == 0 {
            break;
        }
        core::hint::spin_loop();
    }
}

fn sample() -> Registers {
    wait_for_update();
    // SAFETY: see `read`.
    unsafe {
        Registers {
            second: read(SECOND),
            minute: read(MINUTE),
            hour: read(HOUR),
            day: read(DAY),
            month: read(MONTH),
            year: read(YEAR),
            century: read(CENTURY),
            status_b: read(STATUS_B),
        }
    }
}

/// Reads until the same date comes twice: the clock may change in the middle.
fn stable_sample() -> Registers {
    let mut current = sample();
    for _ in 0..8 {
        let next = sample();
        if next == current {
            break;
        }
        current = next;
    }
    current
}

/// Days from 1970 to a date.
fn days_from_civil(year: i64, month: u64, day: u64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// The date (year, month, day) of a number of seconds since 1970, and the seconds of this day.
pub fn date_of(seconds: u64) -> ((u64, u64, u64), u64) {
    (civil_from_days(seconds / 86_400), seconds % 86_400)
}

/// The other way: year, month, day.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + u64::from(month <= 2), month, doy - (153 * mp + 2) / 5 + 1)
}

fn decode(registers: Registers) -> Option<u64> {
    let Registers { second, minute, hour, day, month, year, century, status_b } = registers;
    if status_b == 0xFF && year == 0xFF {
        return None; // nobody answers
    }
    let number = |value: u8| match status_b & BINARY {
        0 if value >> 4 > 9 || value & 0xF > 9 => None,
        0 => Some(u64::from(value >> 4) * 10 + u64::from(value & 0xF)),
        _ => Some(u64::from(value)),
    };
    let mut hours = number(hour & !PM)?;
    if status_b & HOURS_24 == 0 {
        hours = hours % 12 + if hour & PM != 0 { 12 } else { 0 };
    }
    let (second, minute, day, month) = (number(second)?, number(minute)?, number(day)?, number(month)?);
    if second > 59 || minute > 59 || hours > 23 || !(1..=31).contains(&day) || !(1..=12).contains(&month) {
        return None;
    }
    let century = number(century).filter(|century| (19..=21).contains(century)).unwrap_or(20);
    let days = u64::try_from(days_from_civil((century * 100 + number(year)?) as i64, month, day)).ok()?;
    Some(days * 86_400 + hours * 3600 + minute * 60 + second)
}

/// The registers for a date, in the format that `current` uses.
fn encode(unix: u64, current: Registers) -> Registers {
    let status_b = current.status_b;
    let value = |number: u64| match status_b & BINARY {
        0 => (number / 10 << 4 | number % 10) as u8,
        _ => number as u8,
    };
    let (year, month, day) = civil_from_days(unix / 86_400);
    let hours = unix / 3600 % 24;
    let hour = match status_b & HOURS_24 {
        0 => value((hours + 11) % 12 + 1) | if hours >= 12 { PM } else { 0 },
        _ => value(hours),
    };
    Registers {
        second: value(unix % 60),
        minute: value(unix / 60 % 60),
        hour,
        day: value(day),
        month: value(month),
        year: value(year % 100),
        // Only if this register is a century here: some machines keep something else in it.
        century: if decode_century(current).is_some() { value(year / 100) } else { current.century },
        status_b,
    }
}

fn decode_century(registers: Registers) -> Option<u8> {
    let century = registers.century;
    match registers.status_b & BINARY {
        0 => (0x19..=0x21).contains(&century).then_some(century),
        _ => (19..=21).contains(&century).then_some(century),
    }
}

/// Date of the clock, in seconds since 1970.
pub fn now() -> Option<u64> {
    decode(stable_sample())
}

/// True if the clock seems to be the local time of another system of this machine, such as Windows: it
/// differs by a whole number of quarters of an hour, as time zones do.
fn is_local_time(clock: u64, real: u64) -> bool {
    const QUARTER: u64 = 15 * 60;
    const FARTHEST: u64 = 14 * 3600 + 60;
    const TOLERANCE: u64 = 60;
    let difference = clock.abs_diff(real);
    let from_quarter = (difference % QUARTER).min(QUARTER - difference % QUARTER);
    difference > QUARTER / 2 && difference <= FARTHEST && from_quarter <= TOLERANCE
}

/// Somebody has set the date: the clock of the machine follows. Not if it holds the local time of
/// another system, whose date would then be wrong.
pub fn follow(unix: u64) {
    let current = stable_sample();
    if current.status_b == 0xFF && current.year == 0xFF {
        return;
    }
    if decode(current).is_some_and(|clock| clock.abs_diff(unix) <= 1 || is_local_time(clock, unix)) {
        return;
    }
    let new = encode(unix, current);
    // SAFETY: see `write`. The clock stops while its registers change, and starts again after.
    unsafe {
        write(STATUS_B, current.status_b | STOP);
        for (register, value) in [
            (SECOND, new.second),
            (MINUTE, new.minute),
            (HOUR, new.hour),
            (DAY, new.day),
            (MONTH, new.month),
            (YEAR, new.year),
            (CENTURY, new.century),
        ] {
            write(register, value);
        }
        write(STATUS_B, current.status_b & !STOP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(status_b: u8) -> Registers {
        let century = if status_b & BINARY != 0 { 20 } else { 0x20 };
        Registers { second: 0, minute: 0, hour: 0, day: 0, month: 0, year: 0, century, status_b }
    }

    #[test]
    fn every_format_gives_the_date_back() {
        for status_b in [0, BINARY, HOURS_24, BINARY | HOURS_24] {
            // Every hour of a day, a leap day, the ends of years and centuries.
            let days = [0, 11_016, 11_016 + 59, 20_811, 47_481, 47_482].map(|day| day * 86_400);
            for day in days {
                for hour in 0..24 {
                    let date = day + hour * 3600 + 59 * 60 + 58;
                    let mut current = format(status_b);
                    if day == 0 {
                        current.century = if status_b & BINARY != 0 { 19 } else { 0x19 };
                    }
                    assert_eq!(decode(encode(date, current)), Some(date), "{status_b:#x} {date}");
                }
            }
        }
        assert_eq!(civil_from_days(20_811), (2026, 12, 24));
        assert_eq!(days_from_civil(2026, 12, 24), 20_811);
    }

    #[test]
    fn a_clock_without_battery_or_absent_gives_no_wrong_date() {
        assert_eq!(decode(Registers { second: 0xFF, minute: 0xFF, hour: 0xFF, day: 0xFF, month: 0xFF, year: 0xFF, century: 0xFF, status_b: 0xFF }), None);
        assert_eq!(decode(format(HOURS_24)), None, "day 0");
        let good = encode(1_798_070_400, format(HOURS_24));
        assert_eq!(decode(Registers { minute: 0x7A, ..good }), None);
        assert_eq!(decode(Registers { month: 0x13, ..good }), None);
        // The register of the century holds something else: this is the 21st.
        let other = Registers { century: 0x77, ..format(HOURS_24) };
        let new = encode(1_798_070_400, other);
        assert_eq!((new.century, decode(new)), (0x77, Some(1_798_070_400)));
    }

    #[test]
    fn the_local_time_of_another_system_is_left_alone() {
        const REAL: u64 = 1_798_070_400;
        for zone in [3600, 2 * 3600, 5 * 3600 + 1800, 5 * 3600 + 2700, 14 * 3600] {
            for drift in [0, 20, 59] {
                assert!(is_local_time(REAL + zone + drift, REAL) && is_local_time(REAL - zone + drift, REAL), "{zone}");
            }
        }
        for wrong in [REAL, REAL + 30, REAL + 400, REAL + 3600 + 300, REAL + 86_400, 946_684_800] {
            assert!(!is_local_time(wrong, REAL), "{wrong}");
        }
    }
}
