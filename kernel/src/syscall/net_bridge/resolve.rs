//! # syscall/net_bridge/resolve.rs — `net_resolve` through the network policy Arbiter
//!
//! Network/TLS plan, phase 4. The kernel copies the name from the caller, stamps
//! who asks (PID, service class, executable identity), and makes one bounded RPC
//! call to `net_policy_server`. The Arbiter answers only after the admissions for
//! the returned addresses are installed in `network_server`, so a `connect` that
//! follows the call cannot race the admission.

use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use exo_abi::errno::{EAGAIN, EFAULT, EINTR, EINVAL, ENAMETOOLONG, ENOENT, ETIMEDOUT};
use exo_abi::NET_RESOLVE_ALL;
use exo_wire::netpolicy::{
    subject_from_image, ResolveReply, ResolveRequest, RESOLVE_MAGIC, RESOLVE_MAX_ADDRS,
    RESOLVE_NAME_MAX, RESOLVE_VERSION,
};

use crate::ipc::core::types::{EndpointId, IpcError};
use crate::process::core::pid::Pid;
use crate::scheduler::timer::clock::monotonic_ns;
use crate::syscall::validation::{copy_from_user, copy_to_user};

use super::{check_net_permission, current_pid};

/// Upper bound on how long a caller waits for the Arbiter (DNS over TLS included).
const RESOLVE_TIMEOUT_NS: u64 = 15_000_000_000;

static ARBITER_ENDPOINT: AtomicU64 = AtomicU64::new(0);

/// Questions that wait for the Arbiter at the same time: of one program, and of all together. Each one holds one of
/// the 64 places where the kernel waits for an answer, that every call to a server needs.
const ASKED_BY_ONE: usize = 4;
const ASKED_AT_ONCE: usize = 16;

/// The programs whose questions are with the Arbiter; 0 for a free place.
type Askers = [u32; ASKED_AT_ONCE];

static ASKERS: Mutex<Askers> = Mutex::new([0; ASKED_AT_ONCE]);

/// The place of one more question of `pid`, if it may ask now.
fn take_a_place(askers: &mut Askers, pid: u32) -> Option<usize> {
    if askers.iter().filter(|&&asker| asker == pid).count() >= ASKED_BY_ONE {
        return None;
    }
    let free = askers.iter().position(|&asker| asker == 0)?;
    askers[free] = pid;
    Some(free)
}

/// A question that is with the Arbiter, until the end of this value.
struct Turn(usize);

impl Turn {
    /// Waits until `pid` may ask, for as long as it would have waited for the answer.
    fn wait(pid: u32) -> Result<Self, i64> {
        let deadline = monotonic_ns().saturating_add(RESOLVE_TIMEOUT_NS);
        loop {
            if let Some(place) = take_a_place(&mut ASKERS.lock(), pid) {
                return Ok(Self(place));
            }
            if monotonic_ns() >= deadline {
                return Err(EAGAIN);
            }
            crate::arch::x86_64::smp::kernel_lock::be_alone();
            if !crate::scheduler::timer::sleep_ns(5_000_000) {
                return Err(EINTR);
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        ASKERS.lock()[self.0] = 0;
    }
}

/// Network policy subject of `pid`'s executable image (0 = none recorded).
pub(in crate::syscall::net_bridge) fn image_subject_of(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(Pid(pid))
        .map(|pcb| subject_from_image(&pcb.image_id()))
        .unwrap_or(0)
}

fn arbiter_endpoint() -> Result<EndpointId, i64> {
    let cached = ARBITER_ENDPOINT.load(Ordering::Acquire);
    if cached != 0 {
        return EndpointId::new(cached).ok_or(EAGAIN);
    }
    let endpoint = crate::ipc::endpoint::lookup_endpoint(b"net_policy_server").ok_or(EAGAIN)?;
    ARBITER_ENDPOINT.store(endpoint.get(), Ordering::Release);
    Ok(endpoint)
}

fn arbiter_errno(err: IpcError) -> i64 {
    match err {
        IpcError::Timeout => ETIMEDOUT,
        IpcError::MessageTooLarge => ENAMETOOLONG,
        _ => {
            // Endpoint gone or restarted: look it up again next time.
            ARBITER_ENDPOINT.store(0, Ordering::Release);
            EAGAIN
        }
    }
}

/// `net_resolve(name, name_len, port, addrs_out, addrs_cap, flags)`.
///
/// Writes up to `addrs_cap` addresses to `addrs_out` and returns how many were written. Without a flag, the
/// IPv4 ones only, of 4 bytes each. With [`NET_RESOLVE_ALL`], all of them, of 16 bytes each, where the IPv4
/// ones are `::ffff:a.b.c.d`. Both in the order of the network.
pub fn net_resolve(
    name_ptr: u64,
    name_len: u64,
    port: u64,
    addrs_out: u64,
    addrs_cap: u64,
    flags: u64,
) -> Result<i64, i64> {
    check_net_permission(crate::syscall::numbers::SYS_NET_RESOLVE)?;
    if flags & !NET_RESOLVE_ALL != 0 || port > u16::MAX as u64 || addrs_out == 0 || addrs_cap == 0 {
        return Err(EINVAL);
    }
    if name_len == 0 {
        return Err(EINVAL);
    }
    if name_len as usize > RESOLVE_NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    let name_len = name_len as usize;
    let cap = (addrs_cap as usize).min(RESOLVE_MAX_ADDRS);

    let req_size = core::mem::size_of::<ResolveRequest>();
    let mut msg = [0u8; core::mem::size_of::<ResolveRequest>() + RESOLVE_NAME_MAX];
    if copy_from_user(
        msg[req_size..].as_mut_ptr(),
        name_ptr as *const u8,
        name_len,
    )
    .is_err()
    {
        return Err(EFAULT);
    }
    if msg[req_size..req_size + name_len].contains(&0) {
        return Err(EINVAL);
    }

    let pid = current_pid();
    let mut image_prefix = [0u8; 16];
    if let Some(pcb) = crate::process::core::registry::PROCESS_REGISTRY.find_by_pid(Pid(pid)) {
        image_prefix.copy_from_slice(&pcb.image_id()[..16]);
    }
    let req = ResolveRequest {
        magic: RESOLVE_MAGIC,
        version: RESOLVE_VERSION,
        flags: 0,
        sender_pid: pid,
        sender_class: crate::security::service_class_of(Pid(pid)) as u8,
        _pad: 0,
        port: port as u16,
        image_prefix,
        name_len: name_len as u16,
        _pad2: [0; 6],
    };
    // SAFETY: `ResolveRequest` is `repr(C)` plain data and `msg` holds at least
    // `size_of::<ResolveRequest>()` bytes.
    unsafe {
        core::ptr::write_unaligned(msg.as_mut_ptr() as *mut ResolveRequest, req);
    }

    let _turn = Turn::wait(pid)?;
    let endpoint = arbiter_endpoint()?;
    let mut reply_buf = [0u8; core::mem::size_of::<ResolveReply>()];
    let n = crate::ipc::rpc::call_raw_with_timeout(
        endpoint,
        0,
        crate::syscall::table::ipc::endpoint_owner_pid(endpoint.get()).unwrap_or(0),
        &msg[..req_size + name_len],
        &mut reply_buf,
        RESOLVE_TIMEOUT_NS,
    )
    .map_err(arbiter_errno)?;
    if n < core::mem::size_of::<ResolveReply>() {
        return Err(EAGAIN);
    }
    // SAFETY: `reply_buf` holds a full `ResolveReply` (checked above); plain data.
    let reply: ResolveReply =
        unsafe { core::ptr::read_unaligned(reply_buf.as_ptr() as *const ResolveReply) };
    if reply.status < 0 {
        return Err(reply.status as i64);
    }
    let all = flags & NET_RESOLVE_ALL != 0;
    let found = reply.addrs.iter().take(reply.count as usize).filter(|ip| all || ip.is_v4());
    let (mut out, mut size, mut count) = ([0u8; RESOLVE_MAX_ADDRS * 16], 0, 0);
    for ip in found.take(cap) {
        let bytes = if all { &ip.0[..] } else { &ip.0[12..] };
        out[size..size + bytes.len()].copy_from_slice(bytes);
        (size, count) = (size + bytes.len(), count + 1);
    }
    if count == 0 {
        // The name exists, with addresses that this program does not know.
        return Err(ENOENT);
    }
    if copy_to_user(addrs_out as *mut u8, out.as_ptr(), size).is_err() {
        return Err(EFAULT);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_one_program_nor_all_of_them_take_every_place() {
        let mut askers = [0; ASKED_AT_ONCE];
        let asked = (0..90).filter(|_| take_a_place(&mut askers, 100).is_some()).count();
        assert_eq!(asked, ASKED_BY_ONE);
        let others = (101..200).filter(|&pid| take_a_place(&mut askers, pid).is_some()).count();
        assert_eq!(others, ASKED_AT_ONCE - ASKED_BY_ONE);
        // Far fewer than the places where the kernel waits for answers.
        assert!(ASKED_AT_ONCE <= 64 / 4);
    }
}
