//! Dates of FAT entries: local time in theory, UTC here. From 1980 to 2107, every two seconds.

/// Date and time words, in this order, of a number of seconds since 1970.
pub(crate) fn to_dos(seconds: i64) -> (u16, u16) {
    const FIRST: i64 = 315_532_800; // 1980-01-01
    const LAST: i64 = 4_354_819_198; // 2107-12-31 23:59:58
    let seconds = seconds.clamp(FIRST, LAST);
    let (day, time) = (seconds / 86_400, seconds % 86_400);
    // Civil date of a day, with years that start in March.
    let era_day = day + 719_468;
    let (era, of_era) = (era_day / 146_097, era_day % 146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let (month, date) = (if shifted < 10 { shifted + 3 } else { shifted - 9 }, of_year - (153 * shifted + 2) / 5 + 1);
    let year = year + era * 400 + i64::from(month <= 2);
    let words = ((year - 1980) << 9 | month << 5 | date, (time / 3600) << 11 | (time / 60 % 60) << 5 | time % 60 / 2);
    (words.0 as u16, words.1 as u16)
}

pub(crate) fn from_dos(date: u16, time: u16) -> i64 {
    let (year, month, day) = (i64::from(date >> 9) + 1980, i64::from(date >> 5 & 15).clamp(1, 12), i64::from(date & 31).max(1));
    let (year, shifted) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let (era, of_era) = (year / 400, year % 400);
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + (153 * shifted + 2) / 5 + day - 1 - 719_468;
    days * 86_400 + i64::from(time >> 11).min(23) * 3600 + i64::from(time >> 5 & 63).min(59) * 60 + i64::from(time & 31).min(29) * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_go_there_and_back() {
        assert_eq!(to_dos(1_798_113_600), ((2026 - 1980) << 9 | 12 << 5 | 24, 12 << 11)); // 2026-12-24 12:00
        assert_eq!(to_dos(0), (1 << 5 | 1, 0));
        for day in 0..46_000i64 {
            let seconds = 315_532_800 + day * 86_400 + day * 7919 % 86_400 / 2 * 2;
            let (date, time) = to_dos(seconds);
            assert_eq!(from_dos(date, time), seconds);
        }
        // Nonsense gives a date, not a panic.
        for word in 0..=u16::MAX {
            from_dos(word, !word);
        }
    }
}
