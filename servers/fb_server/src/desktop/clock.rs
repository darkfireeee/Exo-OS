//! The date and the time, as text.

#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

#[derive(Clone, Copy)]
pub struct RtcDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub days_epoch: i64,
}

#[cfg(target_os = "none")]
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[cfg(target_os = "none")]
pub fn current_rtc_unix_secs() -> i64 {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid mutable `Timespec` stack buffer for `SYS_CLOCK_GETTIME`.
    let rc = unsafe {
        syscall::syscall2(
            syscall::SYS_CLOCK_GETTIME,
            0, // CLOCK_REALTIME
            &mut ts as *mut Timespec as u64,
        )
    };
    if rc == 0 && ts.tv_sec > 0 {
        ts.tv_sec
    } else {
        // Compile-time safe floor if CMOS read unavailable
        1_794_744_000
    }
}

#[cfg(not(target_os = "none"))]
pub fn current_rtc_unix_secs() -> i64 {
    1_794_744_000
}

pub fn current_rtc_minute() -> i64 {
    current_rtc_unix_secs().div_euclid(60)
}

pub fn rtc_now_utc() -> RtcDateTime {
    let secs = current_rtc_unix_secs();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    RtcDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        days_epoch: days,
    }
}

/// Howard Hinnant's civil-from-days algorithm (UTC proleptic Gregorian).
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64 + era * 400) as i32;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y, m, d)
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

pub(super) fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

pub(super) fn weekday_sun0_of_day(days_epoch: i64) -> u32 {
    // 1970-01-01 was Thursday (4)
    ((days_epoch + 4).rem_euclid(7)) as u32
}

fn month_short(m: u32) -> &'static [u8] {
    match m {
        1 => b"Jan",
        2 => b"Feb",
        3 => b"Mar",
        4 => b"Apr",
        5 => b"May",
        6 => b"Jun",
        7 => b"Jul",
        8 => b"Aug",
        9 => b"Sep",
        10 => b"Oct",
        11 => b"Nov",
        12 => b"Dec",
        _ => b"---",
    }
}

pub(super) fn month_full(m: u32) -> &'static [u8] {
    match m {
        1 => b"January",
        2 => b"February",
        3 => b"March",
        4 => b"April",
        5 => b"May",
        6 => b"June",
        7 => b"July",
        8 => b"August",
        9 => b"September",
        10 => b"October",
        11 => b"November",
        12 => b"December",
        _ => b"Unknown",
    }
}

fn write_2digits(out: &mut [u8], pos: usize, val: u32) {
    if pos + 2 <= out.len() {
        out[pos] = b'0' + ((val / 10) % 10) as u8;
        out[pos + 1] = b'0' + (val % 10) as u8;
    }
}

pub(super) fn format_clock_hm(dt: &RtcDateTime, out: &mut [u8; 9]) -> usize {
    // "HH:MM UTC"
    write_2digits(out, 0, dt.hour);
    out[2] = b':';
    write_2digits(out, 3, dt.minute);
    out[5] = b' ';
    out[6] = b'U';
    out[7] = b'T';
    out[8] = b'C';
    9
}

pub(super) fn format_clock_hms(dt: &RtcDateTime, out: &mut [u8; 12]) -> usize {
    write_2digits(out, 0, dt.hour);
    out[2] = b':';
    write_2digits(out, 3, dt.minute);
    out[5] = b':';
    write_2digits(out, 6, dt.second);
    out[8..12].copy_from_slice(b" UTC");
    12
}

pub(super) fn format_date_line(dt: &RtcDateTime, out: &mut [u8; 11]) -> usize {
    // "DD Mon YYYY"
    write_2digits(out, 0, dt.day);
    out[2] = b' ';
    let mon = month_short(dt.month);
    out[3..6].copy_from_slice(&mon[..3]);
    out[6] = b' ';
    let y = dt.year.clamp(0, 9999) as u32;
    out[7] = b'0' + ((y / 1000) % 10) as u8;
    out[8] = b'0' + ((y / 100) % 10) as u8;
    out[9] = b'0' + ((y / 10) % 10) as u8;
    out[10] = b'0' + (y % 10) as u8;
    11
}
