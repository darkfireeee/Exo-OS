//! Kernel capability table, Ring 1 IPC service token registry, and syscall wrappers.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::scheduler::sync::spinlock::SpinLock;

use super::{rights::Rights, table, token, verify};
use crate::security::exokairos::Deadline;

static CAP_INIT_DONE: AtomicBool = AtomicBool::new(false);
static KERNEL_CAP_TABLE: SpinLock<Option<table::CapTable>> = SpinLock::new(None);

const SERVICE_CAP_META_CAPACITY: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServiceCapMeta {
    object_id: token::ObjectId,
    owner_pid: u32,
    target_pid: u32,
    type_tag: token::CapObjectType,
    deadline: Deadline,
}

impl ServiceCapMeta {
    const fn empty() -> Self {
        Self {
            object_id: token::ObjectId::INVALID,
            owner_pid: 0,
            target_pid: 0,
            type_tag: token::CapObjectType::Invalid,
            deadline: Deadline::NEVER,
        }
    }

    #[inline(always)]
    fn is_free(self) -> bool {
        self.object_id == token::ObjectId::INVALID
    }
}

static SERVICE_CAP_META: SpinLock<[ServiceCapMeta; SERVICE_CAP_META_CAPACITY]> =
    SpinLock::new([ServiceCapMeta::empty(); SERVICE_CAP_META_CAPACITY]);

/// Tokens that one process may hold at the same time, out of [`SERVICE_CAP_META_CAPACITY`].
const TOKENS_PER_OWNER: usize = 16;

/// A number that a program cannot guess from its own tokens. Never 0. It fits in the handle that `revoke` takes.
fn alloc_object_id() -> token::ObjectId {
    loop {
        let id = token::ObjectId::from_raw(crate::security::crypto::rng_u64() >> 32);
        if id.as_u64() != 0 && id != token::ObjectId::INVALID && lookup_service_cap_meta(id).is_none() {
            return id;
        }
    }
}

/// Takes the tokens that `is_lost` designates back from everybody.
fn revoke_all(is_lost: impl Fn(&ServiceCapMeta) -> bool) {
    // Most of the time, there is none.
    let next = || SERVICE_CAP_META.lock().iter().find(|meta| !meta.is_free() && is_lost(meta)).map(|meta| meta.object_id);
    while let Some(lost) = next() {
        forget(lost);
    }
}

/// The end of a token: nothing of it stays anywhere.
fn forget(object_id: token::ObjectId) {
    if let Some(table) = KERNEL_CAP_TABLE.lock().as_ref() {
        // Unknown there if it could not be created.
        let _is_known = table.remove(object_id).is_ok();
    }
    remove_service_cap_meta(object_id);
}

/// Called when a process has ended: its tokens, and those that let others speak to it.
pub fn forget_process(pid: u32) {
    if pid != 0 {
        revoke_all(|meta| meta.owner_pid == pid || meta.target_pid == pid);
    }
}

/// Room for one more token of this process: those that time has ended go first, then its oldest ones would have to be
/// given back by the process itself.
fn has_room(owner_pid: u32) -> bool {
    let is_full = || {
        let metas = SERVICE_CAP_META.lock();
        let own = metas.iter().filter(|meta| owner_pid != 0 && !meta.is_free() && meta.owner_pid == owner_pid).count();
        own >= TOKENS_PER_OWNER || !metas.iter().any(|meta| meta.is_free())
    };
    if is_full() {
        revoke_all(|meta| meta.deadline.is_past());
    }
    !is_full()
}

/// Makes a token, that ends by itself unless the kernel holds it.
fn issue(
    owner_pid: u32,
    target_pid: u32,
    rights: Rights,
    type_tag: token::CapObjectType,
) -> Result<token::CapToken, KernelCapError> {
    let deadline = if owner_pid == 0 { Deadline::NEVER } else { Deadline::of(rights).ok_or(KernelCapError::NoRoom)? };
    issue_until(deadline, owner_pid, target_pid, rights, type_tag)
}

/// Makes a token that only ends with its owner, or with the process that it lets speak to.
#[cfg(feature = "phoenix-fault-injection")]
fn issue_without_term(
    owner_pid: u32,
    target_pid: u32,
    rights: Rights,
    type_tag: token::CapObjectType,
) -> Result<token::CapToken, KernelCapError> {
    issue_until(Deadline::NEVER, owner_pid, target_pid, rights, type_tag)
}

fn issue_until(
    deadline: Deadline,
    owner_pid: u32,
    target_pid: u32,
    rights: Rights,
    type_tag: token::CapObjectType,
) -> Result<token::CapToken, KernelCapError> {
    if !has_room(owner_pid) {
        return Err(KernelCapError::NoRoom);
    }
    let object_id = alloc_object_id();
    let granted = KERNEL_CAP_TABLE.lock().as_ref().ok_or(KernelCapError::NotSupported)?.grant(object_id, rights, type_tag);
    let token = granted.map_err(|_| KernelCapError::NoRoom)?;
    let is_noted = {
        let mut metas = SERVICE_CAP_META.lock();
        let free = metas.iter_mut().find(|meta| meta.is_free());
        free.map(|slot| *slot = ServiceCapMeta { object_id, owner_pid, target_pid, type_tag, deadline }).is_some()
    };
    // Nothing would ever take it back.
    if !is_noted {
        forget(object_id);
        return Err(KernelCapError::NoRoom);
    }
    Ok(token)
}

fn lookup_service_cap_meta(object_id: token::ObjectId) -> Option<ServiceCapMeta> {
    let metas = SERVICE_CAP_META.lock();
    for slot in metas.iter() {
        if slot.object_id == object_id {
            return Some(*slot);
        }
    }
    None
}

fn remove_service_cap_meta(object_id: token::ObjectId) {
    let mut metas = SERVICE_CAP_META.lock();
    for slot in metas.iter_mut() {
        if slot.object_id == object_id {
            *slot = ServiceCapMeta::empty();
            return;
        }
    }
}

/// Initializes the capability subsystem (idempotent).
pub fn init_capability_subsystem() {
    if CAP_INIT_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    *KERNEL_CAP_TABLE.lock() = Some(table::CapTable::new());
}

/// Returns true if the subsystem is initialized.
#[inline(always)]
pub fn is_initialized() -> bool {
    CAP_INIT_DONE.load(Ordering::Acquire)
}

/// Error returned by capability syscall wrappers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelCapError {
    NotFound,
    PermissionDenied,
    InvalidArg,
    NotSupported,
    Expired,
    /// This process has too many, or all of them together.
    NoRoom,
}

impl KernelCapError {
    #[inline]
    pub const fn to_kernel_errno(self) -> i32 {
        match self {
            Self::NotFound => -2,         // ENOENT
            Self::PermissionDenied => -1, // EPERM
            Self::InvalidArg => -22,      // EINVAL
            Self::NotSupported => -38,    // ENOSYS
            Self::Expired => -110,        // ETIMEDOUT
            Self::NoRoom => -11,          // EAGAIN
        }
    }
}

/// Creates an IPC service capability for a target endpoint.
pub fn create(
    cap_type: u32,
    rights: u32,
    target_pid: u32,
    owner_pid: u32,
) -> Result<token::CapToken, KernelCapError> {
    if !is_initialized() {
        return Err(KernelCapError::NotSupported);
    }
    if owner_pid == 0 || target_pid == 0 {
        return Err(KernelCapError::InvalidArg);
    }
    let rights_val = Rights::from_bits(rights).ok_or(KernelCapError::InvalidArg)?;
    if cap_type > u16::MAX as u32 {
        return Err(KernelCapError::InvalidArg);
    }
    let obj_type = token::CapObjectType::from_u16(cap_type as u16);
    if obj_type == token::CapObjectType::Invalid {
        return Err(KernelCapError::InvalidArg);
    }
    if obj_type != token::CapObjectType::IpcEndpoint {
        return Err(KernelCapError::NotSupported);
    }
    if !rights_val.contains(Rights::IPC_SEND) {
        return Err(KernelCapError::InvalidArg);
    }
    if rights_val.contains(Rights::IPC_MANAGE) {
        return Err(KernelCapError::PermissionDenied);
    }

    let verdict = crate::security::check_direct_ipc(
        crate::process::core::pid::Pid(owner_pid),
        crate::process::core::pid::Pid(target_pid),
    );
    match verdict {
        crate::security::IpcPolicyResult::Allowed => {}
        crate::security::IpcPolicyResult::Denied
        | crate::security::IpcPolicyResult::UnknownService => {
            return Err(KernelCapError::PermissionDenied);
        }
    }

    issue(owner_pid, target_pid, rights_val, obj_type)
}

/// Mints a Ring 0 kernel-authenticated IPC capability token (`T20-001`).
pub fn mint_kernel_ipc_token(
    target_pid: u32,
    rights: Rights,
) -> Result<token::CapToken, KernelCapError> {
    if !is_initialized() {
        return Err(KernelCapError::NotSupported);
    }
    if target_pid == 0 {
        return Err(KernelCapError::InvalidArg);
    }

    issue(0, target_pid, rights, token::CapObjectType::IpcEndpoint)
}

#[cfg(feature = "phoenix-fault-injection")]
pub fn mint_phoenix_fault_inject_token(owner_pid: u32) -> Result<token::CapToken, KernelCapError> {
    if !is_initialized() {
        return Err(KernelCapError::NotSupported);
    }
    if owner_pid == 0 {
        return Err(KernelCapError::InvalidArg);
    }
    let rights = Rights::IPC_SEND | Rights::IPC_MANAGE;
    // The tests of one run last for minutes, and only a kernel made for them has this.
    issue_without_term(owner_pid, owner_pid, rights, token::CapObjectType::IpcEndpoint)
}

#[cfg(feature = "phoenix-fault-injection")]
pub fn verify_phoenix_fault_inject_token(
    token: token::CapToken,
    caller_pid: u32,
) -> Result<(), KernelCapError> {
    let required = (Rights::IPC_SEND | Rights::IPC_MANAGE).bits();
    let _ = check_token_owner(
        token,
        required,
        caller_pid,
        caller_pid,
        token::CapObjectType::IpcEndpoint as u32,
    )?;
    Ok(())
}

/// Verifies a serialized IPC service token issued via `create()`.
pub fn check_token(
    token: token::CapToken,
    required_rights: u32,
    expected_target_pid: u32,
    expected_type: u32,
) -> Result<token::ObjectId, KernelCapError> {
    if !is_initialized() {
        return Err(KernelCapError::NotSupported);
    }
    if expected_target_pid == 0 || expected_type > u16::MAX as u32 {
        return Err(KernelCapError::InvalidArg);
    }

    let rights = Rights::from_bits(required_rights).ok_or(KernelCapError::InvalidArg)?;
    let expected_type = token::CapObjectType::from_u16(expected_type as u16);
    if expected_type == token::CapObjectType::Invalid {
        return Err(KernelCapError::InvalidArg);
    }

    let guard = KERNEL_CAP_TABLE.lock();
    let table = guard.as_ref().ok_or(KernelCapError::NotSupported)?;
    verify::verify_typed(table, token, rights, expected_type)
        .map_err(|_| KernelCapError::PermissionDenied)?;
    drop(guard);

    let meta = lookup_service_cap_meta(token.object_id()).ok_or(KernelCapError::NotFound)?;
    if meta.target_pid != expected_target_pid || meta.type_tag != expected_type {
        return Err(KernelCapError::PermissionDenied);
    }

    if meta.deadline.is_past() {
        crate::security::exoledger::exo_ledger_append(
            crate::security::exoledger::ActionTag::AccessDenied {
                oid: meta.object_id.as_u64(),
                rights: required_rights,
            },
        );
        // Not told to the shield: whoever shows the token of someone else would have them punished.
        return Err(KernelCapError::Expired);
    }

    Ok(meta.object_id)
}

/// Verifies an IPC service token and its expected owner.
pub fn check_token_owner(
    token: token::CapToken,
    required_rights: u32,
    expected_owner_pid: u32,
    expected_target_pid: u32,
    expected_type: u32,
) -> Result<token::ObjectId, KernelCapError> {
    if expected_owner_pid == 0 {
        return Err(KernelCapError::InvalidArg);
    }
    let object_id = check_token(token, required_rights, expected_target_pid, expected_type)?;
    let meta = lookup_service_cap_meta(token.object_id()).ok_or(KernelCapError::NotFound)?;
    if meta.owner_pid != expected_owner_pid {
        return Err(KernelCapError::PermissionDenied);
    }
    Ok(object_id)
}

/// Revokes a capability by opaque handle.
pub fn revoke_handle(handle: u32) -> Result<(), KernelCapError> {
    revoke_handle_by_caller(0, handle)
}

/// Revokes a capability with verification of caller identity.
pub fn revoke_handle_by_caller(caller_pid: u32, handle: u32) -> Result<(), KernelCapError> {
    if !is_initialized() {
        return Err(KernelCapError::NotSupported);
    }
    let object_id = token::ObjectId::from_raw(handle as u64);

    if caller_pid != 0 && caller_pid != 1 {
        match lookup_service_cap_meta(object_id) {
            Some(meta) => {
                if meta.owner_pid != caller_pid && meta.target_pid != caller_pid {
                    return Err(KernelCapError::PermissionDenied);
                }
            }
            None => {
                return Err(KernelCapError::PermissionDenied);
            }
        }
    }

    forget(object_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: u32 = 51_001;
    const OTHER: u32 = 51_002;
    const SERVER: u32 = 51_003;
    static ONE_AT_A_TIME: spin::Mutex<()> = spin::Mutex::new(());

    fn token_of(owner: u32) -> Result<token::CapToken, KernelCapError> {
        issue(owner, SERVER, Rights::IPC_SEND, token::CapObjectType::IpcEndpoint)
    }

    fn is_good(token: token::CapToken) -> bool {
        check_token(token, Rights::IPC_SEND.bits(), SERVER, token::CapObjectType::IpcEndpoint as u32).is_ok()
    }

    fn started() -> spin::MutexGuard<'static, ()> {
        let guard = ONE_AT_A_TIME.lock();
        init_capability_subsystem();
        crate::security::exokairos::set_test_clock_ns(1_000_000_000);
        [OWNER, OTHER, SERVER].into_iter().for_each(forget_process);
        guard
    }

    /// The table of the kernel kept a place for each token that had ever existed.
    #[test]
    fn a_token_that_is_given_back_leaves_no_trace() {
        let _guard = started();
        for _ in 0..5_000 {
            let token = token_of(OWNER).expect("room for one");
            assert!(is_good(token));
            revoke_handle_by_caller(OWNER, token.object_id().as_u64() as u32).expect("its own token");
            assert!(!is_good(token));
        }
        assert!(token_of(OTHER).is_ok());
    }

    #[test]
    fn one_process_does_not_take_them_all() {
        let _guard = started();
        let held = core::iter::repeat_with(|| token_of(OWNER)).take(500).filter(Result::is_ok).count();
        assert_eq!(held, TOKENS_PER_OWNER);
        let other = token_of(OTHER).expect("room");
        assert!(is_good(other));
        // They end by themselves, and that is said. Not one nanosecond before.
        crate::security::exokairos::set_test_clock_ns(1_999_999_999);
        assert!(is_good(other));
        crate::security::exokairos::set_test_clock_ns(2_000_000_000);
        let late = check_token(other, Rights::IPC_SEND.bits(), SERVER, token::CapObjectType::IpcEndpoint as u32);
        assert_eq!(late, Err(KernelCapError::Expired));
        assert!(token_of(OTHER).is_ok_and(is_good));
        // Without a clock, nobody could tell when: none is given.
        crate::security::exokairos::set_test_clock_ns(0);
        assert_eq!(token_of(OTHER), Err(KernelCapError::NoRoom));
        crate::security::exokairos::set_test_clock_ns(1_000_000_000_000);
        assert!(token_of(OWNER).is_ok());
    }

    #[test]
    fn the_tokens_of_a_dead_process_die_with_it() {
        let _guard = started();
        let [lost, kept] = [OWNER, OTHER].map(|owner| token_of(owner).expect("room"));
        forget_process(OWNER);
        assert!(!is_good(lost) && is_good(kept));
        // Nobody may speak to the next process that has the number of a server that has ended.
        forget_process(SERVER);
        assert!(!is_good(kept));
    }

    #[test]
    fn tokens_cannot_be_guessed_from_others() {
        let _guard = started();
        let ids: [u64; 8] = core::array::from_fn(|_| token_of(OWNER).expect("room").object_id().as_u64());
        assert!(ids.windows(2).all(|pair| pair[0].abs_diff(pair[1]) > 1_000), "{ids:?}");
    }
}
