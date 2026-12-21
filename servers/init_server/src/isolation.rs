//! ExoPhoenix Stratum 1 isolation checkpointing for `init_server`.
//!
//! Computes a cryptographic BLAKE3 checkpoint tag over the complete supervised
//! service table state (`name`, `pid`, `ready`, `disabled`, `dead`, `restart_delay_ticks`).

use core::sync::atomic::Ordering;

use crate::{protocol, service_manager, supervisor, Service};

/// Computes a deterministic 32-byte BLAKE3 digest over the supervised service table.
pub fn checkpoint_tag(services: &[Service]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"EXO-INIT-ISOLATION-V1");
    hasher.update(&(services.len() as u32).to_le_bytes());

    let mut idx = 0usize;
    while idx < services.len() {
        let svc = &services[idx];
        let pid = svc.current_pid();
        let delay = svc.restart_delay_ticks.load(Ordering::Acquire);
        let flags = (if svc.is_ready() { 1u8 } else { 0 })
            | (if svc.is_disabled() { 2u8 } else { 0 })
            | (if svc.is_dead() { 4u8 } else { 0 });

        hasher.update(&(idx as u32).to_le_bytes());
        hasher.update(&(svc.name.len() as u32).to_le_bytes());
        hasher.update(svc.name.as_bytes());
        hasher.update(&pid.to_le_bytes());
        hasher.update(&delay.to_le_bytes());
        hasher.update(&[flags]);
        idx += 1;
    }

    *hasher.finalize().as_bytes()
}

pub fn prepare_isolation_reply(services: &[Service]) -> protocol::InitReply {
    let running_count = service_manager::running_count(services) as u32;
    let running_mask = supervisor::running_mask(services);
    let snapshot_tag = checkpoint_tag(services);
    protocol::isolation_reply(&snapshot_tag, running_count, running_mask)
}
