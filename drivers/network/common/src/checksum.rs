//! checksum.rs — Software network checksum computation and offload flags
//!
//! Compliant with RFC 1071, RFC 793 (TCP), RFC 768 (UDP).
//! RULE SRV-02: pure integer arithmetic (u32/u16) with no floating-point or SIMD.

pub const VIRTIO_NET_F_CSUM: u64 = 1 << 0;
pub const VIRTIO_NET_F_GUEST_CSUM: u64 = 1 << 1;

pub const NET_CSUM_OFFLOAD_NONE: u32 = 0;
pub const NET_CSUM_OFFLOAD_TCP: u32 = 1 << 0;
pub const NET_CSUM_OFFLOAD_UDP: u32 = 1 << 1;
pub const NET_CSUM_OFFLOAD_IP: u32 = 1 << 2;

/// RFC 1071 checksum over a byte slice using 16-bit accumulation
pub fn rfc1071_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);

    for chunk in &mut chunks {
        let word = u16::from_be_bytes([chunk[0], chunk[1]]);
        sum = sum.wrapping_add(word as u32);
    }

    if let [b] = chunks.remainder() {
        let word = u16::from_be_bytes([*b, 0]);
        sum = sum.wrapping_add(word as u32);
    }

    while (sum >> 16) != 0 {
        sum = (sum & 0xffff).wrapping_add(sum >> 16);
    }

    !(sum as u16)
}

/// Computes the IPv4 pseudo-header sum for TCP or UDP
pub fn ipv4_pseudo_header_sum(src_ip: &[u8; 4], dst_ip: &[u8; 4], protocol: u8, length: u16) -> u32 {
    let mut sum: u32 = 0;

    let src_high = u16::from_be_bytes([src_ip[0], src_ip[1]]) as u32;
    let src_low = u16::from_be_bytes([src_ip[2], src_ip[3]]) as u32;
    let dst_high = u16::from_be_bytes([dst_ip[0], dst_ip[1]]) as u32;
    let dst_low = u16::from_be_bytes([dst_ip[2], dst_ip[3]]) as u32;

    sum = sum.wrapping_add(src_high);
    sum = sum.wrapping_add(src_low);
    sum = sum.wrapping_add(dst_high);
    sum = sum.wrapping_add(dst_low);
    sum = sum.wrapping_add(protocol as u32);
    sum = sum.wrapping_add(length as u32);

    sum
}

/// Computes the complete TCP checksum (pseudo-header + TCP payload)
pub fn tcp_checksum(src_ip: &[u8; 4], dst_ip: &[u8; 4], tcp_segment: &[u8]) -> u16 {
    let mut sum = ipv4_pseudo_header_sum(src_ip, dst_ip, 6, tcp_segment.len() as u16);

    let mut chunks = tcp_segment.chunks_exact(2);
    for chunk in &mut chunks {
        let word = u16::from_be_bytes([chunk[0], chunk[1]]);
        sum = sum.wrapping_add(word as u32);
    }

    if let [b] = chunks.remainder() {
        let word = u16::from_be_bytes([*b, 0]);
        sum = sum.wrapping_add(word as u32);
    }

    while (sum >> 16) != 0 {
        sum = (sum & 0xffff).wrapping_add(sum >> 16);
    }

    !(sum as u16)
}

/// Computes the complete UDP checksum (pseudo-header + UDP datagram)
pub fn udp_checksum(src_ip: &[u8; 4], dst_ip: &[u8; 4], udp_datagram: &[u8]) -> u16 {
    let mut sum = ipv4_pseudo_header_sum(src_ip, dst_ip, 17, udp_datagram.len() as u16);

    let mut chunks = udp_datagram.chunks_exact(2);
    for chunk in &mut chunks {
        let word = u16::from_be_bytes([chunk[0], chunk[1]]);
        sum = sum.wrapping_add(word as u32);
    }

    if let [b] = chunks.remainder() {
        let word = u16::from_be_bytes([*b, 0]);
        sum = sum.wrapping_add(word as u32);
    }

    while (sum >> 16) != 0 {
        sum = (sum & 0xffff).wrapping_add(sum >> 16);
    }

    let csum = !(sum as u16);
    // In UDP, if the computed checksum is 0, transmit 0xFFFF (0 means no checksum)
    if csum == 0 {
        0xffff
    } else {
        csum
    }
}
