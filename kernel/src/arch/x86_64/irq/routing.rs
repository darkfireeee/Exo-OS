//! # arch/x86_64/irq/routing.rs
//!
//! Complete GI-03 IRQ routing with ISR dispatch, sys_irq_register, ack_irq, watchdog.
//! Source: ExoOS_Driver_Framework_v10.md §3.1-3.5, GI-03_Drivers_IRQ_DMA.md
//!
//! Zero simplification, zero stub, 100% compliant.

use super::types::*;
use core::sync::atomic::Ordering;

// OS dependencies (process, IPC, APIC, IOAPIC)
use crate::arch::x86_64::apic::io_apic;
use crate::arch::x86_64::apic::local_apic;
use crate::drivers::device_server_ipc;
use crate::ipc;
use crate::process::core::pcb::ProcessState;
use crate::process::core::pid::Pid;
use crate::process::PROCESS_REGISTRY;
use crate::scheduler::timer::clock::monotonic_ns;

pub fn parse_irq_source_kind(flags: u64) -> Option<IrqSourceKind> {
    match flags & 0x3 {
        0 => Some(IrqSourceKind::IoApicEdge),
        1 => Some(IrqSourceKind::IoApicLevel),
        2 => Some(IrqSourceKind::Msi),
        3 => Some(IrqSourceKind::MsiX),
        _ => None,
    }
}

pub fn irq_error_to_errno(err: IrqError) -> i64 {
    use crate::syscall::errno::*;
    match err {
        IrqError::InvalidVector => EINVAL,
        IrqError::OwnerPidDead => ESRCH,
        IrqError::AlreadyRegistered => EEXIST,
        IrqError::RouteFailed => EIO,
        IrqError::KindMismatch { .. } => EINVAL,
        IrqError::HandlerLimitReached => EBUSY,
        IrqError::NotRegistered => ENOENT,
        IrqError::NotOwner => EACCES,
    }
}

fn process_is_alive(pid: u32) -> bool {
    PROCESS_REGISTRY.find_by_pid(Pid(pid)).is_some_and(|pcb| {
        !pcb.is_exiting() && !matches!(pcb.state(), ProcessState::Zombie | ProcessState::Dead)
    })
}

pub fn sys_irq_register_syscall(
    irq_vector: IrqVector,
    owner_pid: IrqOwnerPid,
    reg_params: IrqRouteRegistration,
) -> Result<u64, IrqError> {
    let endpoint = IpcEndpoint {
        pid: owner_pid.0,
        chan_idx: 0,
        generation: 0,
        flags: 0,
    };
    sys_irq_register_common(
        owner_pid,
        irq_vector,
        reg_params.source_kind,
        endpoint,
        Some(reg_params.gsi),
        None,
        Some(reg_params),
    )
}

pub fn sys_irq_register_canonical(
    irq_vector: IrqVector,
    endpoint: IpcEndpoint,
    source_kind: IrqSourceKind,
    pci_bdf: Option<u64>,
) -> Result<u64, IrqError> {
    let owner_pid = IrqOwnerPid(endpoint.pid);
    let gsi = if source_kind.needs_ioapic_mask() {
        Some(
            irq_vector
                .as_u8()
                .saturating_sub(IrqVector::VECTOR_IRQ_BASE) as u32,
        )
    } else {
        None
    };

    sys_irq_register_common(
        owner_pid,
        irq_vector,
        source_kind,
        endpoint,
        gsi,
        pci_bdf,
        None,
    )
}

fn sys_irq_register_common(
    owner_pid: IrqOwnerPid,
    irq_vector: IrqVector,
    source_kind: IrqSourceKind,
    endpoint: IpcEndpoint,
    gsi: Option<u32>,
    pci_bdf: Option<u64>,
    ioapic_route: Option<IrqRouteRegistration>,
) -> Result<u64, IrqError> {
    if !irq_vector.is_valid() {
        return Err(IrqError::InvalidVector);
    }
    if !owner_pid.is_valid() || !process_is_alive(owner_pid.0) {
        return Err(IrqError::OwnerPidDead);
    }

    // MANDATORY: interrupts off BEFORE write() (see DRV-45 v8)
    let _irq_guard = crate::arch::x86_64::irqs_off();
    let mut table = IRQ_TABLE.write();

    let is_new = table.get(irq_vector).is_none();

    let route = table
        .get_mut(irq_vector)
        .get_or_insert_with(|| IrqRoute::new(irq_vector, source_kind, gsi, pci_bdf));

    if !is_new {
        if route.source_kind != source_kind {
            return Err(IrqError::KindMismatch {
                existing: route.source_kind,
                requested: source_kind,
            });
        }
        route.overflow_count.store(0, Ordering::Relaxed);

        if route.pending_acks.load(Ordering::Acquire) == 0 {
            route.handled_count.store(0, Ordering::Relaxed);
        }

        if route.masked.load(Ordering::Acquire)
            && route.pending_acks.load(Ordering::Relaxed) == 0
            && route.source_kind.needs_ioapic_mask()
        {
            if let Some(existing_gsi) = route.gsi {
                io_apic::unmask_irq(existing_gsi);
            }
            route.masked.store(false, Ordering::Release);
        }

        if route.gsi.is_none() {
            route.gsi = gsi;
        }
        if let Some(raw_bdf) = pci_bdf {
            route.pci_bdf = Some(raw_bdf);
        }
    }

    // CORR-51: Purge handlers of dead PIDs
    {
        let mut handlers = route.handlers.write();
        handlers.retain(|h| {
            let alive = process_is_alive(h.owner_pid.0);
            if !alive {
                log::debug!(
                    "IRQ {}: purge handler orphelin PID {}",
                    irq_vector.as_u8(),
                    h.owner_pid.0
                );
            }
            alive
        });

        if handlers.len() >= MAX_HANDLERS_PER_IRQ {
            return Err(IrqError::HandlerLimitReached);
        }

        // Reset obsolete handlers of the same PID
        handlers.retain(|h| h.owner_pid != owner_pid);
    }

    // FIX-99 v8: reset overflow_count on re-registration.
    route.overflow_count.store(0, Ordering::Relaxed);
    if route.pending_acks.load(Ordering::Acquire) == 0 {
        route.handled_count.store(0, Ordering::Relaxed);
    }

    let reg_id = next_reg_id();

    let new_handler = IrqHandler {
        reg_id,
        owner_pid,
        endpoint,
    };

    {
        let mut handlers = route.handlers.write();
        if handlers.try_reserve(1).is_err() {
            return Err(IrqError::HandlerLimitReached);
        }
        handlers.push(new_handler);

        if handlers.len() == 1 {
            route.soft_alarmed.store(false, Ordering::Release);
        }
    }

    // Hardware IOAPIC configuration according to type
    if route.source_kind.needs_ioapic_mask() {
        if let Some(reg_params) = ioapic_route {
            if !io_apic::route_irq(
                reg_params.gsi,
                irq_vector.as_u8(),
                reg_params.dest_apic,
                reg_params.active_low,
                reg_params.level,
            ) {
                return Err(IrqError::RouteFailed);
            }

            io_apic::unmask_irq(reg_params.gsi);
        } else if let Some(gsi) = route.gsi {
            let dest_apic = local_apic::lapic_id().min(u8::MAX as u32) as u8;
            let level = route.source_kind == IrqSourceKind::IoApicLevel;
            if !io_apic::route_irq(gsi, irq_vector.as_u8(), dest_apic, level, level) {
                return Err(IrqError::RouteFailed);
            }
            io_apic::unmask_irq(gsi);
        }
    }

    Ok(reg_id)
}

pub fn ack_irq_syscall(vector: IrqVector) -> Result<(), IrqError> {
    let table = IRQ_TABLE.read();
    let route = match table.get(vector) {
        Some(r) => r,
        None => return Err(IrqError::NotRegistered),
    };

    // AUDIT-IRQ1: saturating update to avoid pending_acks wrapping to u32::MAX
    let prev = match route.pending_acks.fetch_update(
        Ordering::AcqRel,
        Ordering::Acquire,
        |val| Some(val.saturating_sub(1)),
    ) {
        Ok(p) => p,
        Err(p) => p,
    };

    if prev == 0 {
        return Ok(());
    }
    let remaining = prev - 1;

    if remaining == 0 {
        route.handled_count.store(0, Ordering::Release);
        route.masked_since.store(0, Ordering::Release);
        route.soft_alarmed.store(false, Ordering::Release);

        if route.source_kind == IrqSourceKind::IoApicLevel {
            route.masked.store(false, Ordering::Release);
            if let Some(gsi) = route.gsi {
                io_apic::unmask_irq(gsi);
            }
        }
    }

    Ok(())
}

pub fn ack_irq_canonical(
    irq_vector: IrqVector,
    reg_id: u64,
    owner_pid: IrqOwnerPid,
    wave_gen: u64,
    result: IrqAckResult,
) -> Result<(), IrqError> {
    if !owner_pid.is_valid() {
        return Err(IrqError::OwnerPidDead);
    }

    let table = IRQ_TABLE.read();
    let route = table
        .get(irq_vector)
        .as_ref()
        .ok_or(IrqError::NotRegistered)?;

    {
        let handlers = route.handlers.read();
        handlers
            .iter()
            .find(|h| h.reg_id == reg_id && h.owner_pid == owner_pid)
            .ok_or(IrqError::NotOwner)?;
    }

    let current_wave = route.dispatch_generation.load(Ordering::Acquire);
    let is_stale = wave_gen != current_wave;

    if is_stale && !route.source_kind.is_cumulative() {
        return Ok(());
    }

    if !is_stale && result == IrqAckResult::Handled {
        route.handled_count.fetch_add(1, Ordering::AcqRel);
    }

    // AUDIT-IRQ1: saturating update to avoid pending_acks wrapping
    let prev = match route.pending_acks.fetch_update(
        Ordering::AcqRel,
        Ordering::Acquire,
        |val| Some(val.saturating_sub(1)),
    ) {
        Ok(p) => p,
        Err(p) => p,
    };
    if prev == 0 {
        log::warn!(
            "IRQ {} ack_irq underflow (reg_id={}, wave={})",
            irq_vector.as_u8(),
            reg_id,
            wave_gen
        );
        return Ok(());
    }

    let remaining = prev - 1;
    if is_stale {
        if remaining == 0 {
            route.handled_count.store(0, Ordering::Release);
            route.overflow_count.store(0, Ordering::Relaxed);
            route.masked_since.store(0, Ordering::Release);
            route.masked.store(false, Ordering::Release);
            route.soft_alarmed.store(false, Ordering::Relaxed);
        }
        return Ok(());
    }
    if remaining == 0 {
        let all_not_mine = route.handled_count.load(Ordering::Acquire) == 0;

        route.handled_count.store(0, Ordering::Release);
        route.overflow_count.store(0, Ordering::Relaxed);
        route.masked_since.store(0, Ordering::Release);

        if all_not_mine && route.source_kind == IrqSourceKind::IoApicLevel {
            device_server_ipc::notify_unhandled_irq(irq_vector.as_u8());
            route.soft_alarmed.store(false, Ordering::Relaxed);
            return Ok(());
        }

        if route.source_kind == IrqSourceKind::IoApicLevel {
            if let Some(gsi) = route.gsi {
                io_apic::unmask_irq(gsi);
            }
        }

        route.masked.store(false, Ordering::Release);
        route.soft_alarmed.store(false, Ordering::Relaxed);
    }

    Ok(())
}

/// A level line stays active until a driver silences the device. Without a driver it must
/// stay masked: unmasked, it fires again at once, for ever, and the CPU does nothing else.
/// `sys_irq_register_common` unmasks it for the next driver.
fn set_level_line_masked(route: &IrqRoute, masked: bool) {
    route.masked.store(masked, Ordering::Release);
    if let Some(gsi) = route.gsi {
        if masked {
            io_apic::mask_irq(gsi);
        } else {
            io_apic::unmask_irq(gsi);
        }
    }
}

pub fn revoke_all_irq(owner_pid: IrqOwnerPid) -> Result<(), IrqError> {
    if !owner_pid.is_valid() {
        return Ok(());
    }

    let _irq_guard = crate::arch::x86_64::irqs_off();
    let mut table = IRQ_TABLE.write();

    for (_, route_opt) in table.iter_mut() {
        if let Some(route) = route_opt {
            let mut handlers = route.handlers.write();
            let before_len = handlers.len();
            handlers.retain(|h| h.owner_pid != owner_pid);
            let after_len = handlers.len();
            if after_len == before_len {
                continue;
            }

            // The acknowledgements still expected may be those of the dead driver: start again.
            // If the line is still active, the drivers that share it are notified again.
            route.pending_acks.store(0, Ordering::Release);
            route.handled_count.store(0, Ordering::Release);
            route.masked_since.store(0, Ordering::Release);
            route.soft_alarmed.store(false, Ordering::Release);

            if route.source_kind == IrqSourceKind::IoApicLevel {
                set_level_line_masked(route, after_len == 0);
            }

            route.dispatch_generation.fetch_add(1, Ordering::Release);
        }
    }
    Ok(())
}

/// Resets IRQ watchdogs after an ExoPhoenix cycle.
///
/// IRQs can remain masked during freeze/restore; keeping an
/// old `masked_since` would trigger artificial alarms on wakeup.
pub fn reset_all_masked_since() {
    let table = IRQ_TABLE.read();
    for (_, route_opt) in table.iter() {
        let Some(route) = route_opt else {
            continue;
        };

        if route.pending_acks.load(Ordering::Relaxed) > 0
            || route.masked_since.load(Ordering::Relaxed) != 0
        {
            route.masked_since.store(0, Ordering::Release);
            route.soft_alarmed.store(false, Ordering::Relaxed);
        }
    }
}

#[inline(never)]
pub fn dispatch_irq(vector: u8, _error_code: Option<u64>) {
    let irq_vector = IrqVector(vector);

    let table = IRQ_TABLE.read();
    let route = match table.get(irq_vector) {
        Some(r) => r,
        None => {
            // FIX-108: MANDATORY LAPIC EOI, otherwise permanent stall of APIC core
            local_apic::eoi();
            return;
        }
    };

    // STEP 1: BLACKLIST CHECK FIRST (FIX-92 v8)
    if route.overflow_count.load(Ordering::Relaxed) >= MAX_OVERFLOWS {
        local_apic::eoi(); // ALWAYS
        return;
    }

    // STEP 2: Exact EOI / masking depending on mode.
    // On x86_64 SMP, LAPIC EOI MUST execute inside the ISR on the exact CPU that
    // received the interrupt; otherwise LAPIC.ISR[vector] stays set and hardware-blocks
    // the entire interrupt priority class (e.g. PS/2 keyboard 0x21 & mouse 0x2C on
    // class 0x2x) until a potentially-different CPU runs SYS_IRQ_ACK. Because the
    // IOAPIC GSI is masked first, a level-triggered line cannot re-fire until ACK unmasks it.
    match route.source_kind {
        IrqSourceKind::IoApicLevel => {
            if let Some(gsi) = route.gsi {
                io_apic::mask_irq(gsi);
            }
            local_apic::eoi();
            let now = clock_ms();
            let _ =
                route
                    .masked_since
                    .compare_exchange(0, now, Ordering::Release, Ordering::Relaxed);
            route.masked.store(true, Ordering::Release);
        }
        IrqSourceKind::IoApicEdge | IrqSourceKind::Msi | IrqSourceKind::MsiX => {
            local_apic::eoi();
            let now = clock_ms();
            let _ =
                route
                    .masked_since
                    .compare_exchange(0, now, Ordering::Release, Ordering::Relaxed);
            route.masked.store(false, Ordering::Release);
        }
    }

    // STEP 3: Collect handlers without allocation
    let mut eps: [Option<IpcEndpoint>; MAX_HANDLERS_PER_IRQ] = [None; MAX_HANDLERS_PER_IRQ];
    let mut n_eps = 0usize;

    {
        let handlers = route.handlers.read();
        for h in handlers.iter() {
            if n_eps >= MAX_HANDLERS_PER_IRQ {
                break;
            }
            eps[n_eps] = Some(h.endpoint);
            n_eps += 1;
        }
    }
    let n = n_eps as u32;

    if n == 0 {
        route.pending_acks.store(0, Ordering::Release);
        route.handled_count.store(0, Ordering::Release);
        route.masked_since.store(0, Ordering::Release);
        route.soft_alarmed.store(false, Ordering::Release);
        device_server_ipc::notify_unhandled_irq(irq_vector.as_u8());

        // A level line was masked above, and stays so until a driver registers.
        return;
    }

    let wg = route.dispatch_generation.fetch_add(1, Ordering::AcqRel) + 1;

    // STEP 4: Update pending acks and storm detection
    if route.source_kind == IrqSourceKind::IoApicLevel {
        route.pending_acks.store(n, Ordering::Release);
    } else {
        let mut current = route.pending_acks.load(Ordering::Relaxed);
        let mut spin_count = 0u32;
        loop {
            if current > MAX_PENDING_ACKS {
                let now = clock_ms();
                let _ = route.masked_since.compare_exchange(
                    0,
                    now,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
                match route.pending_acks.compare_exchange(
                    current,
                    n,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let ov = route.overflow_count.fetch_add(1, Ordering::Relaxed) + 1;
                        if ov >= MAX_OVERFLOWS {
                            if let Some(gsi) = route.gsi {
                                io_apic::mask_irq(gsi);
                            }
                            route.pending_acks.store(0, Ordering::Release);
                            device_server_ipc::notify_irq_blacklisted(irq_vector.as_u8());
                            return;
                        }
                        device_server_ipc::notify_driver_stall(irq_vector.as_u8());
                        break;
                    }
                    Err(actual) => {
                        current = actual;
                        spin_count += 1;
                        if spin_count >= SPIN_THRESHOLD {
                            return;
                        }
                        core::hint::spin_loop();
                    }
                }
            } else {
                match route.pending_acks.compare_exchange(
                    current,
                    current + n,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(prev) => {
                        if prev == 0 {
                            route.overflow_count.store(0, Ordering::Relaxed);
                        }
                        break;
                    }
                    Err(actual) => {
                        current = actual;
                        spin_count += 1;
                        if spin_count >= SPIN_THRESHOLD {
                            return;
                        }
                        core::hint::spin_loop();
                    }
                }
            }
        }
    }

    // STEP 5: Dispatch notifications (in ISR, this is a non-blocking push into MQ)
    for ep in eps.iter().take(n_eps).flatten() {
        let _ = ipc::send_irq_notification(ep, irq_vector.as_u8(), wg);
    }
}

#[inline]
fn clock_ms() -> u64 {
    monotonic_ns() / 1_000_000
}

pub fn revoke_all_irq_for_pid(target_pid: u32) {
    let _ = revoke_all_irq(IrqOwnerPid(target_pid));
}

#[cfg(test)]
mod tests {
    use super::*;

    const GSI: u32 = 11;

    /// Vector with a level line and one handler per PID, as if a wave was not acknowledged yet.
    fn level_line(vector: u8, pids: &[u32]) {
        let mut table = IRQ_TABLE.write();
        let route = IrqRoute::new(IrqVector(vector), IrqSourceKind::IoApicLevel, Some(GSI), None);
        for &pid in pids {
            route.handlers.write().push(IrqHandler {
                reg_id: pid as u64,
                owner_pid: IrqOwnerPid(pid),
                endpoint: IpcEndpoint { pid, chan_idx: 0, generation: 0, flags: 0 },
            });
        }
        route.masked.store(true, Ordering::Release);
        route.pending_acks.store(pids.len() as u32, Ordering::Release);
        *table.get_mut(IrqVector(vector)) = Some(route);
    }

    fn state(vector: u8) -> (bool, u32, u64) {
        let table = IRQ_TABLE.read();
        let route = table.get(IrqVector(vector)).as_ref().expect("route");
        (
            route.masked.load(Ordering::Acquire),
            route.pending_acks.load(Ordering::Acquire),
            route.dispatch_generation.load(Ordering::Acquire),
        )
    }

    /// The death of a network driver unmasked its line: an endless interrupt storm.
    #[test]
    fn line_without_driver_stays_masked() {
        level_line(0x60, &[901]);
        revoke_all_irq(IrqOwnerPid(901)).expect("revoke");
        assert_eq!(state(0x60), (true, 0, 1));
    }

    /// The acknowledgement of the dead driver would never come.
    #[test]
    fn shared_line_goes_on_for_the_other_driver() {
        level_line(0x61, &[902, 903]);
        revoke_all_irq(IrqOwnerPid(902)).expect("revoke");
        assert_eq!(state(0x61), (false, 0, 1));
    }

    /// A process that has no interrupt does not disturb those of the others.
    #[test]
    fn unrelated_exit_changes_nothing() {
        level_line(0x62, &[904]);
        revoke_all_irq(IrqOwnerPid(905)).expect("revoke");
        assert_eq!(state(0x62), (true, 1, 0));
    }

    /// A driver that was started again could never acknowledge: the kernel expected a number
    /// that it had not given. The line stayed masked, and the driver without interrupts.
    #[test]
    fn a_driver_started_again_gets_its_interrupts() {
        level_line(0x63, &[906]);
        IRQ_TABLE.read().get(IrqVector(0x63)).as_ref().unwrap().dispatch_generation.store(41, Ordering::Release);
        let ack = |reg_id, pid, wave| {
            ack_irq_canonical(IrqVector(0x63), reg_id, IrqOwnerPid(pid), wave, IrqAckResult::Handled)
        };
        // Neither an older registration nor another process.
        assert!(ack(905, 906, 41).is_err() && ack(906, 907, 41).is_err());
        assert_eq!(state(0x63), (true, 1, 41));
        assert!(ack(906, 906, 41).is_ok());
        assert_eq!(state(0x63), (false, 0, 41));
    }
}
