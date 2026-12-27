//! Unit tests of `crypto_server`.

use core::sync::atomic::Ordering;
use exo_crypto_server::derive;
use exo_crypto_server::dispatch::{self, DispatchHooks, RUNTIME_PID};
use exo_crypto_server::keystore::{self, KeyType, KEY_SIZE};
use exo_crypto_server::verify::{
    self, VERIFY_OP_ABORT, VERIFY_OP_BEGIN, VERIFY_OP_FINAL, VERIFY_OP_UPDATE,
};
use exo_crypto_server::wire::{
    self, CryptoRequest, CRYPTO_DECRYPT, CRYPTO_DERIVE_KEY, CRYPTO_ENCRYPT, CRYPTO_ERR_ARGS,
    CRYPTO_ERR_AUTH, CRYPTO_ERR_CAP, CRYPTO_ERR_CRYPTO_FAULT, CRYPTO_ERR_KEY_INVALID,
    CRYPTO_HASH, CRYPTO_KEY_REVOKE, CRYPTO_KEY_ROTATE, CRYPTO_OK, CRYPTO_PROTOCOL_VERSION,
    CRYPTO_RANDOM, CRYPTO_REQUEST_PAYLOAD_SIZE, CRYPTO_SIGN, CRYPTO_VERIFY, PHOENIX_WAKE_ENTROPY,
};
use exo_crypto_server::xchacha20::{self, NONCE_SIZE, OVERHEAD, TAG_SIZE};
use exo_syscall_abi::{
    ExoCapTokenWire, EXO_CAP_RIGHT_IPC_MANAGE, EXO_CAP_RIGHT_IPC_SEND,
    EXO_RESTRICT_NO_RING1_CRITICAL_IPC, EXO_RESTRICT_SANDBOX_FULL,
};
use std::sync::Mutex;

static CRYPTO_TEST_LOCK: Mutex<()> = Mutex::new(());

fn make_token(oid: u64, rights: u32) -> ExoCapTokenWire {
    let mut tok = ExoCapTokenWire::empty();
    tok.bytes[0..8].copy_from_slice(&oid.to_ne_bytes());
    tok.bytes[8..12].copy_from_slice(&rights.to_ne_bytes());
    tok
}

fn make_request(
    sender_pid: u32,
    msg_type: u32,
    token: ExoCapTokenWire,
    payload: &[u8],
) -> CryptoRequest {
    let mut req = CryptoRequest {
        sender_pid,
        msg_type,
        reply_endpoint: ((sender_pid as u64) << 32) | 1,
        payload_len: payload.len() as u16,
        version: CRYPTO_PROTOCOL_VERSION,
        flags: 0,
        cap_token: token,
        payload: [0u8; CRYPTO_REQUEST_PAYLOAD_SIZE],
    };
    req.payload[..payload.len()].copy_from_slice(payload);
    req
}

fn mock_cap_check_by_rights(
    token: &ExoCapTokenWire,
    required_rights: u32,
    _target_pid: u32,
    _expected_type: u32,
) -> i64 {
    if token.is_empty() {
        return -13;
    }
    let granted = u32::from_ne_bytes([
        token.bytes[8],
        token.bytes[9],
        token.bytes[10],
        token.bytes[11],
    ]);
    if (granted & required_rights) == required_rights {
        0
    } else {
        -13
    }
}

fn mock_no_restrictions(_pid: u32) -> u32 {
    0
}

fn mock_sandboxed_restrictions(_pid: u32) -> u32 {
    EXO_RESTRICT_SANDBOX_FULL
}

fn mock_no_ring1_ipc_restrictions(_pid: u32) -> u32 {
    EXO_RESTRICT_NO_RING1_CRITICAL_IPC
}

fn mock_failing_random(_buf: &mut [u8]) -> bool {
    false
}

const TEST_HOOKS_OK: DispatchHooks = DispatchHooks {
    cap_check: mock_cap_check_by_rights,
    peer_restrictions: mock_no_restrictions,
    peer_identity: |pid| Some(1000 + pid as u64),
    report_theft: |_| {},
    get_random: exo_crypto_server::secure_random,
    get_hw_random: exo_crypto_server::secure_random,
};

/// What a client gives is not its key: another client, another use or another start of the server make another one.
#[test]
fn a_derived_key_is_bound_to_the_server_the_client_and_the_use() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    let make = |material: &[u8], owner, key_type| derive::derive(material, owner, key_type, exo_crypto_server::secure_random).unwrap();
    let key = make(b"material", 1, KeyType::Encryption);
    assert_eq!(key, make(b"material", 1, KeyType::Encryption));
    let others = [make(b"materiaL", 1, KeyType::Encryption), make(b"material", 2, KeyType::Encryption), make(b"material", 1, KeyType::Signing)];
    assert!(!others.contains(&key) && key != [0; KEY_SIZE]);
    derive::renew();
    assert_ne!(key, make(b"material", 1, KeyType::Encryption));
    derive::renew();
    assert_eq!(derive::derive(b"material", 1, KeyType::Encryption, mock_failing_random), None);
}

/// The same bytes as an encryption key and as the seed of a signature would tell about each other.
#[test]
fn a_key_has_one_use() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    keystore::keystore_init();
    let ask = |kind, payload: &[u8]| dispatch::handle_request_with(&make_request(13, kind, make_token(7, EXO_CAP_RIGHT_IPC_SEND), payload), &TEST_HOOKS_OK);
    let [signs, encrypts] = [b"\x00same words", b"\x01same words"].map(|payload| ask(CRYPTO_DERIVE_KEY, payload).key_handle);
    let with = |key: u32| [&key.to_le_bytes()[..], &4u16.to_le_bytes(), b"data"].concat();
    assert_eq!(ask(CRYPTO_SIGN, &with(signs)).status, CRYPTO_OK);
    let sealed = ask(CRYPTO_ENCRYPT, &with(encrypts));
    assert_eq!(sealed.status, CRYPTO_OK);
    let mut changed = [&encrypts.to_le_bytes()[..], &sealed.data_len.to_le_bytes(), &sealed.data[..sealed.data_len.into()]].concat();
    assert_eq!(ask(CRYPTO_DECRYPT, &changed).data[..4], *b"data");
    *changed.last_mut().unwrap() ^= 1;
    assert_eq!(ask(CRYPTO_DECRYPT, &changed).status, CRYPTO_ERR_AUTH);
    assert_eq!(ask(CRYPTO_ENCRYPT, &with(signs)).status, CRYPTO_ERR_KEY_INVALID);
    assert_eq!(ask(CRYPTO_SIGN, &with(encrypts)).status, CRYPTO_ERR_KEY_INVALID);
    assert_eq!(ask(CRYPTO_DERIVE_KEY, b"\x02no such use").status, CRYPTO_ERR_ARGS);
    keystore::keystore_init();
}


#[test]
fn test_keystore_opaque_handles_owner_isolation_rotation_and_revocation() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    keystore::keystore_init();

    let derived = [0x24u8; KEY_SIZE];
    let handle = keystore::insert_key(&derived, KeyType::Signing, 42);
    assert_ne!(handle, 0);

    // Correct owner can fetch key; foreign owner is rejected (CAP-01)
    let (fetched, kt) = keystore::get_key(handle, 42).expect("owner fetch");
    assert_eq!(fetched, derived);
    assert_eq!(kt, KeyType::Signing);
    assert!(keystore::get_key(handle, 99).is_none());

    // Rotation replaces key material in place under the same generation-tagged handle
    assert_eq!(keystore::rotate_key(handle, 42), handle);
    let (rotated, _) = keystore::get_key(handle, 42).expect("rotated fetch");
    assert_ne!(rotated, derived);

    // Revocation shreds key and invalidates handle
    assert!(keystore::revoke_key(handle));
    assert!(keystore::get_key(handle, 42).is_none());
    assert!(!keystore::revoke_key(handle));

    // ABA protection: re-inserting into the recycled slot issues a distinct generation handle
    let mut new_handle = 0;
    for _ in 0..64 {
        let h = keystore::insert_key(&derived, KeyType::Signing, 42);
        if (h & 0xFF) == (handle & 0xFF) {
            new_handle = h;
            break;
        }
        assert!(keystore::revoke_key(h));
    }
    assert_ne!(new_handle, 0);
    assert_ne!(new_handle, handle);
    assert!(keystore::get_key(handle, 42).is_none());
    assert!(keystore::get_key(new_handle, 42).is_some());
    assert!(keystore::revoke_key(new_handle));
}

#[test]
fn test_keystore_per_owner_quota_enforced() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    keystore::keystore_init();

    let key = [0x5Au8; KEY_SIZE];
    let mut handles = Vec::new();
    for _ in 0..8 {
        let h = keystore::insert_key(&key, KeyType::Encryption, 777);
        assert_ne!(h, 0);
        handles.push(h);
    }
    assert_eq!(keystore::insert_key(&key, KeyType::Encryption, 777), 0);
    for h in handles {
        assert!(keystore::revoke_key(h));
    }
}

#[test]
fn test_keystore_owner_zero_isolation_and_atomic_owner_revoke() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    keystore::keystore_init();

    let key = [0xA5u8; KEY_SIZE];
    let h_zero = keystore::insert_key(&key, KeyType::Encryption, 0);
    assert_ne!(h_zero, 0);

    // Owner 0 must NEVER act as a wildcard readable/rotatable/revocable by arbitrary callers
    assert!(keystore::get_key(h_zero, 42).is_none());
    assert_eq!(keystore::rotate_key(h_zero, 42), 0);
    assert!(!keystore::revoke_key_for_owner(h_zero, 42));
    assert!(keystore::get_key(h_zero, 0).is_some());
    assert!(keystore::revoke_key_for_owner(h_zero, 0));
    assert!(keystore::get_key(h_zero, 0).is_none());
}

#[test]
fn what_is_sealed_opens_only_as_it_was() {
    const KEY: [u8; KEY_SIZE] = [0x33; KEY_SIZE];
    let random = exo_crypto_server::secure_random;
    let mut out = [0xFFu8; 64];
    for message in [&b""[..], b"Exo-OS XChaCha20-Poly1305 AEAD"] {
        let mut sealed = [0u8; 80];
        let size = xchacha20::seal(&KEY, message, b"use", random, &mut sealed).expect("room");
        assert_eq!(size, message.len() + OVERHEAD);
        let sealed = &mut sealed[..size];
        // An empty message is not an error.
        assert_eq!(xchacha20::open(&KEY, sealed, b"use", &mut out), Some(message.len()));
        assert_eq!(&out[..message.len()], message);
        assert_eq!(xchacha20::open(&KEY, sealed, b"another use", &mut out), None);
        assert!(out[..message.len()].iter().all(|&byte| byte == 0));
        // The nonce, the text and the tag.
        for at in 0..size {
            sealed[at] ^= 1;
            assert_eq!(xchacha20::open(&KEY, sealed, b"use", &mut out), None, "byte {at}");
            sealed[at] ^= 1;
        }
        (0..size).for_each(|short| assert_eq!(xchacha20::open(&KEY, &sealed[..short], b"use", &mut out), None));
    }
    let mut nonces = std::collections::BTreeSet::new();
    for _ in 0..1000 {
        let mut sealed = [0u8; OVERHEAD];
        xchacha20::seal(&KEY, b"", b"", random, &mut sealed).expect("room");
        assert!(nonces.insert(sealed[..NONCE_SIZE].to_vec()));
    }
    assert_eq!(xchacha20::seal(&KEY, b"text", b"", mock_failing_random, &mut out), None);
    assert_eq!(xchacha20::seal(&KEY, b"text", b"", random, &mut out[..OVERHEAD + 3]), None);
}

#[test]
fn test_wire_request_length_validation_and_wiping() {
    let mut req = make_request(13, CRYPTO_HASH, make_token(7, EXO_CAP_RIGHT_IPC_SEND), b"abcde");
    assert!(!wire::validate_received_request_len(&req, 39));
    assert!(!wire::validate_received_request_len(&req, 44));
    assert!(wire::validate_received_request_len(&req, 45));
    assert!(wire::validate_received_request_len(&req, 240));
    assert!(!wire::validate_received_request_len(&req, 241));

    wire::wipe_crypto_request(&mut req);
    assert_eq!(req.sender_pid, 0);
    assert_eq!(req.payload_len, 0);
    assert!(req.cap_token.is_empty());
    assert!(req.payload.iter().all(|&b| b == 0));

    let mut reply = wire::CryptoReply::new(CRYPTO_OK);
    reply.write_data(b"sensitive-secret");
    wire::wipe_crypto_reply_data(&mut reply);
    assert_eq!(reply.data_len, 0);
    assert!(reply.data.iter().all(|&b| b == 0));
}

#[test]
fn test_dispatch_confinement_sender_pid_stamping_and_random_faults() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    RUNTIME_PID.store(10, Ordering::Release);
    keystore::keystore_init();

    let tok = make_token(50, EXO_CAP_RIGHT_IPC_SEND);

    // Zero-Trust confinement blocks sandboxed & NO_RING1_CRITICAL_IPC callers fail-closed
    let hooks_sandbox = DispatchHooks {
        peer_restrictions: mock_sandboxed_restrictions,
        ..TEST_HOOKS_OK
    };
    let r_sb = dispatch::handle_request_with(
        &make_request(13, CRYPTO_HASH, tok, b"hi"),
        &hooks_sandbox,
    );
    assert_eq!(r_sb.status, CRYPTO_ERR_CAP);
    assert_eq!(r_sb.sender_pid, 10);

    let hooks_no_r1 = DispatchHooks {
        peer_restrictions: mock_no_ring1_ipc_restrictions,
        ..TEST_HOOKS_OK
    };
    let r_nr1 = dispatch::handle_request_with(
        &make_request(13, CRYPTO_HASH, tok, b"hi"),
        &hooks_no_r1,
    );
    assert_eq!(r_nr1.status, CRYPTO_ERR_CAP);
    assert_eq!(r_nr1.sender_pid, 10);

    // CRYPTO_RANDOM rejects n == 0 and n > 224 instead of silently clamping
    let r_zero =
        dispatch::handle_request_with(&make_request(13, CRYPTO_RANDOM, tok, &[0]), &TEST_HOOKS_OK);
    assert_eq!(r_zero.status, CRYPTO_ERR_ARGS);
    assert_eq!(r_zero.sender_pid, 10);

    let r_over = dispatch::handle_request_with(
        &make_request(13, CRYPTO_RANDOM, tok, &[225]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_over.status, CRYPTO_ERR_ARGS);

    let r_ok = dispatch::handle_request_with(
        &make_request(13, CRYPTO_RANDOM, tok, &[32]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_ok.status, CRYPTO_OK);
    assert_eq!(r_ok.sender_pid, 10);
    assert_eq!(r_ok.data_len, 32);

    // CSPRNG failure returns CRYPTO_ERR_CRYPTO_FAULT and leaves reply.data zeroed
    let hooks_fail_rng = DispatchHooks {
        get_random: mock_failing_random,
        ..TEST_HOOKS_OK
    };
    let r_fault = dispatch::handle_request_with(
        &make_request(13, CRYPTO_RANDOM, tok, &[32]),
        &hooks_fail_rng,
    );
    assert_eq!(r_fault.status, CRYPTO_ERR_CRYPTO_FAULT);
    assert!(r_fault.data.iter().all(|&b| b == 0));

    // Invalid KeyType byte is rejected strictly with CRYPTO_ERR_ARGS
    let r_bad_kt = dispatch::handle_request_with(
        &make_request(13, CRYPTO_DERIVE_KEY, tok, &[99, 1, 2, 3]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_bad_kt.status, CRYPTO_ERR_ARGS);
}

/// The process 13 has these identities, one after the other. 0: it has ended.
static LIFE_OF_13: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static IN_QUARANTINE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static REPORTED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

const HOOKS_WITH_LIVES: DispatchHooks = DispatchHooks {
    peer_identity: |pid| match pid {
        13 => Some(LIFE_OF_13.load(Ordering::Relaxed)).filter(|&life| life != 0),
        pid => Some(1000 + pid as u64),
    },
    peer_restrictions: |pid| if IN_QUARANTINE.load(Ordering::Relaxed) == pid { exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL } else { 0 },
    report_theft: |pid| REPORTED.lock().unwrap().push(pid),
    ..TEST_HOOKS_OK
};

/// The number of a process serves again. The next one gets nothing of what the first one had.
#[test]
fn a_new_process_does_not_inherit_keys() {
    use exo_crypto_server::wire::{CRYPTO_ERR_BUSY, CRYPTO_ERR_KEY_INVALID, CRYPTO_KEY_REVOKE, CRYPTO_TLS_SERVER_PUBKEY};
    use exo_crypto_server::{owners, tls_server_key};
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    RUNTIME_PID.store(10, Ordering::Release);
    keystore::keystore_init();
    tls_server_key::revoke_all();
    REPORTED.lock().unwrap().clear();
    IN_QUARANTINE.store(0, Ordering::Relaxed);
    let ask = |pid: u32, what: u32, payload: &[u8]| {
        dispatch::handle_request_with(&make_request(pid, what, make_token(200 + pid as u64, EXO_CAP_RIGHT_IPC_SEND), payload), &HOOKS_WITH_LIVES)
    };
    let encrypt = |pid: u32, handle: u32| {
        let mut payload = handle.to_le_bytes().to_vec();
        payload.extend_from_slice(&[0, 0]);
        ask(pid, CRYPTO_ENCRYPT, &payload).status
    };

    LIFE_OF_13.store(1, Ordering::Relaxed);
    let key = ask(13, CRYPTO_DERIVE_KEY, b"\x01the secret of the first one").key_handle;
    assert_eq!(encrypt(13, key), CRYPTO_OK);
    let server = ask(13, CRYPTO_TLS_SERVER_PUBKEY, b"");
    assert_eq!(server.status, CRYPTO_OK);

    // It ends, and another one has its number. Nobody has cleaned up yet.
    LIFE_OF_13.store(2, Ordering::Relaxed);
    assert_eq!(encrypt(13, key), CRYPTO_ERR_KEY_INVALID);
    assert_eq!(ask(13, CRYPTO_KEY_REVOKE, &key.to_le_bytes()).status, CRYPTO_ERR_KEY_INVALID);
    assert_eq!(*REPORTED.lock().unwrap(), [13, 13], "it used the key of somebody else");
    let other = ask(13, CRYPTO_TLS_SERVER_PUBKEY, b"");
    assert_eq!(other.status, CRYPTO_OK, "the identity of a server that has ended is not kept for ever");
    assert_ne!(other.data[..32], server.data[..32]);
    assert_eq!(keystore::get_stats().active, 0, "the key of the first one is destroyed");

    // Programs that end with all the places in hand do not close the server to the others.
    for life in 10..10 + 64 / 8 {
        LIFE_OF_13.store(life, Ordering::Relaxed);
        (0..8).for_each(|_| assert_eq!(ask(13, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_OK));
    }
    assert_eq!(keystore::get_stats().active, 64);
    LIFE_OF_13.store(0, Ordering::Relaxed);
    assert_eq!(ask(13, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_ERR_CAP, "it has just ended");
    assert_eq!(ask(14, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_OK);
    assert_eq!(keystore::get_stats().active, 1);

    (1..8).for_each(|_| assert_eq!(ask(14, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_OK));
    assert_eq!(ask(14, CRYPTO_DERIVE_KEY, b"\x01x").status, CRYPTO_ERR_BUSY, "no more than 8 each");

    // `exo_shield` puts it in quarantine: its keys go, those of the others stay.
    let kept = ask(15, CRYPTO_DERIVE_KEY, b"\x01x").key_handle;
    IN_QUARANTINE.store(14, Ordering::Relaxed);
    assert_eq!(owners::forget_lost(&HOOKS_WITH_LIVES), 8);
    assert_eq!(encrypt(15, kept), CRYPTO_OK);
    IN_QUARANTINE.store(0, Ordering::Relaxed);
    assert_eq!(keystore::get_stats().active, 1);
    assert_eq!(REPORTED.lock().unwrap().len(), 2, "only the thief is reported");
    keystore::keystore_init();
}

#[test]
fn test_dispatch_stable_pid_principal_across_token_refresh_and_zero_len_decrypt() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    RUNTIME_PID.store(10, Ordering::Release);
    keystore::keystore_init();

    // Derive key with token OID 101 as PID 13
    let r_der = dispatch::handle_request_with(
        &make_request(
            13,
            CRYPTO_DERIVE_KEY,
            make_token(101, EXO_CAP_RIGHT_IPC_SEND),
            b"\x01session-seed-material",
        ),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_der.status, CRYPTO_OK);
    let handle = r_der.key_handle;
    assert_ne!(handle, 0);

    // Encrypt 0-byte plaintext with a REFRESHED token OID 102 (same PID 13)
    let mut enc_pay = [0u8; 6];
    enc_pay[0..4].copy_from_slice(&handle.to_le_bytes());
    enc_pay[4..6].copy_from_slice(&0u16.to_le_bytes());
    let r_enc = dispatch::handle_request_with(
        &make_request(
            13,
            CRYPTO_ENCRYPT,
            make_token(102, EXO_CAP_RIGHT_IPC_SEND),
            &enc_pay,
        ),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_enc.status, CRYPTO_OK);
    assert_eq!(r_enc.data_len as usize, NONCE_SIZE + TAG_SIZE);

    // Decrypt 0-byte ciphertext with a THIRD refreshed token OID 103 (same PID 13)
    let mut dec_pay = [0u8; 6 + NONCE_SIZE + TAG_SIZE];
    dec_pay[0..4].copy_from_slice(&handle.to_le_bytes());
    dec_pay[4..6].copy_from_slice(&((NONCE_SIZE + TAG_SIZE) as u16).to_le_bytes());
    dec_pay[6..].copy_from_slice(&r_enc.data[..NONCE_SIZE + TAG_SIZE]);
    let r_dec = dispatch::handle_request_with(
        &make_request(
            13,
            CRYPTO_DECRYPT,
            make_token(103, EXO_CAP_RIGHT_IPC_SEND),
            &dec_pay,
        ),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_dec.status, CRYPTO_OK);
    assert_eq!(r_dec.data_len, 0);

    // Foreign PID 14 cannot decrypt, rotate, or revoke PID 13's key
    let tok_foreign = make_token(104, EXO_CAP_RIGHT_IPC_SEND);
    assert_eq!(
        dispatch::handle_request_with(
            &make_request(14, CRYPTO_DECRYPT, tok_foreign, &dec_pay),
            &TEST_HOOKS_OK,
        )
        .status,
        CRYPTO_ERR_KEY_INVALID
    );
    assert_eq!(
        dispatch::handle_request_with(
            &make_request(14, CRYPTO_KEY_ROTATE, tok_foreign, &handle.to_le_bytes()),
            &TEST_HOOKS_OK,
        )
        .status,
        CRYPTO_ERR_KEY_INVALID
    );
    assert_eq!(
        dispatch::handle_request_with(
            &make_request(14, CRYPTO_KEY_REVOKE, tok_foreign, &handle.to_le_bytes()),
            &TEST_HOOKS_OK,
        )
        .status,
        CRYPTO_ERR_KEY_INVALID
    );

    // Owner PID 13 atomically revokes its key
    assert_eq!(
        dispatch::handle_request_with(
            &make_request(
                13,
                CRYPTO_KEY_REVOKE,
                make_token(105, EXO_CAP_RIGHT_IPC_SEND),
                &handle.to_le_bytes(),
            ),
            &TEST_HOOKS_OK,
        )
        .status,
        CRYPTO_OK
    );
}

#[test]
fn test_dispatch_sign_and_streaming_verify_including_abort_and_expiry() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    RUNTIME_PID.store(10, Ordering::Release);
    keystore::keystore_init();
    verify::clear_all_verify_contexts();

    let tok = make_token(200, EXO_CAP_RIGHT_IPC_SEND);
    let r_der = dispatch::handle_request_with(
        &make_request(13, CRYPTO_DERIVE_KEY, tok, b"\x00sign-key-seed"),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_der.status, CRYPTO_OK);
    let key_handle = r_der.key_handle;
    let owner = exo_crypto_server::owners::of_process(13, &TEST_HOOKS_OK).expect("it runs");
    let (seed, _) = keystore::get_key(key_handle, owner).expect("key exists");
    let pubkey = ed25519_dalek::SigningKey::from_bytes(&seed).verifying_key().to_bytes();

    let message = b"ExoShield signed update payload v2";
    let mut sign_pay = [0u8; 6 + 64];
    sign_pay[0..4].copy_from_slice(&key_handle.to_le_bytes());
    sign_pay[4..6].copy_from_slice(&(message.len() as u16).to_le_bytes());
    sign_pay[6..6 + message.len()].copy_from_slice(message);
    let r_sign = dispatch::handle_request_with(
        &make_request(13, CRYPTO_SIGN, tok, &sign_pay[..6 + message.len()]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_sign.status, CRYPTO_OK);
    assert_eq!(r_sign.data_len, 64);
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&r_sign.data[..64]);

    // Valid streaming BEGIN -> UPDATE (2 chunks) -> FINAL
    let mut begin = [0u8; 99];
    begin[0] = VERIFY_OP_BEGIN;
    begin[1..33].copy_from_slice(&pubkey);
    begin[33..97].copy_from_slice(&sig);
    begin[97..99].copy_from_slice(&(message.len() as u16).to_le_bytes());
    let r_beg = dispatch::handle_request_with(
        &make_request(13, CRYPTO_VERIFY, tok, &begin),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_beg.status, CRYPTO_OK);
    let ctx = r_beg.key_handle;

    for chunk in message.chunks(16) {
        let mut upd = [0u8; 7 + 16];
        upd[0] = VERIFY_OP_UPDATE;
        upd[1..5].copy_from_slice(&ctx.to_le_bytes());
        upd[5..7].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
        upd[7..7 + chunk.len()].copy_from_slice(chunk);
        assert_eq!(
            dispatch::handle_request_with(
                &make_request(13, CRYPTO_VERIFY, tok, &upd[..7 + chunk.len()]),
                &TEST_HOOKS_OK,
            )
            .status,
            CRYPTO_OK
        );
    }

    let mut fin = [0u8; 5];
    fin[0] = VERIFY_OP_FINAL;
    fin[1..5].copy_from_slice(&ctx.to_le_bytes());
    assert_eq!(
        dispatch::handle_request_with(&make_request(13, CRYPTO_VERIFY, tok, &fin), &TEST_HOOKS_OK)
            .status,
        CRYPTO_OK
    );

    // VERIFY_OP_ABORT frees context and invalidates handle
    let r_beg2 = dispatch::handle_request_with(
        &make_request(13, CRYPTO_VERIFY, tok, &begin),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_beg2.status, CRYPTO_OK);
    let ctx2 = r_beg2.key_handle;
    let mut ab = [0u8; 5];
    ab[0] = VERIFY_OP_ABORT;
    ab[1..5].copy_from_slice(&ctx2.to_le_bytes());
    assert_eq!(
        dispatch::handle_request_with(&make_request(13, CRYPTO_VERIFY, tok, &ab), &TEST_HOOKS_OK)
            .status,
        CRYPTO_OK
    );
    assert_eq!(
        dispatch::handle_request_with(&make_request(13, CRYPTO_VERIFY, tok, &ab), &TEST_HOOKS_OK)
            .status,
        CRYPTO_ERR_ARGS
    );

    // Abandoned BEGIN contexts past timeout are reaped automatically (anti-DoS)
    let mut stale = Vec::new();
    for _ in 0..verify::MAX_VERIFY_PER_OWNER {
        let h = verify::alloc_verify_context(13, pubkey, sig, message.len());
        assert_ne!(h, 0);
        stale.push(h);
    }
    assert_eq!(verify::alloc_verify_context(13, pubkey, sig, message.len()), 0);
    for h in stale {
        assert!(verify::force_expire_context_for_test(h));
    }
    assert_ne!(verify::alloc_verify_context(13, pubkey, sig, message.len()), 0);
    verify::clear_all_verify_contexts();
}

#[test]
fn test_dispatch_phoenix_wake_entropy_auth_and_full_teardown() {
    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    RUNTIME_PID.store(10, Ordering::Release);
    keystore::keystore_init();
    verify::clear_all_verify_contexts();

    let user_tok = make_token(400, EXO_CAP_RIGHT_IPC_SEND);
    let kernel_tok = make_token(401, EXO_CAP_RIGHT_IPC_SEND | EXO_CAP_RIGHT_IPC_MANAGE);

    // Populate pre-Phoenix keystore key and verify context
    let key_h = keystore::insert_key(&[0x77u8; KEY_SIZE], KeyType::Encryption, 13);
    let ver_h = verify::alloc_verify_context(13, [0x11u8; 32], [0x22u8; 64], 32);
    assert_ne!(key_h, 0);
    assert_ne!(ver_h, 0);

    let mut wake_pay = [0u8; 16];
    wake_pay[0..8].copy_from_slice(&0xCAFE_BABE_1234_5678u64.to_le_bytes());
    wake_pay[8..16].copy_from_slice(&0x0000_0001_0000_0042u64.to_le_bytes());

    // Reject non-kernel sender_pid, missing IPC_MANAGE, and empty payload (no cap_token fallback)
    assert_eq!(
        dispatch::handle_request_with(
            &make_request(13, PHOENIX_WAKE_ENTROPY, kernel_tok, &wake_pay),
            &TEST_HOOKS_OK,
        )
        .status,
        CRYPTO_ERR_CAP
    );
    assert_eq!(
        dispatch::handle_request_with(
            &make_request(0, PHOENIX_WAKE_ENTROPY, user_tok, &wake_pay),
            &TEST_HOOKS_OK,
        )
        .status,
        CRYPTO_ERR_CAP
    );
    let mut empty_wake = make_request(0, PHOENIX_WAKE_ENTROPY, kernel_tok, &[]);
    empty_wake.reply_endpoint = 0;
    assert_eq!(
        dispatch::handle_request_with(&empty_wake, &TEST_HOOKS_OK).status,
        CRYPTO_ERR_ARGS
    );

    // Valid Ring 0 authenticated wake tears down ALL pre-Phoenix state
    let r_wake = dispatch::handle_request_with(
        &make_request(0, PHOENIX_WAKE_ENTROPY, kernel_tok, &wake_pay),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_wake.status, CRYPTO_OK);
    assert_eq!(r_wake.data_len, 8);
    assert!(keystore::get_key(key_h, 13).is_none());
    assert!(!verify::append_verify_context(ver_h, 13, b"x"));
}

fn tls13_server_cv_message(hash_len: usize) -> Vec<u8> {
    let mut msg = vec![0x20u8; 64];
    msg.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
    msg.extend((0..hash_len).map(|i| i as u8));
    msg
}

#[test]
fn test_tls_server_key_signs_only_certificate_verify_for_its_owner() {
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    use exo_crypto_server::tls_server_key;
    use exo_crypto_server::wire::{
        CRYPTO_KEY_REVOKE_OWNER, CRYPTO_TLS_SERVER_PUBKEY, CRYPTO_TLS_SERVER_SIGN,
    };

    let _guard = CRYPTO_TEST_LOCK.lock().unwrap();
    RUNTIME_PID.store(10, Ordering::Release);
    let _ = tls_server_key::revoke_all();
    let tok = make_token(301, EXO_CAP_RIGHT_IPC_SEND);

    // Without hardware entropy the key is never created.
    let hooks_no_hw = DispatchHooks {
        get_hw_random: mock_failing_random,
        ..TEST_HOOKS_OK
    };
    let r = dispatch::handle_request_with(
        &make_request(21, CRYPTO_TLS_SERVER_PUBKEY, tok, &[]),
        &hooks_no_hw,
    );
    assert_eq!(r.status, CRYPTO_ERR_CRYPTO_FAULT);
    let cv = tls13_server_cv_message(32);
    let r = dispatch::handle_request_with(
        &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, &cv),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);

    // The first caller creates and owns the key; asking again returns the same key.
    let r_pk = dispatch::handle_request_with(
        &make_request(21, CRYPTO_TLS_SERVER_PUBKEY, tok, &[]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_pk.status, CRYPTO_OK);
    assert_eq!(r_pk.data_len, 32);
    let mut pk = [0u8; 32];
    pk.copy_from_slice(&r_pk.data[..32]);
    let r_pk2 = dispatch::handle_request_with(
        &make_request(21, CRYPTO_TLS_SERVER_PUBKEY, tok, &[]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(&r_pk2.data[..32], &pk);
    let vk = VerifyingKey::from_bytes(&pk).unwrap();

    // SHA-256 and SHA-384 CertificateVerify inputs are signed and verify.
    for hash_len in [32usize, 48] {
        let msg = tls13_server_cv_message(hash_len);
        let r = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, &msg),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_OK);
        assert_eq!(r.data_len, 64);
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&r.data[..64]);
        assert!(vk.verify(&msg, &Signature::from_bytes(&sig)).is_ok());
    }

    // Anything else is refused: arbitrary data, the client context, bad hash sizes.
    let mut client_cv = vec![0x20u8; 64];
    client_cv.extend_from_slice(b"TLS 1.3, client CertificateVerify\0");
    client_cv.extend_from_slice(&[7u8; 32]);
    let mut bad_pad = tls13_server_cv_message(32);
    bad_pad[3] = 0x21;
    let not_cv: [&[u8]; 5] = [
        b"please sign this firmware image",
        &client_cv,
        &bad_pad,
        &tls13_server_cv_message(31),
        &tls13_server_cv_message(64),
    ];
    for msg in not_cv {
        let r = dispatch::handle_request_with(
            &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, msg),
            &TEST_HOOKS_OK,
        );
        assert_eq!(r.status, CRYPTO_ERR_ARGS);
        assert_eq!(r.data_len, 0);
    }

    // Another process can neither read nor use the key.
    let tok_other = make_token(302, EXO_CAP_RIGHT_IPC_SEND);
    let r = dispatch::handle_request_with(
        &make_request(22, CRYPTO_TLS_SERVER_PUBKEY, tok_other, &[]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);
    let r = dispatch::handle_request_with(
        &make_request(22, CRYPTO_TLS_SERVER_SIGN, tok_other, &cv),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);

    // No capability, no key.
    let r = dispatch::handle_request_with(
        &make_request(21, CRYPTO_TLS_SERVER_SIGN, ExoCapTokenWire::empty(), &cv),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r.status, CRYPTO_ERR_CAP);

    // Revoking the owner's keys shreds the server key; the next key is a new one.
    let r = dispatch::handle_request_with(
        &make_request(21, CRYPTO_KEY_REVOKE_OWNER, tok, &[]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r.status, CRYPTO_OK);
    let r = dispatch::handle_request_with(
        &make_request(21, CRYPTO_TLS_SERVER_SIGN, tok, &cv),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r.status, CRYPTO_ERR_KEY_INVALID);
    let r_new = dispatch::handle_request_with(
        &make_request(22, CRYPTO_TLS_SERVER_PUBKEY, tok_other, &[]),
        &TEST_HOOKS_OK,
    );
    assert_eq!(r_new.status, CRYPTO_OK);
    assert_ne!(&r_new.data[..32], &pk);
    let _ = tls_server_key::revoke_all();
}
