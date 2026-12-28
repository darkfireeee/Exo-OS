//! When the store makes its points (`store/past.rs`): one each hour that something has changed, kept for two days, and one of
//! them each day, kept for thirty.
//!
//! Nobody asks for it, and nobody can ask for less.

use super::saving::while_nobody_saves;
use crate::fs::exofs::core::ExofsResult;
use crate::fs::exofs::store::{Point, Store};

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
/// Between two points, and how long most of them stay.
const BETWEEN: u64 = HOUR;
const SHORT: u64 = 2 * DAY;
/// Between two of those that stay longer.
const BETWEEN_LONG: u64 = DAY;
const LONG: u64 = 30 * DAY;

/// How long the point that would be made now stays. `None`: it is too early for one. `clock` and the points are by the clock of
/// the store.
fn keep_of_the_next(clock: u64, points: &[Point]) -> Option<u64> {
    let is_recent = |point: &&Point, delay: u64| clock.saturating_sub(point.at) < delay;
    if points.iter().any(|point| is_recent(&point, BETWEEN)) {
        return None;
    }
    let has_long = points.iter().any(|point| point.until - point.at >= LONG && is_recent(&point, BETWEEN_LONG));
    Some(if has_long { SHORT } else { LONG })
}

/// For the thread that saves now and then, after a save.
pub fn look_at_the_clock() -> ExofsResult<()> {
    while_nobody_saves(|store: &Store| {
        store.end_points()?;
        let points: alloc::vec::Vec<Point> = store.points().into_iter().map(|(_, point)| point).collect();
        let Some(keep) = keep_of_the_next(store.clock(), &points) else { return Ok(()) };
        // Two points never have the same name.
        let made = (crate::arch::x86_64::time::ktime::ktime_get_wall_ns() / 1_000_000_000).max(points.iter().map(|point| point.made + 1).max().unwrap_or(0));
        store.make_point(made, keep).map(drop)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn one_each_hour_and_one_each_day_that_stays() {
        let mut points: Vec<Point> = Vec::new();
        let mut most = 0;
        // Two months, by quarters of an hour.
        for clock in (0..60 * DAY).step_by(900) {
            points.retain(|point| point.until > clock);
            if let Some(keep) = keep_of_the_next(clock, &points) {
                points.push(Point { made: 0, at: clock, until: clock + keep });
            }
            // There is always one of the last hour, and one of each day before.
            assert!(points.iter().any(|point| clock - point.at < HOUR));
            for day in 1..(clock / DAY).min(29) {
                assert!(points.iter().any(|point| (day * DAY..(day + 1) * DAY + HOUR).contains(&(clock - point.at))), "{clock}, day {day}");
            }
            most = most.max(points.len());
        }
        assert!((48 + 28..=48 + 32).contains(&most), "{most}");
    }
}
