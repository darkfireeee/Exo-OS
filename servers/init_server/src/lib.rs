#![no_std]

//! Pure host-testable supervision, dependency DAG, PHX-03 BLAKE3 binary sealing,
//! isolation checkpointing, watchdog, protocol authorization, and canonical service
//! table for `init_server` (PID 1).

pub mod admin;
pub mod boot_info;
pub mod dependency;
pub mod isolation;
pub mod phx03;
pub mod protocol;
pub mod service;
pub mod service_manager;
pub mod service_table;
pub mod supervisor;
pub mod watchdog;

pub use service::{Service, SERVICE_STABLE_MS};
