//! The keys of the crypto server: forgotten before, renewed after.

#[cfg(not(test))]
use core::fmt::Write as _;
use core::sync::atomic::Ordering;

use crate::arch::x86_64::cpu::tsc;
#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;
use super::{FORGE_FAILURE_COUNT, PHOENIX_FALLBACK_EPOCH};
use super::flags::{current_apic_id, handoff_flag_acquire, read_apic_timestamp_ticks};

const CRYPTO_SERVER_ENDPOINT_ID: u64 = 4;
const CRYPTO_PROTOCOL_VERSION: u8 = 3;
const PHOENIX_WAKE_ENTROPY: u32 = 255;
const CRYPTO_REQUEST_PAYLOAD_SIZE: usize = 200;
const CRYPTO_OK: u32 = 0;
const CRYPTO_REPLY_SIZE: usize = 240;
const CRYPTO_REPLY_STATUS_OFFSET: usize = 4;
const CRYPTO_REPLY_VERSION_OFFSET: usize = 14;
const CRYPTO_REPLY_DATA_OFFSET: usize = 16;
pub(super) const PHOENIX_FORCE_CRYPTO_TIMEOUT_NS: u64 = 500_000_000;
pub(super) const RAW_NOWAIT: u32 = 0x0001;

#[repr(C)]
pub(super) struct PhoenixWakeRequest {
    sender_pid: u32,
    msg_type: u32,
    reply_endpoint: u64,
    payload_len: u16,
    version: u8,
    pub(super) flags: u8,
    cap_token: [u8; crate::security::capability::CAP_TOKEN_WIRE_SIZE],
    payload: [u8; CRYPTO_REQUEST_PAYLOAD_SIZE],
}

pub(super) fn phoenix_wake_reply_endpoint(
    entropy: u64,
    timestamp: u64,
) -> Option<crate::ipc::core::types::EndpointId> {
    let cookie = (entropy ^ timestamp ^ 0x0050_484f_454e_4958) & 0x7fff_ffff_ffff_ffff;
    crate::ipc::core::types::EndpointId::new((1u64 << 63) | cookie.max(1))
}

fn wait_crypto_phoenix_ack(
    reply_endpoint: crate::ipc::core::types::EndpointId,
    deadline: u64,
) -> Result<u64, WakeError> {
    let mut reply = [0u8; CRYPTO_REPLY_SIZE];

    loop {
        match crate::ipc::channel::raw::recv_raw(reply_endpoint, &mut reply, RAW_NOWAIT) {
            Ok(n) if n > CRYPTO_REPLY_VERSION_OFFSET => {
                let status = u32::from_le_bytes([
                    reply[CRYPTO_REPLY_STATUS_OFFSET],
                    reply[CRYPTO_REPLY_STATUS_OFFSET + 1],
                    reply[CRYPTO_REPLY_STATUS_OFFSET + 2],
                    reply[CRYPTO_REPLY_STATUS_OFFSET + 3],
                ]);
                if reply[CRYPTO_REPLY_VERSION_OFFSET] == CRYPTO_PROTOCOL_VERSION
                    && status == CRYPTO_OK
                {
                    let epoch = if n >= CRYPTO_REPLY_DATA_OFFSET + 8 {
                        u64::from_le_bytes([
                            reply[CRYPTO_REPLY_DATA_OFFSET],
                            reply[CRYPTO_REPLY_DATA_OFFSET + 1],
                            reply[CRYPTO_REPLY_DATA_OFFSET + 2],
                            reply[CRYPTO_REPLY_DATA_OFFSET + 3],
                            reply[CRYPTO_REPLY_DATA_OFFSET + 4],
                            reply[CRYPTO_REPLY_DATA_OFFSET + 5],
                            reply[CRYPTO_REPLY_DATA_OFFSET + 6],
                            reply[CRYPTO_REPLY_DATA_OFFSET + 7],
                        ])
                    } else {
                        0
                    };
                    let prev_monotone = PHOENIX_FALLBACK_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
                    let monotonic_epoch = if epoch > prev_monotone {
                        PHOENIX_FALLBACK_EPOCH.fetch_max(epoch, Ordering::AcqRel);
                        epoch
                    } else {
                        prev_monotone
                    };
                    return Ok(monotonic_epoch);
                }
                return Err(WakeError::Refused);
            }
            Ok(_) => return Err(WakeError::Refused),
            Err(crate::ipc::core::types::IpcError::WouldBlock)
            | Err(crate::ipc::core::types::IpcError::QueueEmpty) => {
                if crate::scheduler::timer::clock::monotonic_ns() >= deadline {
                    return Err(WakeError::Late);
                }
                unsafe {
                    let _ = crate::scheduler::core::switch::cooperative_reschedule();
                }
            }
            Err(_) => return Err(WakeError::Refused),
        }
    }
}

pub(super) fn phoenix_wake_entropy() -> u64 {
    // Lock-free entropy gathering (respects invariant S1: zero spinlocks in handoff):
    // mixes the generator of the kernel (when nobody holds it) with TSC, APIC ID, SSR handoff state,
    // APIC timer ticks, and forge failure counter, then conditions via BLAKE3.
    let mut pool = [0u8; 56];
    let _is_free = crate::security::crypto::rng_try_fill(&mut pool[0..16]);
    pool[16..24].copy_from_slice(&tsc::read_tsc().to_le_bytes());
    pool[24..32].copy_from_slice(&((current_apic_id() as u64) << 32).to_le_bytes());
    pool[32..40].copy_from_slice(&handoff_flag_acquire().to_le_bytes());
    pool[40..48].copy_from_slice(&(read_apic_timestamp_ticks() as u64).to_le_bytes());
    pool[48..56].copy_from_slice(&(FORGE_FAILURE_COUNT.load(Ordering::Acquire) as u64).to_le_bytes());

    let conditioned = blake3::derive_key("Exo-OS ExoPhoenix wake-entropy v1", &pool);
    u64::from_le_bytes([
        conditioned[0],
        conditioned[1],
        conditioned[2],
        conditioned[3],
        conditioned[4],
        conditioned[5],
        conditioned[6],
        conditioned[7],
    ])
    .max(1)
}

pub(crate) fn find_crypto_server_runtime_pid() -> Option<u32> {
    if let Some(owner_pid) = crate::syscall::table::ipc::endpoint_owner_pid(CRYPTO_SERVER_ENDPOINT_ID)
    {
        if crate::process::is_alive(owner_pid) {
            return Some(owner_pid);
        }
    }
    let mut found = None;
    crate::process::PROCESS_REGISTRY.for_each(|pcb| {
        if found.is_some() || pcb.is_exiting() || !crate::process::is_alive(pcb.pid.0) {
            return;
        }
        let pid = pcb.pid;
        if crate::security::service_class_of(pid) == crate::security::ServiceClass::CryptoServer {
            found = Some(pid.0);
            return;
        }
        let name = pcb.name_snapshot();
        if name.starts_with(b"exo-crypto-serv") || name.starts_with(b"crypto_server") {
            found = Some(pid.0);
        }
    });
    found
}

/// Why nothing says that the keys of before a switch are gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeError {
    NoServer,
    NotSent,
    Refused,
    /// No answer yet.
    Late,
}

/// An order to `crypto_server` to forget its keys.
pub(super) struct Wake {
    server: u32,
    /// Made by the kernel: nobody else can give this order.
    token: u32,
    reply_endpoint: u64,
}

impl Wake {
    fn end(self) {
        crate::ipc::rpc::raw::unregister_ephemeral_reply_cap(self.reply_endpoint);
        // It ends with the server too.
        let _was_there = crate::security::capability::revoke_handle(self.token).is_ok();
    }
}

/// The last one, if the server has not answered it.
static LATE_WAKE: crate::scheduler::sync::spinlock::SpinLock<Option<Wake>> = crate::scheduler::sync::spinlock::SpinLock::new(None);

/// Has `crypto_server` forget its keys, and returns the number of its new epoch. They must end with the switch, whatever the
/// server does.
///
/// Without an answer in time, the order still waits in the mailbox, before all that comes later: it keeps its token, or the
/// server would refuse it and go on with the old keys. A server that leaves two of them without an answer, that refuses one,
/// or whose mailbox stays full, is stopped: its keys are only in its memory, and `init` starts another one.
pub(crate) fn renew_keys(timeout_ns: u64) -> Result<u64, WakeError> {
    let server = find_crypto_server_runtime_pid().ok_or(WakeError::NoServer)?;
    let mut wake = None;
    let answer = ask_to_forget(server, timeout_ns, &mut wake);
    let mut late = LATE_WAKE.lock().take();
    if late.as_ref().is_some_and(|late| late.server != server) {
        late.take().into_iter().for_each(Wake::end);
    }
    if answer == Err(WakeError::Late) && late.is_none() {
        *LATE_WAKE.lock() = wake;
        return answer;
    }
    if answer.is_err() {
        use crate::process::{core::pid::Pid, signal::{default::Signal, delivery::send_signal_to_pid}};
        // It may have ended by itself.
        let _was_there = send_signal_to_pid(Pid(server), Signal::SIGKILL).is_ok();
    }
    // Orders are read in their turn: an answer to this one says that the one before is done too.
    [wake, late].into_iter().flatten().for_each(Wake::end);
    answer
}

fn ask_to_forget(server: u32, timeout_ns: u64, wake: &mut Option<Wake>) -> Result<u64, WakeError> {
    use crate::ipc::{channel::raw, core::types::{EndpointId, IpcError}};
    use crate::security::capability::{mint_kernel_ipc_token, Rights};

    let deadline = crate::scheduler::timer::clock::monotonic_ns().saturating_add(timeout_ns);
    let endpoint = EndpointId::new(CRYPTO_SERVER_ENDPOINT_ID).ok_or(WakeError::NotSent)?;
    let entropy = phoenix_wake_entropy();
    let timestamp = tsc::read_tsc();
    let reply_endpoint = phoenix_wake_reply_endpoint(entropy, timestamp).ok_or(WakeError::NotSent)?;

    // T20-001: a token of the kernel for this server only.
    let token = mint_kernel_ipc_token(server, Rights::IPC_SEND | Rights::IPC_MANAGE).map_err(|_| WakeError::NotSent)?;
    *wake = Some(Wake { server, token: token.object_id().as_u64() as u32, reply_endpoint: reply_endpoint.get() });
    // FIX-02: this server alone may answer, once.
    if !crate::ipc::rpc::raw::register_ephemeral_reply_cap(reply_endpoint.get(), 0, server) || !raw::mailbox_open(reply_endpoint) {
        return Err(WakeError::NotSent);
    }

    let mut request = PhoenixWakeRequest {
        sender_pid: 0,
        msg_type: PHOENIX_WAKE_ENTROPY,
        reply_endpoint: reply_endpoint.get(),
        payload_len: 16,
        version: CRYPTO_PROTOCOL_VERSION,
        flags: 0,
        cap_token: token.to_bytes(),
        payload: [0u8; CRYPTO_REQUEST_PAYLOAD_SIZE],
    };
    request.payload[..8].copy_from_slice(&entropy.to_le_bytes());
    request.payload[8..16].copy_from_slice(&timestamp.to_le_bytes());
    // SAFETY: `request` lives through the calls below, and has no hole between its fields.
    let request_bytes = unsafe {
        core::slice::from_raw_parts((&raw const request).cast::<u8>(), core::mem::size_of::<PhoenixWakeRequest>())
    };
    let answer = loop {
        match raw::send_raw(endpoint, request_bytes, RAW_NOWAIT) {
            Ok(_) => break wait_crypto_phoenix_ack(reply_endpoint, deadline),
            // Programs may fill the mailbox on purpose.
            Err(IpcError::WouldBlock) if crate::scheduler::timer::clock::monotonic_ns() < deadline => {
                // SAFETY: called from a system call, without any lock.
                unsafe { crate::scheduler::core::switch::cooperative_reschedule() };
            }
            Err(_) => break Err(WakeError::NotSent),
        }
    };
    raw::mailbox_close(reply_endpoint);
    answer
}
