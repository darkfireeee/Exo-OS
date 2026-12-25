//! Network time that cannot be forged: client side of NTS (RFC 8915) over NTPv4 (RFC 5905).
//!
//! Plain NTP can be changed by anybody on the way, and a wrong date makes an expired certificate
//! good again. Here, a TLS session gives keys and cookies ([`ke`]), and each answer is
//! authenticated with them ([`packet`]). Then the servers have to agree ([`choice`]).
//!
//! Protocol only: the caller sends and receives the bytes, and gives the random numbers and clocks.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod choice;
pub mod ke;
pub mod packet;
