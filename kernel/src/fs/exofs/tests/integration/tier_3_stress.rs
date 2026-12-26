use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError};

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::vec::Vec;

fn ok<T, E: core::fmt::Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(value) => value,
        Err(err) => panic!("unexpected error: {err:?}"),
    }
}

fn make_payload(seed: u8, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        let value = seed
            .wrapping_mul(31)
            .wrapping_add((i & 0xFF) as u8)
            .wrapping_add(((i >> 3) & 0x7F) as u8);
        out.push(value);
        i += 1;
    }
    out
}
