//! Unit tests for `security::capability` service tokens.

use super::*;
use crate::process::core::pid::Pid;
use crate::security::ipc_policy::{register_service_class, unregister_service, ServiceClass};

static INIT: std::sync::Once = std::sync::Once::new();

fn ensure_capability_init() {
    INIT.call_once(init_capability_subsystem);
}

fn register_test_service(pid: u32, class: ServiceClass) {
    let pid = Pid(pid);
    let _ = unregister_service(pid);
    assert!(register_service_class(pid, class));
}

fn unregister_test_service(pid: u32) {
    let _ = unregister_service(Pid(pid));
}

#[test]
fn service_token_roundtrip_for_allowed_route() {
    ensure_capability_init();
    const CRYPTO_PID: u32 = 1101;
    const VFS_PID: u32 = 1102;

    crate::security::exokairos::set_test_clock_ns(1_000_000_000);
    register_test_service(CRYPTO_PID, ServiceClass::CryptoServer);
    register_test_service(VFS_PID, ServiceClass::VfsServer);

    let token = create(
        CapObjectType::IpcEndpoint as u32,
        Rights::IPC_SEND.bits(),
        CRYPTO_PID,
        VFS_PID,
    )
    .expect("vfs_server -> crypto_server token");

    let verified = check_token(
        token,
        Rights::IPC_SEND.bits(),
        CRYPTO_PID,
        CapObjectType::IpcEndpoint as u32,
    )
    .expect("token accepted");

    assert_eq!(verified, token.object_id());
    let owner_verified = check_token_owner(
        token,
        Rights::IPC_SEND.bits(),
        VFS_PID,
        CRYPTO_PID,
        CapObjectType::IpcEndpoint as u32,
    )
    .expect("owner token accepted");
    assert_eq!(owner_verified, token.object_id());
    assert_eq!(
        check_token_owner(
            token,
            Rights::IPC_SEND.bits(),
            9999,
            CRYPTO_PID,
            CapObjectType::IpcEndpoint as u32,
        ),
        Err(KernelCapError::PermissionDenied)
    );
    let _ = revoke_handle(token.object_id().as_u64() as u32);
    unregister_test_service(CRYPTO_PID);
    unregister_test_service(VFS_PID);
}

#[test]
fn service_token_creation_respects_ipc_policy() {
    ensure_capability_init();
    const CRYPTO_PID: u32 = 1111;
    const NETWORK_PID: u32 = 1112;

    register_test_service(CRYPTO_PID, ServiceClass::CryptoServer);
    register_test_service(NETWORK_PID, ServiceClass::NetworkServer);

    let result = create(
        CapObjectType::IpcEndpoint as u32,
        Rights::IPC_SEND.bits(),
        NETWORK_PID,
        CRYPTO_PID,
    );

    assert_eq!(result, Err(KernelCapError::PermissionDenied));
    unregister_test_service(CRYPTO_PID);
    unregister_test_service(NETWORK_PID);
}

#[test]
fn service_token_revocation_is_effective() {
    ensure_capability_init();
    const OWNER_PID: u32 = 1131;
    const TARGET_PID: u32 = 1132;

    crate::security::exokairos::set_test_clock_ns(1_000_000_000);
    register_test_service(OWNER_PID, ServiceClass::VfsServer);
    register_test_service(TARGET_PID, ServiceClass::CryptoServer);

    let token = create(
        CapObjectType::IpcEndpoint as u32,
        Rights::IPC_SEND.bits(),
        TARGET_PID,
        OWNER_PID,
    )
    .expect("mint service token");

    assert!(check_token(
        token,
        Rights::IPC_SEND.bits(),
        TARGET_PID,
        CapObjectType::IpcEndpoint as u32,
    )
    .is_ok());

    revoke_handle(token.object_id().as_u64() as u32).expect("revoke");

    assert!(check_token(
        token,
        Rights::IPC_SEND.bits(),
        TARGET_PID,
        CapObjectType::IpcEndpoint as u32,
    )
    .is_err());

    unregister_test_service(OWNER_PID);
    unregister_test_service(TARGET_PID);
}

/// Tokens come and go in any order: one that was taken back never comes to life again, and the others are not lost.
#[test]
fn a_table_that_has_lost_tokens_still_finds_the_others() {
    let table = super::table::CapTable::<{ super::table::CAP_TABLE_CAPACITY }>::new();
    let mut held = alloc::collections::BTreeSet::new();
    let mut state = 7u64;
    let mut random = |below: u64| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % below
    };
    for step in 0..20_000 {
        let id = random(900);
        let object = super::token::ObjectId::from_raw(id);
        if held.contains(&id) {
            table.remove(object).unwrap_or_else(|_| panic!("step {step}: {id} cannot be taken back"));
            held.remove(&id);
        } else if held.len() < 400 {
            table.grant(object, Rights::IPC_SEND, CapObjectType::IpcEndpoint).expect("room");
            held.insert(id);
        }
        let probe = random(900);
        assert_eq!(table.contains(super::token::ObjectId::from_raw(probe)), held.contains(&probe), "step {step}: {probe}");
    }
    assert_eq!(table.len(), held.len());
}
