//! test_catalog_v2_crash — 33 crash-safety, concurrency, conversion, and
//! accounting tests for ExoFS catalog v2 (TASK.md §3, PLAN.md Step 5 & §10.8).

mod copies;
mod cuts;
mod failures;
mod publishing;
mod support;
mod versions;

pub(super) use support::{
    assert_store_accounting, run_crash_matrix, setup_disk, simulate_reboot, teardown,
};
