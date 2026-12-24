use exo_network_server::socket_table::{SocketKind, SocketState, SocketTable};
use exo_syscall_abi::Ip;

#[test]
fn tagged_socket_handles_keep_generation_separate_from_connect_lookup() {
    const OWNER: u32 = 13;

    let mut sockets = SocketTable::new();
    let opened = sockets.open(OWNER, SocketKind::Tcp, false).expect("socket open");
    let connected = sockets
        .connect(OWNER, opened.handle, Ip::v4(0x0a00_0202), 80)
        .expect("socket connect");
    assert!(connected.state == SocketState::Connecting);
    let established = sockets
        .complete_tcp_connect(OWNER, opened.handle)
        .expect("tcp handshake complete");
    assert!(established.state == SocketState::Connected);

    sockets
        .close(OWNER, opened.handle)
        .expect("socket close preserves first generation");
    let reopened = sockets.open(OWNER, SocketKind::Tcp, false).expect("socket reopen");

    assert_ne!(opened.handle, reopened.handle);
    assert_eq!(
        sockets.connect(OWNER, opened.handle, Ip::v4(0x0a00_0202), 80).err(),
        Some(exo_syscall_abi::EBADF)
    );
}

#[test]
fn raw_icmp_socket_connects_without_a_transport_port() {
    const OWNER: u32 = 13;

    let mut sockets = SocketTable::new();
    let opened = sockets.open(OWNER, SocketKind::Raw, false).expect("raw open");
    let connected = sockets
        .connect(OWNER, opened.handle, Ip::v4(0x0a00_0202), 0)
        .expect("raw icmp connect");

    assert!(connected.state == SocketState::Connected);
    assert_eq!(connected.remote_port, 0);
    assert_ne!(connected.local_port, 0);
}

#[test]
fn closed_raw_icmp_socket_releases_its_identifier_binding() {
    const OWNER: u32 = 13;
    const ICMP_IDENT: u16 = 0x4558;

    let mut sockets = SocketTable::new();
    let first = sockets.open(OWNER, SocketKind::Raw, false).expect("raw open");
    sockets
        .bind(OWNER, first.handle, Ip::ANY_V4, ICMP_IDENT)
        .expect("raw bind");
    sockets.close(OWNER, first.handle).expect("raw close");

    let second = sockets.open(OWNER, SocketKind::Raw, false).expect("raw reopen");
    sockets
        .bind(OWNER, second.handle, Ip::ANY_V4, ICMP_IDENT)
        .expect("identifier can be rebound after close");
}

#[test]
fn accepted_socket_endpoints_and_options_work_honestly() {
    const OWNER: u32 = 21;
    const SOL_SOCKET: i32 = 1;
    const SO_REUSEADDR: i32 = 2;
    const SO_TYPE: i32 = 3;
    const SO_ERROR: i32 = 4;
    const IPPROTO_TCP: i32 = 6;
    const TCP_NODELAY: i32 = 1;
    const ENOPROTOOPT: i64 = -92;

    let mut sockets = SocketTable::new();
    let listener = sockets.open(OWNER, SocketKind::Tcp, false).expect("listener open");
    sockets
        .bind(OWNER, listener.handle, Ip::LOOPBACK_V4, 8080)
        .expect("listener bind");
    sockets
        .listen(OWNER, listener.handle, 8)
        .expect("listener listen");

    // Accepted child keeps its own generation & updated peer endpoints in place
    let child = sockets
        .open_accepted(&sockets.snapshot_owned(OWNER, listener.handle).expect("listener"))
        .and_then(|child| sockets.update_endpoints(OWNER, child.handle, Ip::LOOPBACK_V4, 8080, Ip::LOOPBACK_V4, 51234))
        .expect("accepted child");
    assert!(child.state == SocketState::Connected);
    assert_eq!(child.local_addr, Ip::LOOPBACK_V4);
    assert_eq!(child.local_port, 8080);
    assert_eq!(child.remote_port, 51234);

    let updated = sockets
        .update_endpoints(OWNER, child.handle, Ip::LOOPBACK_V4, 8080, Ip::LOOPBACK_V4, 51235)
        .expect("update endpoints");
    assert_eq!(updated.handle, child.handle);
    assert_eq!(updated.remote_port, 51235);

    // Real option storage + ENOPROTOOPT on unknown options
    let one = 1i32.to_ne_bytes();
    sockets
        .set_option(OWNER, child.handle, IPPROTO_TCP, TCP_NODELAY, &one)
        .expect("set TCP_NODELAY");
    let (_, raw, len) = sockets
        .get_option(OWNER, child.handle, IPPROTO_TCP, TCP_NODELAY)
        .expect("get TCP_NODELAY");
    assert_eq!(len, 4);
    assert_eq!(i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]), 1);

    let (_, raw, len) = sockets
        .get_option(OWNER, child.handle, SOL_SOCKET, SO_TYPE)
        .expect("get SO_TYPE");
    assert_eq!(len, 4);
    assert_eq!(i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]), 1);

    assert_eq!(
        sockets
            .get_option(OWNER, child.handle, SOL_SOCKET, 9999)
            .err(),
        Some(ENOPROTOOPT)
    );

    // Failed connect surfaces via SO_ERROR once and clears on read
    let cli = sockets.open(OWNER, SocketKind::Tcp, false).expect("cli open");
    sockets
        .connect_at_tick(OWNER, cli.handle, Ip::LOOPBACK_V4, 9999, 10, |_| false)
        .expect("connect");
    sockets.fail_tcp_connect_by_handle(cli.handle, 111 /* ECONNREFUSED */);
    let (_, raw, _) = sockets
        .get_option(OWNER, cli.handle, SOL_SOCKET, SO_ERROR)
        .expect("read SO_ERROR");
    assert_eq!(i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]), 111);
    let (_, raw, _) = sockets
        .get_option(OWNER, cli.handle, SOL_SOCKET, SO_ERROR)
        .expect("SO_ERROR cleared");
    assert_eq!(i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]), 0);

    // Active listener cannot be shadowed even with SO_REUSEADDR; once listener closes and only
    // a shutdown accepted socket remains on port 8080, SO_REUSEADDR allows rebinding.
    let s2 = sockets.open(OWNER, SocketKind::Tcp, false).expect("s2 open");
    assert_eq!(
        sockets.bind(OWNER, s2.handle, Ip::LOOPBACK_V4, 8080).err(),
        Some(exo_syscall_abi::EADDRINUSE)
    );
    sockets.close(OWNER, listener.handle).expect("close listener");
    sockets
        .shutdown_how(OWNER, child.handle, 2)
        .expect("shutdown child");
    assert_eq!(
        sockets.bind(OWNER, s2.handle, Ip::LOOPBACK_V4, 8080).err(),
        Some(exo_syscall_abi::EADDRINUSE)
    );
    sockets
        .set_option(OWNER, s2.handle, SOL_SOCKET, SO_REUSEADDR, &one)
        .expect("set SO_REUSEADDR");
    sockets
        .bind(OWNER, s2.handle, Ip::LOOPBACK_V4, 8080)
        .expect("bind succeeds with SO_REUSEADDR over shutdown socket");
}

/// Port chosen for an outgoing connection.
fn outgoing_port(sockets: &mut SocketTable) -> u16 {
    let socket = sockets.open(7, SocketKind::Tcp, false).unwrap();
    sockets.connect(7, socket.handle, Ip::v4(0x0a00_0202), 443).unwrap();
    let port = sockets.snapshot_owned(7, socket.handle).unwrap().local_port;
    sockets.close(7, socket.handle).unwrap();
    port
}

#[test]
fn ports_of_outgoing_connections_cannot_be_guessed() {
    let ports = |secret| {
        let mut sockets = SocketTable::new();
        sockets.set_port_secret(secret);
        (0..32).map(|_| outgoing_port(&mut sockets)).collect::<Vec<_>>()
    };
    let (first, second) = (ports(0x1234_5678_9abc_def0), ports(0x1234_5678_9abc_def1));
    assert!(first.iter().chain(&second).all(|&port| port >= 49152));
    // Neither the same at every start, nor one after the other.
    assert!(first.iter().zip(&second).filter(|(a, b)| a == b).count() < 4);
    assert!(first.windows(2).filter(|pair| pair[1].wrapping_sub(pair[0]) == 1).count() < 4);
}

/// A handle has twelve bits for the number of times that its place has been used.
#[test]
fn ten_thousand_connections_in_the_same_place() {
    for secret in [None, Some(1), Some(u64::MAX)] {
        let mut table = SocketTable::new();
        if let Some(secret) = secret {
            table.set_port_secret(secret);
        }
        let mut before = 0;
        for i in 0..10_000 {
            let socket = table.open(7, SocketKind::Tcp, false).expect("a free place");
            assert_ne!(socket.handle, before);
            assert!(table.snapshot_owned(7, socket.handle).is_ok(), "connection {i}");
            table.close(7, socket.handle).expect("close");
            assert!(table.snapshot_owned(7, socket.handle).is_err());
            before = socket.handle;
        }
    }
}

/// A program that holds a socket of the server that ran before must not get one of this server.
#[test]
fn two_runs_of_the_server_do_not_give_the_same_numbers() {
    let handles = |secret| {
        let mut table = SocketTable::new();
        table.set_port_secret(secret);
        core::array::from_fn::<u32, 32, _>(|_| table.open(7, SocketKind::Tcp, false).expect("a free place").handle)
    };
    let (first, second) = (handles(1), handles(2));
    let same = first.iter().filter(|handle| second.contains(handle)).count();
    assert!(same <= 1, "{same} of 32");
}

const V6: Ip = Ip([0x20, 1, 0xD, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]);

/// The place that a socket of each kind takes, and who is still free to take the same port.
#[test]
fn both_kinds_share_the_ports_as_on_linux() {
    const V6ONLY: (i32, i32) = (41, 26);
    let place = |sockets: &mut SocketTable, is_v6: bool, only: bool, ip: Ip| {
        let socket = sockets.open(1, SocketKind::Udp, is_v6).unwrap();
        if is_v6 {
            sockets.set_option(1, socket.handle, V6ONLY.0, V6ONLY.1, &i32::from(only).to_ne_bytes()).unwrap();
        }
        sockets.bind(1, socket.handle, ip, 5000).map(|bound| bound.handle)
    };
    let (v4, v6) = ((false, false), (true, false));
    let only_v6 = (true, true);
    for (first, second, is_free) in [
        ((v4, Ip::ANY_V4), (v4, Ip::ANY_V4), false),
        ((v4, Ip::ANY_V4), (v6, Ip::ANY), false),
        ((v4, Ip::ANY_V4), (only_v6, Ip::ANY), true),
        ((v4, Ip::ANY_V4), (v6, V6), true),
        ((v4, Ip::v4(0x0A00_0001)), (v6, Ip::v4(0x0A00_0001)), false),
        ((v4, Ip::v4(0x0A00_0001)), (v6, Ip::ANY), false),
        ((v4, Ip::v4(0x0A00_0001)), (v4, Ip::v4(0x0A00_0002)), true),
        ((v6, V6), (v6, V6), false),
        ((v6, V6), (only_v6, Ip::ANY), false),
        ((only_v6, Ip::ANY), (v6, Ip::ANY), false),
    ] {
        for (first, second) in [(first, second), (second, first)] {
            let mut sockets = SocketTable::new();
            place(&mut sockets, first.0 .0, first.0 .1, first.1).unwrap();
            let result = place(&mut sockets, second.0 .0, second.0 .1, second.1);
            assert_eq!(result.is_ok(), is_free, "{first:?} then {second:?}: {result:?}");
        }
    }
}

#[test]
fn each_socket_only_speaks_its_language() {
    use exo_syscall_abi::{EAFNOSUPPORT, EINVAL, ENETUNREACH};
    let mut sockets = SocketTable::new();
    let v4 = sockets.open(1, SocketKind::Tcp, false).unwrap().handle;
    assert_eq!(sockets.connect(1, v4, V6, 80).err(), Some(EAFNOSUPPORT));
    assert_eq!(sockets.bind(1, v4, Ip::ANY, 80).err(), Some(EAFNOSUPPORT));
    assert!(sockets.set_option(1, v4, 41, 26, &[1, 0, 0, 0]).is_err());
    let both = sockets.open(1, SocketKind::Tcp, true).unwrap().handle;
    assert_eq!(sockets.connect(1, both, Ip::v4(0x0A00_0202), 80).unwrap().remote_addr, Ip::v4(0x0A00_0202));
    let only = sockets.open(1, SocketKind::Tcp, true).unwrap().handle;
    sockets.set_option(1, only, 41, 26, &[1, 0, 0, 0]).unwrap();
    assert_eq!(sockets.connect(1, only, Ip::v4(0x0A00_0202), 80).err(), Some(ENETUNREACH));
    let to = sockets.connect(1, only, Ip::LOOPBACK_V6, 80).unwrap();
    assert_eq!((to.local_addr, to.local_port != 0), (Ip::LOOPBACK_V6, true));
    // Its place is taken: too late to change what it hears.
    assert_eq!(sockets.set_option(1, only, 41, 26, &[0; 4]).err(), Some(EINVAL));
    let (_, value, size) = sockets.get_option(1, only, 41, 26).unwrap();
    assert_eq!((value[0], size), (1, 4));
}

/// A connected UDP socket does not hear strangers: anybody could answer in the place of a server.
#[test]
fn strangers() {
    let mut sockets = SocketTable::new();
    let open = sockets.open(1, SocketKind::Udp, true).unwrap();
    assert!(open.hears(V6, 1) && open.hears(Ip::v4(1), 2));
    let peer = sockets.connect(1, open.handle, V6, 53).unwrap();
    assert!(peer.hears(V6, 53));
    assert!(!peer.hears(V6, 54) && !peer.hears(Ip::LOOPBACK_V6, 53) && !peer.hears(Ip::v4(1), 53));
    let old = sockets.open(1, SocketKind::Udp, false).unwrap();
    assert!(old.hears(Ip::v4(1), 2) && !old.hears(V6, 1));
    let ping = sockets.open(1, SocketKind::Raw, true).unwrap();
    let ping = sockets.connect(1, ping.handle, V6, 0).unwrap();
    assert!(ping.hears(V6, 0) && !ping.hears(Ip::LOOPBACK_V6, 0));
    // The connections of a listener are of its kind.
    let listener = sockets.open(1, SocketKind::Tcp, true).unwrap();
    sockets.set_option(1, listener.handle, 41, 26, &[1, 0, 0, 0]).unwrap();
    let listener = sockets.bind(1, listener.handle, Ip::ANY, 80).unwrap();
    assert!(listener.hears(V6, 9) && !listener.hears(Ip::v4(1), 9));
    let child = sockets.open_accepted(&listener).unwrap();
    assert!(child.is_v6 && child.only_v6 && child.local_port == 80);
}
