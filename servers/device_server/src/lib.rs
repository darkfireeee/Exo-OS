#![no_std]

//! # exo-device-server — Stratum 1 GI-03 Device Control Plane (`device_server`, endpoint `6`)
//!
//! Coordinates Ring 1 hardware driver lifecycle without heap allocation:
//! - PCI device registry and bridge topology registration (`SYS_PCI_SET_TOPOLOGY`);
//! - strict class/confinement claim validation and Ring 0 claim issuance (`SYS_PCI_CLAIM`);
//! - multi-device ownership tracking, dead-driver reclamation, and safe driver release;
//! - IOMMU domain fault ledger, bounded wraparound-safe hotplug queue, and capped power backoff.

pub mod claim_validator;
pub mod hotplug;
pub mod iommu_service;
pub mod power;
pub mod protocol;
pub mod registry;

use exo_syscall_abi as syscall;

use claim_validator::{validate_claim_with, ClaimValidationInput};
use hotplug::{DeviceEvent, DeviceEventKind, HotplugQueue};
use iommu_service::IommuLedger;
use power::{PowerPolicyTable, PowerState};
use protocol::{
    read_u32, read_u64, DeviceReply, DEVICE_CLAIM_FLAG_HAS_BDF, DEVICE_MSG_CLAIM,
    DEVICE_MSG_EVENT_POLL, DEVICE_MSG_FAULT, DEVICE_MSG_HEARTBEAT, DEVICE_MSG_POWER_SET,
    DEVICE_MSG_QUERY, DEVICE_MSG_REGISTER_DEVICE, DEVICE_MSG_RELEASE, DEVICE_MSG_STATS,
    DEVICE_QUERY_IOMMU, DEVICE_QUERY_PCI_META, DEVICE_QUERY_POWER, DEVICE_QUERY_REGISTRY,
    DEVICE_QUERY_STATS, DEVICE_REG_FLAG_SET_TOPOLOGY, SERVER_ENDPOINT_ID, SIGNAL_SIGKILL,
    SIGNAL_SIGTERM,
};
use registry::{DeviceRegistration, PciRegistry, MAX_PCI_DEVICES};

/// Kernel syscall abstraction for `device_server` (mockable in host unit tests).
pub trait DeviceOps {
    fn set_pci_topology(&mut self, bdf_raw: u32, parent_bdf_raw: u32) -> i64;
    fn claim_pci_device(
        &mut self,
        phys_base: u64,
        size: u64,
        owner_pid: u32,
        bdf_raw: u32,
        has_bdf: bool,
    ) -> i64;
    fn signal_driver(&mut self, driver_pid: u32, signal: u32) -> i64;
    fn peer_class(&self, pid: u32) -> u8;
    fn peer_restrictions(&self, pid: u32) -> u32;
}

/// Live bare-metal kernel syscall backend.
pub struct KernelDeviceOps;

impl DeviceOps for KernelDeviceOps {
    fn set_pci_topology(&mut self, bdf_raw: u32, parent_bdf_raw: u32) -> i64 {
        // SAFETY: GI-03 admin call passing integer-encoded BDFs to the kernel.
        unsafe {
            syscall::syscall3(
                syscall::SYS_PCI_SET_TOPOLOGY,
                bdf_raw as u64,
                parent_bdf_raw as u64,
                1,
            )
        }
    }

    fn claim_pci_device(
        &mut self,
        phys_base: u64,
        size: u64,
        owner_pid: u32,
        bdf_raw: u32,
        has_bdf: bool,
    ) -> i64 {
        // SAFETY: GI-03 admin call assigning a validated PCI BAR claim to `owner_pid`.
        unsafe {
            syscall::syscall5(
                syscall::SYS_PCI_CLAIM,
                phys_base,
                size,
                owner_pid as u64,
                bdf_raw as u64,
                has_bdf as u64,
            )
        }
    }

    fn signal_driver(&mut self, driver_pid: u32, signal: u32) -> i64 {
        // SAFETY: sends a validated termination signal (`SIGTERM` or `SIGKILL`) to an
        // owned driver process so Ring 0 runs `driver_do_exit()` teardown.
        unsafe { syscall::syscall2(syscall::SYS_KILL, driver_pid as u64, signal as u64) }
    }

    fn peer_class(&self, pid: u32) -> u8 {
        syscall::peer_service_class(pid)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        syscall::peer_restrictions(pid)
    }
}

/// Aggregate read-only control-plane telemetry snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceStatsSnapshot {
    pub registered_devices: u32,
    pub claimed_devices: u32,
    pub active_iommu_domains: u32,
    pub total_faults: u64,
    pub queued_events: u32,
    pub dropped_events: u64,
    pub denied_requests: u32,
}

pub struct DeviceService {
    pub registry: PciRegistry,
    pub hotplug: HotplugQueue,
    pub iommu: IommuLedger,
    pub power: PowerPolicyTable,
    denied_requests: u32,
}

#[inline]
fn is_supervisor(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1 || sender_class == syscall::SVC_EXO_SHIELD
}

/// Returns `true` iff `sender_class` has an authorized inbound IPC edge to `DeviceServer`
/// in `kernel/src/security/ipc_policy.rs`.
#[inline]
fn is_query_allowed_peer(sender_pid: u32, sender_class: u8) -> bool {
    if is_supervisor(sender_pid, sender_class) {
        return true;
    }
    matches!(
        sender_class,
        syscall::SVC_INIT_SERVER
            | syscall::SVC_VIRTIO_DRIVER
            | syscall::SVC_NETWORK_SERVER
            | syscall::SVC_FB_SERVER
            | syscall::SVC_INPUT_SERVER
            | syscall::SVC_PS2_DRIVER
            | syscall::SVC_USB_SERVER
    )
}

#[inline]
fn is_protected_infrastructure_pid<O: DeviceOps>(ops: &O, pid: u32, self_pid: u32) -> bool {
    pid <= 1
        || (self_pid != 0 && pid == self_pid)
        || matches!(
            ops.peer_class(pid),
            syscall::SVC_INIT_SERVER
                | syscall::SVC_MEMORY_SERVER
                | syscall::SVC_VFS_SERVER
                | syscall::SVC_CRYPTO_SERVER
                | syscall::SVC_DEVICE_SERVER
                | syscall::SVC_EXO_SHIELD
        )
}

impl DeviceService {
    pub const fn new() -> Self {
        Self {
            registry: PciRegistry::new(),
            hotplug: HotplugQueue::new(),
            iommu: IommuLedger::new(),
            power: PowerPolicyTable::new(),
            denied_requests: 0,
        }
    }

    pub fn record_denied(&mut self) {
        self.denied_requests = self.denied_requests.saturating_add(1);
    }

    pub fn stats_snapshot(&self) -> DeviceStatsSnapshot {
        let (registered_devices, claimed_devices) = self.registry.counts();
        DeviceStatsSnapshot {
            registered_devices,
            claimed_devices,
            active_iommu_domains: self.iommu.active_count(),
            total_faults: self.iommu.total_faults(),
            queued_events: self.hotplug.len() as u32,
            dropped_events: self.hotplug.dropped_events(),
            denied_requests: self.denied_requests,
        }
    }

    fn stats_reply(&self) -> DeviceReply {
        let s = self.stats_snapshot();
        DeviceReply::ok(
            (s.registered_devices as u64) | ((s.claimed_devices as u64) << 32),
            (s.active_iommu_domains as u64) | ((s.total_faults & 0xFFFF_FFFF) << 32),
            (s.queued_events as u64) | ((s.dropped_events & 0xFFFF_FFFF) << 32),
            s.denied_requests,
        )
    }

    pub fn handle_register_device_with<O: DeviceOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        payload: &[u8],
    ) -> DeviceReply {
        if sender_pid != 1 {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        let phys_base = match read_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let size = match read_u64(payload, 8) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let bdf_raw = match read_u32(payload, 16) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let parent_bdf_raw = match read_u32(payload, 20) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let vendor_device = match read_u32(payload, 24) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let class_code = match read_u32(payload, 28) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let flags = match read_u32(payload, 32) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };

        let registration = DeviceRegistration {
            phys_base,
            size,
            bdf_raw,
            parent_bdf_raw,
            vendor_device,
            class_code,
            flags,
        };

        // Pre-validate all registry invariants before issuing any kernel syscall.
        if let Err(err) = self.registry.can_register_device(
            registration.phys_base,
            registration.size,
            registration.bdf_raw,
            registration.parent_bdf_raw,
            registration.flags,
        ) {
            return DeviceReply::error(err);
        }

        if (registration.flags & DEVICE_REG_FLAG_SET_TOPOLOGY) != 0 {
            let rc = ops.set_pci_topology(registration.bdf_raw, registration.parent_bdf_raw);
            if rc < 0 {
                return DeviceReply::error(rc);
            }
        }

        match self.registry.register_device(&registration) {
            Ok(snapshot) => {
                self.hotplug.push(DeviceEvent::new(
                    DeviceEventKind::Registered,
                    snapshot.bdf_raw,
                    0,
                    snapshot.flags as u64,
                ));
                DeviceReply::ok(
                    snapshot.bdf_raw as u64,
                    snapshot.phys_base,
                    snapshot.size,
                    snapshot.flags,
                )
            }
            Err(err) => DeviceReply::error(err),
        }
    }

    pub fn handle_claim_with<O: DeviceOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        self_pid: u32,
        payload: &[u8],
    ) -> DeviceReply {
        if sender_pid != 1 {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        let phys_base = match read_u64(payload, 0) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let size = match read_u64(payload, 8) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let owner_pid = match read_u32(payload, 16) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let bdf_raw = match read_u32(payload, 20) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let flags = match read_u32(payload, 24) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };

        let claim_input = ClaimValidationInput {
            phys_base,
            size,
            owner_pid,
            owner_class: ops.peer_class(owner_pid),
            owner_restrictions: ops.peer_restrictions(owner_pid),
            self_pid,
            bdf_raw,
            flags,
        };

        if let Err(err) = validate_claim_with(&self.registry, &claim_input) {
            if err == syscall::EPERM {
                self.record_denied();
            }
            return DeviceReply::error(err);
        }

        // Pre-verify local table capacity before invoking Ring 0 `SYS_PCI_CLAIM` so
        // kernel and control-plane state cannot diverge on `ENOSPC`.
        if !self.iommu.can_bind_driver(owner_pid) {
            return DeviceReply::error(syscall::ENOSPC);
        }
        if !self.power.can_track(owner_pid) {
            let registry_ref = &self.registry;
            if !self
                .power
                .reclaim_oldest_released(|pid| registry_ref.owns_any(pid))
            {
                return DeviceReply::error(syscall::ENOSPC);
            }
        }

        let rc = ops.claim_pci_device(
            phys_base,
            size,
            owner_pid,
            bdf_raw,
            (flags & DEVICE_CLAIM_FLAG_HAS_BDF) != 0,
        );
        if rc < 0 {
            return DeviceReply::error(rc);
        }

        match self.registry.assign_owner(owner_pid, bdf_raw) {
            Ok(snapshot) => {
                if let Err(err) = self.iommu.bind_driver(owner_pid, bdf_raw) {
                    return DeviceReply::error(err);
                }
                if let Err(err) = self.power.set_state(owner_pid, PowerState::Active) {
                    return DeviceReply::error(err);
                }
                self.hotplug.push(DeviceEvent::new(
                    DeviceEventKind::Claimed,
                    bdf_raw,
                    owner_pid,
                    0,
                ));
                DeviceReply::ok(
                    snapshot.bdf_raw as u64,
                    snapshot.owner_pid as u64,
                    snapshot.phys_base,
                    snapshot.flags,
                )
            }
            Err(err) => DeviceReply::error(err),
        }
    }

    pub fn handle_release_with<O: DeviceOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> DeviceReply {
        if !is_supervisor(sender_pid, sender_class) {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        let driver_pid = match read_u32(payload, 0) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let signal = match read_u32(payload, 4) {
            Ok(0) => SIGNAL_SIGTERM,
            Ok(SIGNAL_SIGTERM) => SIGNAL_SIGTERM,
            Ok(SIGNAL_SIGKILL) => SIGNAL_SIGKILL,
            Ok(_) => return DeviceReply::error(syscall::EINVAL),
            Err(err) => return DeviceReply::error(err),
        };

        if driver_pid == 0 {
            return DeviceReply::error(syscall::EINVAL);
        }
        if is_protected_infrastructure_pid(ops, driver_pid, self_pid) {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        // Verify ownership BEFORE signalling so unrelated PIDs are never killed.
        if !self.registry.owns_any(driver_pid) {
            return DeviceReply::error(syscall::ENOENT);
        }

        let rc = ops.signal_driver(driver_pid, signal);
        // Tolerate `ESRCH`: if the driver already died, still reclaim its devices and IOMMU slot.
        if rc < 0 && rc != syscall::ESRCH {
            return DeviceReply::error(rc);
        }

        let mut released_bdfs = [0u32; MAX_PCI_DEVICES];
        let (released_count, first_snapshot) =
            self.registry
                .release_all_for_owner(driver_pid, &mut released_bdfs);
        let Some(snapshot) = first_snapshot else {
            return DeviceReply::error(syscall::ENOENT);
        };

        let _unbound = self.iommu.unbind_driver(driver_pid);
        if !self.power.can_track(driver_pid) {
            let registry_ref = &self.registry;
            let _reclaimed = self
                .power
                .reclaim_oldest_released(|pid| registry_ref.owns_any(pid));
        }
        if self.power.can_track(driver_pid) {
            if let Err(err) = self.power.note_release(driver_pid, signal) {
                return DeviceReply::error(err);
            }
        }

        for &bdf in &released_bdfs[..released_count] {
            self.hotplug.push(DeviceEvent::new(
                DeviceEventKind::Released,
                bdf,
                driver_pid,
                signal as u64,
            ));
        }

        let packed_flags =
            (((released_count.min(0xFFFF)) as u32) << 16) | (snapshot.flags & 0xFFFF);
        DeviceReply::ok(
            snapshot.bdf_raw as u64,
            driver_pid as u64,
            signal as u64,
            packed_flags,
        )
    }

    pub fn handle_fault(
        &mut self,
        sender_pid: u32,
        sender_class: u8,
        payload: &[u8],
    ) -> DeviceReply {
        let driver_pid = match read_u32(payload, 0) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let fault_code = match read_u32(payload, 4) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let value0 = match read_u64(payload, 8) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let value1 = match read_u64(payload, 16) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };

        if driver_pid == 0 {
            return DeviceReply::error(syscall::EINVAL);
        }

        // Authenticate before consulting the registry so unprivileged peers cannot probe owners.
        if !is_supervisor(sender_pid, sender_class) && sender_pid != driver_pid {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        let Some(bdf_raw) = self.registry.bdf_of_owner(driver_pid) else {
            return DeviceReply::error(syscall::ENOENT);
        };

        if let Err(err) = self
            .iommu
            .report_fault(driver_pid, fault_code, value0, value1)
        {
            return DeviceReply::error(err);
        }

        self.hotplug.push(DeviceEvent::new(
            DeviceEventKind::Faulted,
            bdf_raw,
            driver_pid,
            value0,
        ));
        DeviceReply::ok(driver_pid as u64, value0, value1, fault_code)
    }

    pub fn handle_event_poll(&mut self, sender_pid: u32, sender_class: u8) -> DeviceReply {
        // Destructive pop from the global hotplug queue is restricted to supervisors.
        if !is_supervisor(sender_pid, sender_class) {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        match self.hotplug.pop() {
            Some(event) => DeviceReply::ok(
                event.bdf_raw as u64,
                event.pid as u64,
                event.value,
                event.kind as u32,
            ),
            None => DeviceReply::error(syscall::EAGAIN),
        }
    }

    pub fn handle_power_set_with<O: DeviceOps>(
        &mut self,
        ops: &O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> DeviceReply {
        if !is_supervisor(sender_pid, sender_class) {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        let driver_pid = match read_u32(payload, 0) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let state_raw = match read_u32(payload, 4) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let value = match read_u64(payload, 8) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };

        if driver_pid == 0 {
            return DeviceReply::error(syscall::EINVAL);
        }
        if is_protected_infrastructure_pid(ops, driver_pid, self_pid) {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        let state = match PowerState::from_u32(state_raw) {
            Some(value_state) => value_state,
            None => return DeviceReply::error(syscall::EINVAL),
        };

        // Only allow power transitions for drivers that own a device or are already tracked.
        let owns = self.registry.owns_any(driver_pid);
        if !owns && !self.power.is_tracked(driver_pid) {
            return DeviceReply::error(syscall::ENOENT);
        }

        let snapshot = match self.power.set_state(driver_pid, state) {
            Ok(snap) => snap,
            Err(err) => return DeviceReply::error(err),
        };
        let bdf_raw = self.registry.bdf_of_owner(driver_pid).unwrap_or(0);
        self.hotplug.push(DeviceEvent::new(
            DeviceEventKind::PowerChanged,
            bdf_raw,
            driver_pid,
            value,
        ));
        DeviceReply::ok(
            driver_pid as u64,
            snapshot.state as u64,
            snapshot.restart_backoff_ms,
            snapshot.last_signal,
        )
    }

    pub fn handle_query(
        &mut self,
        sender_pid: u32,
        sender_class: u8,
        payload: &[u8],
    ) -> DeviceReply {
        if !is_query_allowed_peer(sender_pid, sender_class) {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }

        let selector = match read_u32(payload, 0) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };
        let mode = match read_u32(payload, 4) {
            Ok(value) => value,
            Err(err) => return DeviceReply::error(err),
        };

        match mode {
            DEVICE_QUERY_REGISTRY => match self.registry.snapshot_by_bdf(selector) {
                Some(snapshot) => DeviceReply::ok(
                    (snapshot.bdf_raw as u64) | ((snapshot.parent_bdf_raw as u64) << 32),
                    snapshot.phys_base,
                    snapshot.size,
                    snapshot.owner_pid,
                ),
                None => DeviceReply::error(syscall::ENOENT),
            },
            DEVICE_QUERY_IOMMU => match self.iommu.snapshot(selector) {
                Some(snapshot) => {
                    let packed_faults = ((snapshot.fault_count.min(0xFFFF)) << 16)
                        | (snapshot.last_fault_code & 0xFFFF);
                    DeviceReply::ok(
                        (snapshot.domain_hint as u64) | ((snapshot.device_count as u64) << 32),
                        snapshot.last_fault_value0,
                        snapshot.last_fault_value1,
                        packed_faults,
                    )
                }
                None => DeviceReply::error(syscall::ENOENT),
            },
            DEVICE_QUERY_POWER => match self.power.snapshot(selector) {
                Some(snapshot) => DeviceReply::ok(
                    selector as u64,
                    snapshot.state as u64,
                    snapshot.restart_backoff_ms,
                    snapshot.last_signal,
                ),
                None => DeviceReply::error(syscall::ENOENT),
            },
            DEVICE_QUERY_STATS => self.stats_reply(),
            DEVICE_QUERY_PCI_META => match self.registry.snapshot_by_bdf(selector) {
                Some(snapshot) => DeviceReply::ok(
                    (snapshot.bdf_raw as u64) | ((snapshot.parent_bdf_raw as u64) << 32),
                    (snapshot.vendor_device as u64) | ((snapshot.class_code as u64) << 32),
                    snapshot.size,
                    snapshot.flags,
                ),
                None => DeviceReply::error(syscall::ENOENT),
            },
            _ => DeviceReply::error(syscall::EINVAL),
        }
    }

    pub fn handle_stats(&mut self, sender_pid: u32, sender_class: u8) -> DeviceReply {
        if !is_supervisor(sender_pid, sender_class) {
            self.record_denied();
            return DeviceReply::error(syscall::EPERM);
        }
        self.stats_reply()
    }
}

impl Default for DeviceService {
    fn default() -> Self {
        Self::new()
    }
}

/// Authenticated caller context passed to `dispatch_request_with`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchContext {
    pub sender_pid: u32,
    pub sender_class: u8,
    pub sender_restrictions: u32,
    pub self_pid: u32,
}

/// Dispatches an authenticated IPC request against `service` using `ops`.
///
/// Enforces global security invariants before invoking any handler:
/// 1. Rejects unauthenticated `sender_pid == 0` on all opcodes (`EACCES`).
/// 2. Rejects `EXO_RESTRICT_SANDBOX_FULL` on all opcodes including heartbeat (`EPERM`).
/// 3. Rejects `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes (`EPERM`).
pub fn dispatch_request_with<O: DeviceOps>(
    service: &mut DeviceService,
    ops: &mut O,
    ctx: DispatchContext,
    msg_type: u32,
    payload: &[u8],
) -> DeviceReply {
    if ctx.sender_pid == 0 {
        service.record_denied();
        return DeviceReply::error(syscall::EACCES);
    }

    if (ctx.sender_restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        service.record_denied();
        return DeviceReply::error(syscall::EPERM);
    }

    if msg_type == DEVICE_MSG_HEARTBEAT {
        let stats = service.stats_snapshot();
        return DeviceReply::ok(
            ctx.self_pid as u64,
            SERVER_ENDPOINT_ID,
            (stats.registered_devices as u64) | ((stats.claimed_devices as u64) << 32),
            stats.active_iommu_domains,
        );
    }

    if (ctx.sender_restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0 {
        service.record_denied();
        return DeviceReply::error(syscall::EPERM);
    }

    match msg_type {
        DEVICE_MSG_REGISTER_DEVICE => {
            service.handle_register_device_with(ops, ctx.sender_pid, payload)
        }
        DEVICE_MSG_CLAIM => {
            service.handle_claim_with(ops, ctx.sender_pid, ctx.self_pid, payload)
        }
        DEVICE_MSG_RELEASE => service.handle_release_with(
            ops,
            ctx.sender_pid,
            ctx.sender_class,
            ctx.self_pid,
            payload,
        ),
        DEVICE_MSG_FAULT => service.handle_fault(ctx.sender_pid, ctx.sender_class, payload),
        DEVICE_MSG_EVENT_POLL => service.handle_event_poll(ctx.sender_pid, ctx.sender_class),
        DEVICE_MSG_POWER_SET => service.handle_power_set_with(
            ops,
            ctx.sender_pid,
            ctx.sender_class,
            ctx.self_pid,
            payload,
        ),
        DEVICE_MSG_QUERY => service.handle_query(ctx.sender_pid, ctx.sender_class, payload),
        DEVICE_MSG_STATS => service.handle_stats(ctx.sender_pid, ctx.sender_class),
        _ => DeviceReply::error(syscall::EINVAL),
    }
}

/// Live bare-metal dispatch helper backed by `KernelDeviceOps`.
pub fn dispatch_request(
    service: &mut DeviceService,
    ctx: DispatchContext,
    msg_type: u32,
    payload: &[u8],
) -> DeviceReply {
    let mut ops = KernelDeviceOps;
    dispatch_request_with(service, &mut ops, ctx, msg_type, payload)
}
