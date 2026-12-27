//! Unit tests of who may use `network_server`.

use exo_network_server::socket_table::{service_allows_raw_socket, SocketKind};

#[test]
fn var12_network_server_rejects_unprivileged_sock_raw_for_ring3_pids() {
    const AF_INET: u32 = 2;
    const SOCK_RAW: u32 = 3;
    const IPPROTO_ICMP: u32 = 1;

    // Unprivileged Ring 3 PID >= 18 MUST be denied SOCK_RAW (fixes `|| sender_pid >= 18`).
    assert_eq!(
        SocketKind::from_domain_type_privileged(AF_INET, SOCK_RAW, IPPROTO_ICMP, 25),
        Err(exo_syscall_abi::EPERM)
    );
    assert_eq!(
        SocketKind::from_domain_type_privileged(AF_INET, SOCK_RAW, 0, 18),
        Err(exo_syscall_abi::EPERM)
    );
    assert!(!service_allows_raw_socket(25, exo_syscall_abi::SVC_UNKNOWN, IPPROTO_ICMP));

    // Kernel-attested init_server / network_server may open SOCK_RAW.
    assert_eq!(
        SocketKind::from_domain_type_for_service(
            AF_INET,
            SOCK_RAW,
            IPPROTO_ICMP,
            7,
            exo_syscall_abi::SVC_NETWORK_SERVER
        ),
        Ok(SocketKind::Raw)
    );
    // Compositor/exosh may only use ICMP (protocol=1), NOT arbitrary raw protocol=0.
    assert!(service_allows_raw_socket(16, exo_syscall_abi::SVC_EXO_COMPOSITOR, IPPROTO_ICMP));
    assert!(!service_allows_raw_socket(16, exo_syscall_abi::SVC_EXO_COMPOSITOR, 0));
}
