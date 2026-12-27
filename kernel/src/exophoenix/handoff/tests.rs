//! Unit tests of the time limits.

#[cfg(not(test))]
use core::fmt::Write as _;

use crate::exophoenix::{golden_mirror, ssr};
#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;
use super::switch::force_phoenix_switch_cycle;

#[test]
fn force_phoenix_switch_cycle_records_valid_monotonic_metrics_in_ssr() {
    let _serial = golden_mirror::TEST_SERIAL.lock();
    let r1 = force_phoenix_switch_cycle(
        exo_phoenix_ssr::metrics::PHOENIX_REASON_FORCE_SYSCALL,
    )
    .expect("cycle 1");
    let r2 = force_phoenix_switch_cycle(
        exo_phoenix_ssr::metrics::PHOENIX_REASON_FORCE_SYSCALL,
    )
    .expect("cycle 2");
    assert!(r1.is_valid());
    assert!(r2.is_valid());
    assert!(!r1.is_degraded());
    assert!(!r2.is_degraded());
    assert!(r2.cycle_id > r1.cycle_id);
    assert!(r2.crypto_epoch_id > r1.crypto_epoch_id);
    assert!(r2.t0_freeze_req <= r2.t3_kernel_b_active);
    assert!(r2.t3_kernel_b_active <= r2.t5_strate1_ready);
    assert!(r2.t5_strate1_ready <= r2.t6_strate2_ready);
    let stored = ssr::read_timing_record();
    assert_eq!(stored.cycle_id, r2.cycle_id);
    assert_eq!(stored.crypto_epoch_id, r2.crypto_epoch_id);
}
