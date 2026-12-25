use super::domains::SocketDomain;
use super::SOCKET_STORAGE_LEN;
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::links::Memory;
use exo_syscall_abi as syscall;
use exo_syscall_abi::link::{Buffers, RX_MEMORY, TX_MEMORY};
use exo_syscall_abi::Ip;
use smoltcp::socket::{icmp, raw, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{IpAddress, IpEndpoint, IpProtocol, IpVersion, Ipv4Address, Ipv6Address};

const CLOCK_MONOTONIC: u64 = 1;
pub(super) const UDP_BUFFER_SIZE: usize = 16384;
const UDP_PACKET_METADATA_LEN: usize = 8;
const ICMP_BUFFER_SIZE: usize = 256;
const ICMP_PACKET_METADATA_LEN: usize = 4;

#[repr(C)]
#[derive(Default)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}


struct UdpBuffers {
    rx_meta: UnsafeCell<
        [[MaybeUninit<udp::PacketMetadata>; UDP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN],
    >,
    tx_meta: UnsafeCell<
        [[MaybeUninit<udp::PacketMetadata>; UDP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN],
    >,
    rx_payload: UnsafeCell<[[u8; UDP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]>,
    tx_payload: UnsafeCell<[[u8; UDP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]>,
}

struct IcmpBuffers {
    rx_meta: UnsafeCell<[[icmp::PacketMetadata; ICMP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN]>,
    tx_meta: UnsafeCell<[[icmp::PacketMetadata; ICMP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN]>,
    rx_payload: UnsafeCell<[[u8; ICMP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]>,
    tx_payload: UnsafeCell<[[u8; ICMP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]>,
}

// SAFETY: buffers are only borrowed under the network service mutex.
unsafe impl Sync for UdpBuffers {}
unsafe impl Sync for IcmpBuffers {}

static UDP_BUFFERS: UdpBuffers = UdpBuffers {
    rx_meta: UnsafeCell::new(
        [[const { MaybeUninit::uninit() }; UDP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN],
    ),
    tx_meta: UnsafeCell::new(
        [[const { MaybeUninit::uninit() }; UDP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN],
    ),
    rx_payload: UnsafeCell::new([[0u8; UDP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]),
    tx_payload: UnsafeCell::new([[0u8; UDP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]),
};

static ICMP_BUFFERS: IcmpBuffers = IcmpBuffers {
    rx_meta: UnsafeCell::new(
        [[const { icmp::PacketMetadata::EMPTY }; ICMP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN],
    ),
    tx_meta: UnsafeCell::new(
        [[const { icmp::PacketMetadata::EMPTY }; ICMP_PACKET_METADATA_LEN]; SOCKET_STORAGE_LEN],
    ),
    rx_payload: UnsafeCell::new([[0u8; ICMP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]),
    tx_payload: UnsafeCell::new([[0u8; ICMP_BUFFER_SIZE]; SOCKET_STORAGE_LEN]),
};

/// Milliseconds since the start, when the last message arrived.
static NOW_MS: AtomicU64 = AtomicU64::new(0);

/// Reads the clock, once for each message: the work that follows takes less than a millisecond, and used to read it
/// for each packet. Gives the time in milliseconds.
pub(crate) fn read_clock() -> u64 {
    let mut ts = Timespec::default();
    // SAFETY: the kernel fills `ts`.
    let rc = unsafe { syscall::syscall2(syscall::SYS_CLOCK_GETTIME, CLOCK_MONOTONIC, &mut ts as *mut Timespec as u64) };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        let ms = (ts.tv_sec as u64).saturating_mul(1_000).saturating_add((ts.tv_nsec as u64) / 1_000_000);
        NOW_MS.store(ms, Ordering::Relaxed);
    }
    NOW_MS.load(Ordering::Relaxed)
}

/// The time of the last [`read_clock`].
pub(crate) fn now_ms() -> u64 {
    NOW_MS.load(Ordering::Relaxed)
}

/// The time of [`read_clock`], or `fallback` if there is no clock.
pub(super) fn smoltcp_now_ms(fallback: u64) -> Instant {
    let ms = match NOW_MS.load(Ordering::Relaxed) {
        0 => fallback,
        ms => ms,
    };
    Instant::from_millis(ms.min(i64::MAX as u64) as i64)
}

/// A random number of the kernel, mixed with the time if it has none to give.
pub(crate) fn random_u64() -> u64 {
    let mut random = [0u8; 8];
    // SAFETY: the kernel fills these 8 bytes.
    let rc = unsafe { syscall::syscall3(syscall::SYS_GETRANDOM, random.as_mut_ptr() as u64, 8, 0) };
    let mut now = Timespec::default();
    if rc != 8 {
        // SAFETY: the kernel fills `now`.
        unsafe { syscall::syscall2(syscall::SYS_CLOCK_GETTIME, CLOCK_MONOTONIC, &mut now as *mut Timespec as u64) };
    }
    u64::from_le_bytes(random) ^ (now.tv_nsec as u64) << 32 ^ now.tv_sec as u64
}

pub(super) fn ipv4_from_u32(ip: u32) -> Ipv4Address {
    Ipv4Address::new(
        ((ip >> 24) & 0xff) as u8,
        ((ip >> 16) & 0xff) as u8,
        ((ip >> 8) & 0xff) as u8,
        (ip & 0xff) as u8,
    )
}

pub(super) fn ip_addr(ip: Ip) -> IpAddress {
    match ip.as_v4() {
        Some(v4) => IpAddress::Ipv4(ipv4_from_u32(v4)),
        None => IpAddress::Ipv6(Ipv6Address::from_octets(ip.0)),
    }
}

pub(super) fn ip_listen_addr(ip: Ip) -> Option<IpAddress> {
    (!ip.is_any()).then(|| ip_addr(ip))
}

pub(super) fn ip_of(addr: IpAddress) -> Ip {
    match addr {
        IpAddress::Ipv4(addr) => Ip::v4(addr.to_bits()),
        IpAddress::Ipv6(addr) => Ip(addr.octets()),
    }
}

pub(super) fn endpoint_of(endpoint: IpEndpoint) -> (Ip, u16) {
    (ip_of(endpoint.addr), endpoint.port)
}

const NDP_PACKETS: usize = 16;

struct NdpBuffers {
    rx_meta: UnsafeCell<[raw::PacketMetadata; NDP_PACKETS]>,
    tx_meta: UnsafeCell<[raw::PacketMetadata; NDP_PACKETS]>,
    rx_payload: UnsafeCell<[u8; 16 * 1024]>,
    tx_payload: UnsafeCell<[u8; 1024]>,
}

// SAFETY: only borrowed under the network service mutex.
unsafe impl Sync for NdpBuffers {}

static NDP_BUFFERS: NdpBuffers = NdpBuffers {
    rx_meta: UnsafeCell::new([const { raw::PacketMetadata::EMPTY }; NDP_PACKETS]),
    tx_meta: UnsafeCell::new([const { raw::PacketMetadata::EMPTY }; NDP_PACKETS]),
    rx_payload: UnsafeCell::new([0; 16 * 1024]),
    tx_payload: UnsafeCell::new([0; 1024]),
};

/// Hears all the ICMPv6 of the link. To be called once.
pub(super) fn make_ndp_socket() -> raw::Socket<'static> {
    // SAFETY: the only call, so that nothing else borrows these buffers.
    let (rx_meta, tx_meta, rx, tx) = unsafe {
        (
            &mut *NDP_BUFFERS.rx_meta.get(),
            &mut *NDP_BUFFERS.tx_meta.get(),
            &mut *NDP_BUFFERS.rx_payload.get(),
            &mut *NDP_BUFFERS.tx_payload.get(),
        )
    };
    raw::Socket::new(
        Some(IpVersion::Ipv6),
        Some(IpProtocol::Icmpv6),
        raw::PacketBuffer::new(&mut rx_meta[..], &mut rx[..]),
        raw::PacketBuffer::new(&mut tx_meta[..], &mut tx[..]),
    )
}

/// Makes the memory of the TCP connections, and tells the kernel where it is. Its pages come when they are used.
pub(crate) fn make_tcp_memory() -> Result<(), i64> {
    let bells = &super::LINKS.bells;
    for (place, size) in [(&bells.rx_memory, RX_MEMORY), (&bells.tx_memory, TX_MEMORY)] {
        place.store(new_memory(0, size)?, Ordering::Release);
    }
    Ok(())
}

/// `size` bytes of 0, at `address`, in place of what was there, or anywhere if it is 0.
fn new_memory(address: u64, size: usize) -> Result<u64, i64> {
    const READ_WRITE: u64 = 1 | 2;
    const PRIVATE_ANONYMOUS: u64 = 0x02 | 0x20;
    const FIXED: u64 = 0x10;
    let flags = PRIVATE_ANONYMOUS | if address != 0 { FIXED } else { 0 };
    let nothing = u64::MAX;
    // SAFETY: new memory, or that of a connection that nobody uses any more (see `give_back`).
    let place = unsafe { syscall::syscall6(syscall::SYS_MMAP, address, size as u64, READ_WRITE, flags, nothing, 0) };
    if place > 0 { Ok(place as u64) } else { Err(place) }
}

/// The memory of these buffers. [`make_tcp_memory`] has made it.
pub(super) fn memory_of(buffers: Buffers) -> Memory {
    let bells = &super::LINKS.bells;
    let start = |place: &AtomicU64, at| (place.load(Ordering::Relaxed) + at as u64) as *mut u8;
    Memory { buffers, rx: start(&bells.rx_memory, buffers.rx_at), tx: start(&bells.tx_memory, buffers.tx_at) }
}

/// Gives the pages of these buffers back to the machine. Neither a connection nor the kernel uses them any more.
pub(super) fn give_back(buffers: Buffers) {
    let memory = memory_of(buffers);
    for (start, size) in [(memory.rx, buffers.rx_size), (memory.tx, buffers.tx_size)] {
        if let Err(errno) = new_memory(start as u64, size) {
            // The former pages are still there, and will do.
            crate::log_line(format_args!("network_server: memory not given back, errno {errno}\n"));
        }
    }
}

pub(super) fn make_tcp_socket(memory: Memory, domain: SocketDomain) -> tcp::Socket<'static> {
    // SAFETY: only one connection at a time has these buffers: see `crate::places`.
    let [rx, tx] = unsafe {
        [(memory.rx, memory.buffers.rx_size), (memory.tx, memory.buffers.tx_size)]
            .map(|(start, size)| &mut *core::ptr::slice_from_raw_parts_mut(start, size))
    };
    let mut socket = tcp::Socket::new(tcp::SocketBuffer::new(rx), tcp::SocketBuffer::new(tx));
    // Without it, a slow link is flooded, and loses most of what is sent. This one is that of Linux.
    socket.set_congestion_control(tcp::CongestionControl::Cubic);
    socket.set_ack_delay(domain.acknowledgement_delay());
    socket
}

pub(super) fn make_udp_socket(slot: usize) -> udp::Socket<'static> {
    // SAFETY: each slot is allocated only once while the socket is active.
    unsafe {
        let rx_meta_slots = &mut (*UDP_BUFFERS.rx_meta.get())[slot];
        let tx_meta_slots = &mut (*UDP_BUFFERS.tx_meta.get())[slot];
        let mut idx = 0usize;
        while idx < UDP_PACKET_METADATA_LEN {
            rx_meta_slots[idx].write(udp::PacketMetadata::EMPTY);
            tx_meta_slots[idx].write(udp::PacketMetadata::EMPTY);
            idx += 1;
        }
        let rx_meta: &'static mut [udp::PacketMetadata; UDP_PACKET_METADATA_LEN] =
            &mut *(rx_meta_slots.as_mut_ptr()
                as *mut [udp::PacketMetadata; UDP_PACKET_METADATA_LEN]);
        let tx_meta: &'static mut [udp::PacketMetadata; UDP_PACKET_METADATA_LEN] =
            &mut *(tx_meta_slots.as_mut_ptr()
                as *mut [udp::PacketMetadata; UDP_PACKET_METADATA_LEN]);
        let rx_payload: &'static mut [u8; UDP_BUFFER_SIZE] =
            &mut (*UDP_BUFFERS.rx_payload.get())[slot];
        let tx_payload: &'static mut [u8; UDP_BUFFER_SIZE] =
            &mut (*UDP_BUFFERS.tx_payload.get())[slot];
        udp::Socket::new(
            udp::PacketBuffer::new(&mut rx_meta[..], &mut rx_payload[..]),
            udp::PacketBuffer::new(&mut tx_meta[..], &mut tx_payload[..]),
        )
    }
}

pub(super) fn make_icmp_socket(slot: usize) -> icmp::Socket<'static> {
    // SAFETY: each slot is allocated only once while the socket is active.
    unsafe {
        let rx_meta: &'static mut [icmp::PacketMetadata; ICMP_PACKET_METADATA_LEN] =
            &mut (*ICMP_BUFFERS.rx_meta.get())[slot];
        let tx_meta: &'static mut [icmp::PacketMetadata; ICMP_PACKET_METADATA_LEN] =
            &mut (*ICMP_BUFFERS.tx_meta.get())[slot];
        let rx_payload: &'static mut [u8; ICMP_BUFFER_SIZE] =
            &mut (*ICMP_BUFFERS.rx_payload.get())[slot];
        let tx_payload: &'static mut [u8; ICMP_BUFFER_SIZE] =
            &mut (*ICMP_BUFFERS.tx_payload.get())[slot];
        icmp::Socket::new(
            icmp::PacketBuffer::new(&mut rx_meta[..], &mut rx_payload[..]),
            icmp::PacketBuffer::new(&mut tx_meta[..], &mut tx_payload[..]),
        )
    }
}

