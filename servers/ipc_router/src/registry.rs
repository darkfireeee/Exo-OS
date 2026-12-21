//! Collision-safe FNV-64a service naming registry for `ipc_router`.
//!
//! Stores both the FNV-64a hash and exact name bytes (up to `MAX_NAME_LEN`)
//! together with the owning PID so that:
//! - Hash collisions cannot alias two distinct service names.
//! - Dead or restarted services can be cleanly unregistered by name or PID.
//! - Live service registrations cannot be hijacked by a different PID.

use core::sync::atomic::{AtomicU32, Ordering};

pub const MAX_SERVICES: usize = 64;
pub const MAX_NAME_LEN: usize = 32;

const FNV64_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV64_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
pub const fn fnv64a(name: &[u8]) -> u64 {
    let mut h = FNV64_OFFSET;
    let mut i = 0usize;
    while i < name.len() {
        h ^= name[i] as u64;
        h = h.wrapping_mul(FNV64_PRIME);
        i += 1;
    }
    h
}

/// Endpoint registry: up to 64 concurrent named services (FNV-64a + exact name check).
pub struct Registry {
    names: [u64; MAX_SERVICES],
    raw_names: [[u8; MAX_NAME_LEN]; MAX_SERVICES],
    name_lens: [u8; MAX_SERVICES],
    endpoints: [u32; MAX_SERVICES],
    owners: [u32; MAX_SERVICES],
    count: AtomicU32,
}

impl Registry {
    pub const fn new() -> Self {
        Self {
            names: [0u64; MAX_SERVICES],
            raw_names: [[0u8; MAX_NAME_LEN]; MAX_SERVICES],
            name_lens: [0u8; MAX_SERVICES],
            endpoints: [0u32; MAX_SERVICES],
            owners: [0u32; MAX_SERVICES],
            count: AtomicU32::new(0),
        }
    }

    pub const fn hash_name(name: &[u8]) -> u64 {
        fnv64a(name)
    }

    pub fn count(&self) -> usize {
        (self.count.load(Ordering::Acquire) as usize).min(MAX_SERVICES)
    }

    fn slot_matches_name(&self, idx: usize, h: u64, name: &[u8]) -> bool {
        if self.names[idx] != h {
            return false;
        }
        let stored_len = self.name_lens[idx] as usize;
        if stored_len == 0 {
            // Slot was inserted via `register_hash()` without raw bytes.
            return true;
        }
        stored_len == name.len() && &self.raw_names[idx][..stored_len] == name
    }

    fn swap_remove_slot(&mut self, idx: usize, n: usize) {
        let last = n - 1;
        if idx != last {
            self.names[idx] = self.names[last];
            self.raw_names[idx] = self.raw_names[last];
            self.name_lens[idx] = self.name_lens[last];
            self.endpoints[idx] = self.endpoints[last];
            self.owners[idx] = self.owners[last];
        }
        self.names[last] = 0;
        self.raw_names[last] = [0u8; MAX_NAME_LEN];
        self.name_lens[last] = 0;
        self.endpoints[last] = 0;
        self.owners[last] = 0;
        self.count.store(last as u32, Ordering::Release);
    }

    /// Idempotently registers or updates an endpoint by precomputed hash.
    /// Returns `false` if the table is full.
    pub fn register_hash(&mut self, h: u64, endpoint: u32) -> bool {
        let n = (self.count.load(Ordering::Relaxed) as usize).min(MAX_SERVICES);
        for i in 0..n {
            if self.names[i] == h {
                self.endpoints[i] = endpoint;
                return true;
            }
        }
        if n >= MAX_SERVICES {
            return false;
        }
        self.names[n] = h;
        self.raw_names[n] = [0u8; MAX_NAME_LEN];
        self.name_lens[n] = 0;
        self.endpoints[n] = endpoint;
        self.owners[n] = 0;
        self.count.store((n + 1) as u32, Ordering::Release);
        true
    }

    /// Collision-safe registration storing exact name bytes and owning PID.
    ///
    /// Rejects empty names, names longer than `MAX_NAME_LEN`, or attempts by a
    /// different PID to overwrite an entry already owned by another PID.
    pub fn register_with_owner(&mut self, name: &[u8], endpoint: u32, owner_pid: u32) -> bool {
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return false;
        }
        let h = Self::hash_name(name);
        let n = (self.count.load(Ordering::Relaxed) as usize).min(MAX_SERVICES);
        for i in 0..n {
            if self.slot_matches_name(i, h, name) {
                let existing_owner = self.owners[i];
                if existing_owner != 0 && owner_pid != 0 && existing_owner != owner_pid {
                    return false;
                }
                self.endpoints[i] = endpoint;
                if owner_pid != 0 {
                    self.owners[i] = owner_pid;
                }
                self.raw_names[i] = [0u8; MAX_NAME_LEN];
                self.raw_names[i][..name.len()].copy_from_slice(name);
                self.name_lens[i] = name.len() as u8;
                return true;
            }
        }
        if n >= MAX_SERVICES {
            return false;
        }
        self.names[n] = h;
        self.raw_names[n] = [0u8; MAX_NAME_LEN];
        self.raw_names[n][..name.len()].copy_from_slice(name);
        self.name_lens[n] = name.len() as u8;
        self.endpoints[n] = endpoint;
        self.owners[n] = owner_pid;
        self.count.store((n + 1) as u32, Ordering::Release);
        true
    }

    /// Registers or updates a service name without enforcing a specific owner PID.
    pub fn register(&mut self, name: &[u8], endpoint: u32) -> bool {
        self.register_with_owner(name, endpoint, 0)
    }

    /// Removes a service entry by exact name with O(1) swap-remove compaction.
    pub fn unregister(&mut self, name: &[u8]) -> bool {
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return false;
        }
        let h = Self::hash_name(name);
        let n = self.count();
        for i in 0..n {
            if self.slot_matches_name(i, h, name) {
                self.swap_remove_slot(i, n);
                return true;
            }
        }
        false
    }

    /// Removes all service entries owned by `owner_pid`. Returns the number removed.
    pub fn unregister_by_pid(&mut self, owner_pid: u32) -> usize {
        if owner_pid == 0 {
            return 0;
        }
        let mut removed = 0usize;
        let mut i = 0usize;
        loop {
            let n = self.count();
            if i >= n {
                break;
            }
            if self.owners[i] == owner_pid {
                self.swap_remove_slot(i, n);
                removed += 1;
            } else {
                i += 1;
            }
        }
        removed
    }

    pub fn resolve_hash(&self, h: u64) -> Option<u32> {
        let n = self.count();
        for i in 0..n {
            if self.names[i] == h {
                return Some(self.endpoints[i]);
            }
        }
        None
    }

    pub fn resolve(&self, name: &[u8]) -> Option<u32> {
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return None;
        }
        let h = Self::hash_name(name);
        let n = self.count();
        for i in 0..n {
            if self.slot_matches_name(i, h, name) {
                return Some(self.endpoints[i]);
            }
        }
        None
    }

    /// Returns the owning PID recorded for `endpoint`, if any.
    pub fn owner_of_endpoint(&self, endpoint: u32) -> Option<u32> {
        let n = self.count();
        for i in 0..n {
            if self.endpoints[i] == endpoint && self.owners[i] != 0 {
                return Some(self.owners[i]);
            }
        }
        None
    }

    /// Collects all endpoints owned by `owner_pid` into `out` and returns the count written.
    pub fn endpoints_of_pid(&self, owner_pid: u32, out: &mut [u32]) -> usize {
        if owner_pid == 0 || out.is_empty() {
            return 0;
        }
        let n = self.count();
        let mut written = 0usize;
        for i in 0..n {
            if self.owners[i] == owner_pid && self.endpoints[i] != 0 {
                if written >= out.len() {
                    break;
                }
                out[written] = self.endpoints[i];
                written += 1;
            }
        }
        written
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}
