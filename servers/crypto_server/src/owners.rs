//! Whose keys these are. The number of a process serves again after its end, and the next process has nothing to do with
//! the first one: what is kept for a client is kept under a name that never serves twice.

use exo_syscall_abi as syscall;

use crate::dispatch::DispatchHooks;
use crate::{keystore, tls, tls_server_key, verify};

/// Set for the kernel, that is known by its token.
const KERNEL: u64 = 1 << 63;
const PID_BITS: u32 = 16;

/// The name of the client `pid`, or `None` if it has ended in the meantime.
pub fn of_process(pid: u32, hooks: &DispatchHooks) -> Option<u64> {
    let identity = (hooks.peer_identity)(pid)?;
    (pid >> PID_BITS == 0 && identity < KERNEL >> PID_BITS).then_some(identity << PID_BITS | u64::from(pid))
}

pub fn of_kernel(token_object: u64) -> u64 {
    KERNEL | token_object
}

/// The number that this client has as a process. 0 for the kernel.
pub fn pid_of(principal: u64) -> u32 {
    if principal & KERNEL != 0 { 0 } else { (principal & ((1 << PID_BITS) - 1)) as u32 }
}

/// True if nobody may use what this client has any more: it has ended, or `exo_shield` has put it in quarantine.
fn is_lost(principal: u64, hooks: &DispatchHooks) -> bool {
    let pid = pid_of(principal);
    pid != 0
        && (of_process(pid, hooks) != Some(principal)
            || (hooks.peer_restrictions)(pid) & syscall::EXO_RESTRICT_SANDBOX_FULL != 0)
}

/// Destroys what is kept for clients that are lost. Returns how many things were destroyed.
pub fn forget_lost(hooks: &DispatchHooks) -> u32 {
    // Most often, everything belongs to the same one.
    let last = core::cell::Cell::new((0, false));
    let is_lost = |principal: u64| {
        if last.get().0 != principal {
            last.set((principal, is_lost(principal, hooks)));
        }
        last.get().1
    };
    keystore::revoke_owners(&is_lost)
        + tls::close_owners(&is_lost)
        + verify::drop_owners(&is_lost)
        + u32::from(tls_server_key::revoke_owner_if(&is_lost))
}
