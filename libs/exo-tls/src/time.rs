//! Wall-clock gate for certificate validity checks.
//!
//! `CLOCK_REALTIME` is seeded once from the CMOS RTC at boot
//! (`kernel/src/arch/x86_64/time/mod.rs`, step 6b) and Exo-OS has no NTP client
//! yet. If the RTC read fails, `CLOCK_REALTIME` counts from the Unix epoch, and a
//! wrong RTC makes every certificate look expired or not yet valid. Until SNTP
//! exists, a time earlier than the build floor is refused instead of trusted.

use exo_syscall::process::{self, Timespec, CLOCK_REALTIME};
use exo_syscall::SysError;

/// 2026-12-23T00:00:00Z, the date this gate was written. No valid clock reads earlier.
pub const REALTIME_FLOOR_UNIX_SECS: u64 = 1_797_984_000;

/// Why [`unix_time_secs`] refused to return a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeError {
    /// `clock_gettime(CLOCK_REALTIME)` failed.
    ClockUnavailable(SysError),
    /// The kernel returned a negative or out-of-range timespec.
    InvalidTimespec,
    /// The clock is earlier than the build floor: RTC unset or reset.
    BeforeFloor { now: u64, floor: u64 },
}

/// Earliest acceptable wall-clock second: [`REALTIME_FLOOR_UNIX_SECS`], raised to
/// `SOURCE_DATE_EPOCH` when the build sets it (reproducible-build convention).
pub fn floor_unix_secs() -> u64 {
    effective_floor(option_env!("SOURCE_DATE_EPOCH"))
}

/// Seconds since the Unix epoch from `CLOCK_REALTIME`, or an error when the
/// clock cannot be trusted for certificate validity.
///
/// Phase 2 wraps this in the rustls `TimeProvider`: an `Err` becomes `None`,
/// which makes rustls refuse the handshake rather than guess the date.
pub fn unix_time_secs() -> Result<u64, TimeError> {
    let ts = process::clock_gettime(CLOCK_REALTIME).map_err(TimeError::ClockUnavailable)?;
    check_realtime(ts, floor_unix_secs())
}

fn effective_floor(source_date_epoch: Option<&str>) -> u64 {
    let build = source_date_epoch
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    REALTIME_FLOOR_UNIX_SECS.max(build)
}

fn check_realtime(ts: Timespec, floor: u64) -> Result<u64, TimeError> {
    if ts.tv_sec < 0 || !(0..1_000_000_000).contains(&ts.tv_nsec) {
        return Err(TimeError::InvalidTimespec);
    }
    let now = ts.tv_sec as u64;
    if now < floor {
        return Err(TimeError::BeforeFloor { now, floor });
    }
    Ok(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(sec: i64, nsec: i64) -> Timespec {
        Timespec {
            tv_sec: sec,
            tv_nsec: nsec,
        }
    }

    #[test]
    fn clock_after_floor_is_accepted() {
        let floor = REALTIME_FLOOR_UNIX_SECS;
        assert_eq!(check_realtime(ts(floor as i64, 0), floor), Ok(floor));
        assert_eq!(
            check_realtime(ts(floor as i64 + 3600, 999_999_999), floor),
            Ok(floor + 3600)
        );
    }

    #[test]
    fn rtc_reset_to_epoch_is_refused() {
        // RTC read failed at boot: CLOCK_REALTIME == monotonic time since boot.
        assert_eq!(
            check_realtime(ts(42, 0), REALTIME_FLOOR_UNIX_SECS),
            Err(TimeError::BeforeFloor {
                now: 42,
                floor: REALTIME_FLOOR_UNIX_SECS
            })
        );
    }

    #[test]
    fn malformed_timespec_is_refused() {
        let floor = REALTIME_FLOOR_UNIX_SECS;
        assert_eq!(
            check_realtime(ts(-1, 0), floor),
            Err(TimeError::InvalidTimespec)
        );
        assert_eq!(
            check_realtime(ts(floor as i64, 1_000_000_000), floor),
            Err(TimeError::InvalidTimespec)
        );
        assert_eq!(
            check_realtime(ts(floor as i64, -1), floor),
            Err(TimeError::InvalidTimespec)
        );
    }

    #[test]
    fn source_date_epoch_only_raises_the_floor() {
        assert_eq!(effective_floor(None), REALTIME_FLOOR_UNIX_SECS);
        assert_eq!(
            effective_floor(Some("not-a-number")),
            REALTIME_FLOOR_UNIX_SECS
        );
        assert_eq!(effective_floor(Some("1000")), REALTIME_FLOOR_UNIX_SECS);
        assert_eq!(effective_floor(Some(" 1900000000 ")), 1_900_000_000);
    }
}
