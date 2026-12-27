//! Unit tests of the first security rules.

use exo_ipc_router::router;
#[test]
fn var01_ipc_router_stamps_authenticated_sender_pid() {
    let mut forged = [0u8; 32];
    // Attacker tries to forge sender_pid = 0 (kernel) in inner ShieldRequest
    forged[0..4].copy_from_slice(&0u32.to_le_bytes());
    forged[4..8].copy_from_slice(&2u32.to_le_bytes()); // QUARANTINE_CMD
    let mut out = [0u8; 192];

    assert!(router::stamp_routed_payload(0, &forged, &mut out).is_none());
    let len = router::stamp_routed_payload(25, &forged, &mut out).expect("stamped");
    assert_eq!(len, forged.len());
    assert_eq!(u32::from_le_bytes([out[0], out[1], out[2], out[3]]), 25);
}
