//! How long each step took.

#[cfg(not(test))]
use core::fmt::Write as _;

use crate::exophoenix::golden_mirror;
use exo_phoenix_ssr::metrics::{PhoenixTimingRecord, PHOENIX_FLAG_KVM_ACCEL};
#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;

#[cfg(not(test))]
pub(super) struct StackLineBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

#[cfg(not(test))]
impl<const N: usize> StackLineBuf<N> {
    pub(super) const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

#[cfg(not(test))]
impl<const N: usize> core::fmt::Write for StackLineBuf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let avail = N.saturating_sub(self.len);
        let to_copy = bytes.len().min(avail);
        self.buf[self.len..self.len + to_copy].copy_from_slice(&bytes[..to_copy]);
        self.len += to_copy;
        Ok(())
    }
}

#[cfg(not(test))]
pub(super) fn emit_phoenix_sla_telemetry(record: &PhoenixTimingRecord, strate1_online: u32) {
    let mut line = StackLineBuf::<384>::new();
    let degraded = if record.is_degraded() { 1u32 } else { 0u32 };
    let smp = crate::arch::x86_64::smp::init::smp_cpu_count().max(1);
    let accel = if (record.flags & PHOENIX_FLAG_KVM_ACCEL) != 0 {
        "KVM"
    } else {
        "TCG"
    };
    let s1_respawn_us = record.delta_sla_us.saturating_sub(record.delta_s0_us);
    let s2_reconverge_us = record.delta_full_us.saturating_sub(record.delta_sla_us);
    let _ = writeln!(
        line,
        "[EXO_PHOENIX_SLA] CYCLE={} REASON={} S0_FREEZE_US={} S0_FORGE_US={} S0_TOTAL_US={} CRYPTO_US={} S1_TOTAL_US={} FULL_S2_US={} DEGRADED={} RESULT=PASS EPOCH={} S1_ONLINE={} MODE={} SMP={} ACCEL={} S0_US={} S1_RESPAWN_US={} S2_RECONVERGE_US={} HEALED={} MIRROR_BYTES={}",
        record.cycle_id,
        record.reason_str(),
        record.delta_s0_freeze_us,
        record.delta_s0_forge_us,
        record.delta_s0_us,
        record.delta_crypto_us,
        record.delta_sla_us,
        record.delta_full_us,
        degraded,
        record.crypto_epoch_id,
        strate1_online,
        record.mode_str(),
        smp,
        accel,
        record.delta_s0_us,
        s1_respawn_us,
        s2_reconverge_us,
        if record.text_healed() { 1u32 } else { 0u32 },
        golden_mirror::last_verified_bytes(),
    );
    crate::arch::x86_64::terminal::debug_write(line.as_bytes());
}
