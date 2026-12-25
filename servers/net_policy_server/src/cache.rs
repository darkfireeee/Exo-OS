//! Bounded DNS answer cache. Lifetimes are the admission lifetimes (DNS TTL
//! clamped by the policy), so a cached answer and its admissions expire together.

use exo_syscall_abi::Ip;

/// Most names kept.
pub const CACHE_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: Vec<u8>,
    addrs: Vec<Ip>,
    expires_ms: u64,
}

#[derive(Debug, Default)]
pub struct DnsCache {
    entries: Vec<Entry>,
}

impl DnsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Addresses for `name` and the seconds left, if cached and not expired.
    pub fn get(&self, name: &[u8], now_ms: u64) -> Option<(Vec<Ip>, u32)> {
        self.entries
            .iter()
            .find(|e| e.name == name && e.expires_ms > now_ms)
            .map(|e| {
                (
                    e.addrs.clone(),
                    ((e.expires_ms - now_ms + 999) / 1000) as u32,
                )
            })
    }

    /// Insert or replace. When full, drop expired entries, then the one that
    /// expires soonest.
    pub fn insert(&mut self, name: &[u8], addrs: &[Ip], lifetime_secs: u32, now_ms: u64) {
        let expires_ms = now_ms.saturating_add(lifetime_secs as u64 * 1000);
        if let Some(e) = self.entries.iter_mut().find(|e| e.name == name) {
            e.addrs = addrs.to_vec();
            e.expires_ms = expires_ms;
            return;
        }
        if self.entries.len() >= CACHE_CAPACITY {
            self.entries.retain(|e| e.expires_ms > now_ms);
        }
        if self.entries.len() >= CACHE_CAPACITY {
            if let Some((i, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.expires_ms)
            {
                self.entries.swap_remove(i);
            }
        }
        self.entries.push(Entry {
            name: name.to_vec(),
            addrs: addrs.to_vec(),
            expires_ms,
        });
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V6: Ip = Ip([0x20, 1, 0xD, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);

    #[test]
    fn hit_expiry_and_replacement() {
        let mut c = DnsCache::new();
        c.insert(b"a.example", &[Ip::v4(1), V6], 300, 1_000);
        assert_eq!(c.get(b"a.example", 1_000), Some((vec![Ip::v4(1), V6], 300)));
        assert_eq!(c.get(b"a.example", 250_500), Some((vec![Ip::v4(1), V6], 51)));
        assert_eq!(c.get(b"a.example", 301_000), None);
        c.insert(b"a.example", &[Ip::v4(3)], 60, 400_000);
        assert_eq!(c.get(b"a.example", 400_000), Some((vec![Ip::v4(3)], 60)));
        assert_eq!(c.len(), 1);
        assert_eq!(c.get(b"b.example", 0), None);
    }

    #[test]
    fn capacity_is_bounded() {
        let mut c = DnsCache::new();
        for i in 0..CACHE_CAPACITY + 10 {
            c.insert(
                format!("h{i}.example").as_bytes(),
                &[Ip::v4(i as u32)],
                300 + i as u32,
                0,
            );
        }
        assert_eq!(c.len(), CACHE_CAPACITY);
        // The soonest-expiring names were dropped first.
        assert_eq!(c.get(b"h0.example", 0), None);
        assert!(c
            .get(format!("h{}.example", CACHE_CAPACITY + 9).as_bytes(), 0)
            .is_some());
    }
}
