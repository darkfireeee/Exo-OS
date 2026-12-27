#![allow(unsafe_code)]
#![allow(unused)]

/// The first sequence number of a connection is all that keeps strangers from writing into it, and whoever opens one sees
/// how it was drawn. SipHash-2-4 of a counter, with a secret key: those that were seen do not tell the next one.
pub(crate) struct Rand {
    key: [u64; 2],
    count: u64,
}

// The key is not for a log.
impl core::fmt::Debug for Rand {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Rand").finish_non_exhaustive()
    }
}

/// SipHash-2-4 of eight bytes.
const fn siphash([k0, k1]: [u64; 2], message: u64) -> u64 {
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    const fn rounds(mut v: [u64; 4], count: usize) -> [u64; 4] {
        let mut done = 0;
        while done < count {
            v[0] = v[0].wrapping_add(v[1]);
            v[2] = v[2].wrapping_add(v[3]);
            v[1] = v[1].rotate_left(13) ^ v[0];
            v[3] = v[3].rotate_left(16) ^ v[2];
            v[0] = v[0].rotate_left(32);
            v[2] = v[2].wrapping_add(v[1]);
            v[0] = v[0].wrapping_add(v[3]);
            v[1] = v[1].rotate_left(17) ^ v[2];
            v[3] = v[3].rotate_left(21) ^ v[0];
            v[2] = v[2].rotate_left(32);
            done += 1;
        }
        v
    }
    let blocks = [message, 8 << 56];
    let mut i = 0;
    while i < blocks.len() {
        v[3] ^= blocks[i];
        v = rounds(v, 2);
        v[0] ^= blocks[i];
        i += 1;
    }
    v[2] ^= 0xff;
    v = rounds(v, 4);
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

impl Rand {
    pub(crate) const fn new(key: [u64; 2]) -> Self {
        Self { key, count: 0 }
    }

    pub(crate) fn rand_u32(&mut self) -> u32 {
        self.count += 1;
        siphash(self.key, self.count) as u32
    }

    pub(crate) fn rand_u16(&mut self) -> u16 {
        let n = self.rand_u32();
        (n ^ (n >> 16)) as u16
    }

    pub(crate) fn rand_source_port(&mut self) -> u16 {
        loop {
            let res = self.rand_u16();
            if res > 1024 {
                return res;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test vector of the authors: key 00..0f, message 00..07.
    #[test]
    fn siphash_is_the_real_one() {
        let word = |start: u8| u64::from_le_bytes(core::array::from_fn(|i| start + i as u8));
        assert_eq!(siphash([word(0), word(8)], word(0)), 0x93f5_f579_9a93_2462);
    }

    /// What an attacker did with the old generator: find its state from what it had given, and go on from there.
    #[test]
    fn numbers_do_not_follow_the_old_recurrence() {
        const M: u64 = 0xbb2efcec3c39611d;
        const A: u64 = 0x7590ef39;
        let mut rand = Rand::new([1, 2]);
        let seen: [u32; 64] = core::array::from_fn(|_| rand.rand_u32());
        let follows = seen.windows(2).filter(|pair| {
            let next = u64::from(pair[0]).wrapping_mul(M).wrapping_add(A);
            (next >> (29 - (next >> 61))) as u32 == pair[1]
        });
        assert_eq!(follows.count(), 0);
        assert_ne!(seen, core::array::from_fn(|i| siphash([1, 3], i as u64 + 1) as u32));
    }
}
