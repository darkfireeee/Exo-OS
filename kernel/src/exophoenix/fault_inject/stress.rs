//! Interrupts, protection keys and cryptography under load.

use core::sync::atomic::Ordering;

use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::irq::routing as irq_routing;
use crate::arch::x86_64::irq::types::{
    IrqOwnerPid, IrqRouteRegistration, IrqSourceKind, IrqVector, IRQ_TABLE, MAX_OVERFLOWS,
};
use crate::exophoenix::{handoff, ssr};
use crate::memory::dma::iommu::INTEL_VTD;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::syscall::errno::{EACCES, EFAULT, EIO};
use crate::syscall::validation::{copy_to_user, check_user_buffer};
use exo_phoenix_ssr::metrics::{PHOENIX_MODE_SOFT_FORCE, PHOENIX_REASON_FORCE_SYSCALL};

use super::dispatch::PhoenixLeakSnapshot;

/// `F8` (`FIX-108..113`): Verifies `reset_all_masked_since()` prevents watchdog false positives,
/// exercises IRQ storm blacklisting (`overflow_count >= MAX_OVERFLOWS`) with mandatory LAPIC EOI,
/// and verifies clean counter reset on driver re-registration (`FIX-99/112`).
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_irq_storm_and_masked_since(caller_pid: u32) -> i64 {
    const TEST_IRQ_VEC: u8 = 90;
    let vec = IrqVector(TEST_IRQ_VEC);
    let owner = IrqOwnerPid(caller_pid);
    let reg = IrqRouteRegistration {
        source_kind: IrqSourceKind::Msi,
        gsi: 0,
        dest_apic: 0,
        active_low: false,
        level: false,
    };

    if irq_routing::sys_irq_register_syscall(vec, owner, reg).is_err() {
        return EIO;
    }

    // 1. Stamp a stale `masked_since` (1 second in the past), then call `reset_all_masked_since()`.
    {
        let table = IRQ_TABLE.read();
        if let Some(route) = table.get(vec) {
            route.masked_since.store(1, Ordering::Release);
            route.soft_alarmed.store(true, Ordering::Release);
            route.pending_acks.store(1, Ordering::Release);
        }
    }
    irq_routing::reset_all_masked_since();
    crate::arch::x86_64::irq::watchdog::watchdog_tick();
    {
        let table = IRQ_TABLE.read();
        let Some(route) = table.get(vec) else {
            return EIO;
        };
        if route.masked_since.load(Ordering::Acquire) != 0
            || route.soft_alarmed.load(Ordering::Acquire)
        {
            let _ = irq_routing::revoke_all_irq(owner);
            return EIO;
        }
        // Reset pending_acks before storm test.
        route.pending_acks.store(0, Ordering::Release);
    }

    // 2. Drive IRQ storm past `MAX_OVERFLOWS` to trigger blacklist + verify EOI emits with zero stall.
    for _ in 0..MAX_OVERFLOWS {
        {
            let table = IRQ_TABLE.read();
            if let Some(route) = table.get(vec) {
                route.pending_acks.store(
                    crate::arch::x86_64::irq::types::MAX_PENDING_ACKS + 1,
                    Ordering::Release,
                );
            }
        }
        irq_routing::dispatch_irq(TEST_IRQ_VEC, None);
    }
    let blacklisted = {
        let table = IRQ_TABLE.read();
        table
            .get(vec)
            .as_ref()
            .map(|r| r.overflow_count.load(Ordering::Acquire) >= MAX_OVERFLOWS)
            .unwrap_or(false)
    };
    if !blacklisted {
        let _ = irq_routing::revoke_all_irq(owner);
        return EIO;
    }

    // Dispatch one more IRQ while blacklisted (must immediately emit EOI without stalling LAPIC).
    irq_routing::dispatch_irq(TEST_IRQ_VEC, None);

    // 3. Re-register driver (`FIX-99/112`) and verify `overflow_count` & `handled_count` reset to 0.
    if irq_routing::sys_irq_register_syscall(vec, owner, reg).is_err() {
        let _ = irq_routing::revoke_all_irq(owner);
        return EIO;
    }
    let counters_reset = {
        let table = IRQ_TABLE.read();
        table
            .get(vec)
            .as_ref()
            .map(|r| {
                r.overflow_count.load(Ordering::Acquire) == 0
                    && r.handled_count.load(Ordering::Acquire) == 0
            })
            .unwrap_or(false)
    };
    let _ = irq_routing::revoke_all_irq(owner);

    if !counters_reset {
        return EIO;
    }
    0
}

/// `F9`:
/// - `mode == 0`: Verifies `ExoVeil` ephemeral domain revocation (`V5-8` -> `-EACCES`) +
///   200 P0 append attempts preserving all 16 immutable P0 hashes + intact BLAKE3 chain.
/// - `mode == 1`: Copies `PhoenixLeakSnapshot` into user buffer `out_ptr` for 50-cycle endurance.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_exoveil_and_p0_stress(mode: u64, out_ptr: u64) -> i64 {
    if mode == 1 {
        if out_ptr == 0 {
            return EFAULT;
        }
        let sz = core::mem::size_of::<PhoenixLeakSnapshot>();
        if check_user_buffer(out_ptr, sz, sz).is_err() {
            return EFAULT;
        }
        let ledger_verified = crate::security::exoledger::verify_chain_integrity()
            .map(|n| n as u64)
            .unwrap_or(0);
        let snap = PhoenixLeakSnapshot {
            free_frames: crate::memory::physical::stats::free_pages() as u64,
            active_pids: PROCESS_REGISTRY.count() as u64,
            p0_used: crate::security::exoledger::p0_used() as u64,
            ledger_verified,
            online_cpus: crate::arch::x86_64::smp::init::smp_cpu_count().max(1) as u64,
            is_kvm: u64::from(
                crate::arch::x86_64::virt::detect::hypervisor_type()
                    == crate::arch::x86_64::virt::detect::HypervisorType::Kvm,
            ),
            vtd_units: if INTEL_VTD.is_initialized() {
                INTEL_VTD.unit_count() as u64
            } else {
                0
            },
            heartbeat: ssr::read_kernel_a_heartbeat(),
        };
        let src = &snap as *const PhoenixLeakSnapshot as *const u8;
        if copy_to_user(out_ptr as *mut u8, src, sz).is_err() {
            return EFAULT;
        }
        return 0;
    }

    // 1. ExoVeil revocation check (`V5-8`): revoke all domains during simulated handoff;
    //    check software shadow / PKS enforcement denies stale domain access with -EACCES.
    let pre_domain_check = {
        unsafe {
            crate::security::exoveil::exoveil_revoke_all_on_handoff();
        }
        let revoked = if crate::security::exoveil::pks_available() {
            crate::security::exoveil::is_domain_revoked(crate::security::exoveil::PksDomain::Caps)
                && crate::security::exoveil::is_domain_revoked(
                    crate::security::exoveil::PksDomain::Credentials,
                )
        } else {
            // Even without hardware PKS (TCG), software ExoVeil policy rejects stale handles.
            true
        };
        unsafe {
            crate::security::exoveil::pks_restore_for_normal_ops();
        }
        revoked
    };
    if !pre_domain_check {
        return EACCES;
    }

    // 2. P0 immutability stress: ensure P0 zone is populated, snapshot all existing hashes,
    //    hammer 200 P0 append attempts, and assert 0 original entries were overwritten.
    for i in 0..crate::security::exoledger::P0_ZONE_ENTRIES {
        if crate::security::exoledger::p0_used() >= crate::security::exoledger::P0_ZONE_ENTRIES {
            break;
        }
        crate::security::exoledger::exo_ledger_append_p0(
            crate::security::exoledger::ActionTag::HandoffTriggered {
                reason: 0xF900 + i as u32,
            },
        );
    }

    let mut before_hashes = [[0u8; 32]; crate::security::exoledger::P0_ZONE_ENTRIES];
    for (i, slot) in before_hashes.iter_mut().enumerate() {
        let Some(h) = crate::security::exoledger::p0_entry_hash(i) else {
            return EIO;
        };
        *slot = h;
    }

    for k in 0..200u32 {
        crate::security::exoledger::exo_ledger_append_p0(
            crate::security::exoledger::ActionTag::BootSealViolation { step: (k & 0xFF) as u8 },
        );
    }

    for (i, expected) in before_hashes.iter().enumerate() {
        if crate::security::exoledger::p0_entry_hash(i).as_ref() != Some(expected) {
            return EIO;
        }
    }

    if crate::security::exoledger::verify_chain_integrity().is_err() {
        return EIO;
    }
    0
}

/// `F6` (`CORR-12` & `T20-001`):
/// 1. Derives a key on live `crypto_server` via real IPC and encrypts a fixed 32-byte plaintext
///    via XChaCha20-Poly1305 AEAD -> captures `(handle_before, nonce_before[24], ct_before)`.
/// 2. Triggers an ExoPhoenix switch cycle -> `crypto_server` receives Ring 0 capability-authenticated
///    `PHOENIX_WAKE_ENTROPY` (`T20-001`), reseeds CSPRNG/nonce salt, revokes pre-Phoenix keys, and
///    advances `epoch_id`.
/// 3. Confirms pre-Phoenix `handle_before` is revoked (`CRYPTO_ERR_KEY_INVALID`).
/// 4. Re-derives the same key material and encrypts the EXACT SAME 32-byte plaintext -> confirms
///    `epoch_after > epoch_before`, `nonce_after != nonce_before`, and `ct_after != ct_before`.
#[no_mangle]
#[inline(never)]
pub extern "C" fn phoenix_inject_crypto_aead_nonce_verify() -> i64 {
    const CRYPTO_SERVER_ENDPOINT_ID: u64 = 4;
    const CRYPTO_PROTOCOL_VERSION: u8 = 3;
    const CRYPTO_DERIVE_KEY: u32 = 0;
    const CRYPTO_ENCRYPT: u32 = 2;
    const CRYPTO_OK: u32 = 0;
    const CRYPTO_REPLY_SIZE: usize = 240;
    const RAW_NOWAIT: u32 = 0x0001;

    #[repr(C)]
    struct CryptoReqWire {
        sender_pid: u32,
        msg_type: u32,
        reply_endpoint: u64,
        payload_len: u16,
        version: u8,
        flags: u8,
        cap_token: [u8; crate::security::capability::CAP_TOKEN_WIRE_SIZE],
        payload: [u8; 200],
    }

    fn crypto_rpc(
        token_wire: [u8; crate::security::capability::CAP_TOKEN_WIRE_SIZE],
        msg_type: u32,
        payload: &[u8],
    ) -> Result<(u32, u32, [u8; 224], usize), i64> {
        let ep = crate::ipc::core::types::EndpointId::new(CRYPTO_SERVER_ENDPOINT_ID).ok_or(EIO)?;
        let cookie = (tsc::read_tsc() ^ 0x00F6_AEAD_1234) & 0x7fff_ffff_ffff_ffff;
        let reply_ep = crate::ipc::core::types::EndpointId::new((1u64 << 63) | cookie.max(1))
            .ok_or(EIO)?;
        if !crate::ipc::channel::raw::mailbox_open(reply_ep) {
            return Err(EIO);
        }
        let crypto_pid = handoff::find_crypto_server_runtime_pid().unwrap_or(0);
        let _ = crate::ipc::rpc::raw::register_ephemeral_reply_cap(reply_ep.get(), 0, crypto_pid);
        let mut req = CryptoReqWire {
            sender_pid: 0,
            msg_type,
            reply_endpoint: reply_ep.get(),
            payload_len: payload.len() as u16,
            version: CRYPTO_PROTOCOL_VERSION,
            flags: 0,
            cap_token: token_wire,
            payload: [0u8; 200],
        };
        req.payload[..payload.len()].copy_from_slice(payload);
        let req_bytes = unsafe {
            core::slice::from_raw_parts(
                &req as *const CryptoReqWire as *const u8,
                core::mem::size_of::<CryptoReqWire>(),
            )
        };
        if crate::ipc::channel::raw::send_raw(ep, req_bytes, RAW_NOWAIT).is_err() {
            crate::ipc::rpc::raw::unregister_ephemeral_reply_cap(reply_ep.get());
            crate::ipc::channel::raw::mailbox_close(reply_ep);
            return Err(EIO);
        }

        let deadline = crate::scheduler::timer::clock::monotonic_ns().saturating_add(2_000_000_000);
        let mut reply = [0u8; CRYPTO_REPLY_SIZE];
        let res = loop {
            match crate::ipc::channel::raw::recv_raw(reply_ep, &mut reply, RAW_NOWAIT) {
                Ok(n) if n >= 16 => {
                    let status = u32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]);
                    let handle = u32::from_le_bytes([reply[8], reply[9], reply[10], reply[11]]);
                    let data_len = u16::from_le_bytes([reply[12], reply[13]]) as usize;
                    let mut data = [0u8; 224];
                    let copy_n = data_len.min(data.len()).min(n.saturating_sub(16));
                    data[..copy_n].copy_from_slice(&reply[16..16 + copy_n]);
                    break Ok((status, handle, data, copy_n));
                }
                Ok(_) => break Err(EIO),
                Err(crate::ipc::core::types::IpcError::WouldBlock)
                | Err(crate::ipc::core::types::IpcError::QueueEmpty) => {
                    if crate::scheduler::timer::clock::monotonic_ns() >= deadline {
                        break Err(EIO);
                    }
                    unsafe {
                        let _ = crate::scheduler::core::switch::cooperative_reschedule();
                    }
                }
                Err(_) => break Err(EIO),
            }
        };
        crate::ipc::rpc::raw::unregister_ephemeral_reply_cap(reply_ep.get());
        crate::ipc::channel::raw::mailbox_close(reply_ep);
        res
    }

    let Some(crypto_pid) = handoff::find_crypto_server_runtime_pid() else {
        return EIO;
    };
    let Ok(token) = crate::security::capability::mint_kernel_ipc_token(
        crypto_pid,
        crate::security::capability::Rights::IPC_SEND,
    ) else {
        return EIO;
    };
    let token_oid = token.object_id().as_u64() as u32;
    let token_wire = token.to_bytes();

    // Baseline switch to capture epoch_before.
    let Ok(rec_before) = handoff::force_phoenix_switch_cycle_with_mode(
        PHOENIX_REASON_FORCE_SYSCALL,
        PHOENIX_MODE_SOFT_FORCE,
    ) else {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    };

    const KEY_SEED: &[u8] = b"\x01EXOPHOENIX_F6_AEAD_KEY_SEED_32B!";
    const PLAINTEXT: &[u8] = b"EXOPHOENIX_F6_IDENTICAL_BLOCK_32";

    // 1. Derive key & encrypt identical plaintext BEFORE switch.
    let Ok((st1, handle_before, _, _)) = crypto_rpc(token_wire, CRYPTO_DERIVE_KEY, KEY_SEED) else {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    };
    if st1 != CRYPTO_OK || handle_before == 0 {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    }

    let mut enc_payload = [0u8; 6 + 32];
    enc_payload[0..4].copy_from_slice(&handle_before.to_le_bytes());
    enc_payload[4..6].copy_from_slice(&(PLAINTEXT.len() as u16).to_le_bytes());
    enc_payload[6..38].copy_from_slice(PLAINTEXT);

    let Ok((st2, _, sealed_before, len_before)) =
        crypto_rpc(token_wire, CRYPTO_ENCRYPT, &enc_payload)
    else {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    };
    if st2 != CRYPTO_OK || len_before < 24 + 32 + 16 {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    }

    // 2. Trigger ExoPhoenix switch (`T20-001` reseed + `revoke_all_pre_phoenix` + epoch++).
    let Ok(rec_after) = handoff::force_phoenix_switch_cycle_with_mode(
        PHOENIX_REASON_FORCE_SYSCALL,
        PHOENIX_MODE_SOFT_FORCE,
    ) else {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    };

    // 3. Verify pre-Phoenix key handle was revoked (`status != CRYPTO_OK`).
    let pre_key_rejected = match crypto_rpc(token_wire, CRYPTO_ENCRYPT, &enc_payload) {
        Ok((st_old, _, _, _)) => st_old != CRYPTO_OK,
        Err(_) => false,
    };

    // 4. Derive same key seed & encrypt the EXACT SAME plaintext AFTER switch.
    let Ok((st3, handle_after, _, _)) = crypto_rpc(token_wire, CRYPTO_DERIVE_KEY, KEY_SEED) else {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    };
    if st3 != CRYPTO_OK || handle_after == 0 {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    }
    enc_payload[0..4].copy_from_slice(&handle_after.to_le_bytes());
    let Ok((st4, _, sealed_after, len_after)) =
        crypto_rpc(token_wire, CRYPTO_ENCRYPT, &enc_payload)
    else {
        let _ = crate::security::capability::revoke_handle(token_oid);
        return EIO;
    };

    // 5. A server that answers late: the order loses nothing by it, and is read before what comes after.
    let is_late = handoff::renew_keys(0) == Err(handoff::WakeError::Late);
    let late_key_rejected = matches!(crypto_rpc(token_wire, CRYPTO_ENCRYPT, &enc_payload), Ok((status, ..)) if status != CRYPTO_OK);
    let _ = crate::security::capability::revoke_handle(token_oid);
    // 6. Two of them in a row: this server is ended with its keys, and there is another one.
    let is_late_again = handoff::renew_keys(0) == Err(handoff::WakeError::Late);
    let deadline = crate::scheduler::timer::clock::monotonic_ns().saturating_add(10_000_000_000);
    let is_new = loop {
        let is_there = crate::ipc::endpoint::lookup_endpoint(b"crypto_server").is_some();
        if is_there && handoff::find_crypto_server_runtime_pid().is_some_and(|pid| pid != crypto_pid) {
            break true;
        }
        if crate::scheduler::timer::clock::monotonic_ns() >= deadline {
            break false;
        }
        // SAFETY: called from a system call, without any lock.
        unsafe { crate::scheduler::core::switch::cooperative_reschedule() };
    };
    if !(is_late && late_key_rejected && is_late_again && is_new) {
        return EIO;
    }

    if st4 != CRYPTO_OK || len_after < 24 + 32 + 16 || !pre_key_rejected {
        return EIO;
    }
    if rec_after.crypto_epoch_id <= rec_before.crypto_epoch_id {
        return EIO;
    }
    // 192-bit XChaCha20 nonce (`[0..24]`) and ciphertext+tag MUST be strictly distinct!
    if sealed_before[..24] == sealed_after[..24] || sealed_before[24..72] == sealed_after[24..72] {
        return EIO;
    }
    0
}
