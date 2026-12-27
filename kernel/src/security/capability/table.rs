//! # security/capability/table.rs — Who holds which token
//!
//! A map from objects to rights, in a fixed array: nothing is allocated, and a check takes no lock. Taking a token back
//! changes its generation: the copies that are around are worth nothing from then on.
//!
//! The kernel has one for the tokens of the services (`service_tokens.rs`), each process a small one for the places of the
//! system that it may change (`places.rs`).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use super::rights::Rights;
use super::token::{CapObjectType, CapToken, ObjectId};
use super::verify::CapError;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Tokens that the table of the kernel holds.
pub const CAP_TABLE_CAPACITY: usize = 512;
/// Tokens that a process holds: more than there are commands of the administrator at one time.
pub const TOKENS_OF_A_PROCESS: usize = 16;

/// Empty slot marker.
const SLOT_FREE: u64 = u64::MAX;
/// The slot of a token that was given back: free for another one, but the search goes on behind it. As a free slot, it hid
/// the tokens that had been put further: they could not be taken back any more, and came to life again later.
const SLOT_GIVEN_BACK: u64 = u64::MAX - 1;

// ─────────────────────────────────────────────────────────────────────────────
// CapEntry — internal table entry
// ─────────────────────────────────────────────────────────────────────────────

/// Internal entry in CapTable.
/// Size: 8+4+4+4+4 = 24 bytes, aligned to 8.
#[repr(C)]
struct CapEntry {
    /// Object identifier — SLOT_FREE if free.
    object_id: AtomicU64,
    /// Rights granted for this object.
    rights: AtomicU32,
    /// Current generation — incremented upon revocation.
    generation: AtomicU32,
    /// Object type — stored for fast validation.
    type_tag: AtomicU32,
    /// Padding for cache-line-friendly alignment.
    _pad: AtomicU32,
}

impl CapEntry {
    const fn new_free() -> Self {
        Self {
            object_id: AtomicU64::new(SLOT_FREE),
            rights: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            type_tag: AtomicU32::new(0),
            _pad: AtomicU32::new(0),
        }
    }

    #[inline(always)]
    fn is_free(&self) -> bool {
        matches!(self.object_id.load(Ordering::Acquire), SLOT_FREE | SLOT_GIVEN_BACK)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CapTable — main structure
// ─────────────────────────────────────────────────────────────────────────────

/// `N` tokens at most, a power of two.
pub struct CapTable<const N: usize = CAP_TABLE_CAPACITY> {
    /// Fixed array of entries — no heap allocation.
    entries: [CapEntry; N],
    /// Mutex for mutations (grant, revoke, inherit).
    /// Not taken on verify() path except fallback.
    write_lock: Mutex<()>,
    /// Number of currently occupied entries.
    count: AtomicU32,
}

// ─────────────────────────────────────────────────────────────────────────────
// CapTable implementation
// ─────────────────────────────────────────────────────────────────────────────

// SAFETY: CapTable contains only atomic types + Mutex.
// Concurrent accesses are properly synchronized.
unsafe impl<const N: usize> Send for CapTable<N> {}
unsafe impl<const N: usize> Sync for CapTable<N> {}

impl<const N: usize> CapTable<N> {
    /// Creates a new empty CapTable.
    pub fn new() -> Self {
        const { assert!(N.is_power_of_two()) };
        Self {
            entries: core::array::from_fn(|_| CapEntry::new_free()),
            write_lock: Mutex::new(()),
            count: AtomicU32::new(0),
        }
    }

    /// The table of a child at `fork`: the same tokens, at the same generations.
    pub fn inherit_from(parent: &Self) -> Self {
        let child = Self::new();
        let _guard = parent.write_lock.lock();
        let mut inherited = 0u32;
        for i in 0..N {
            let oid = parent.entries[i].object_id.load(Ordering::Acquire);
            if oid != SLOT_FREE {
                let tt = parent.entries[i].type_tag.load(Ordering::Relaxed);
                child.entries[i].object_id.store(oid, Ordering::Relaxed);
                child.entries[i].rights.store(parent.entries[i].rights.load(Ordering::Relaxed), Ordering::Relaxed);
                child.entries[i].generation.store(
                    parent.entries[i].generation.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
                child.entries[i].type_tag.store(tt, Ordering::Release);
                inherited += u32::from(oid != SLOT_GIVEN_BACK);
            }
        }
        child.count.store(inherited, Ordering::Release);
        child
    }

    // ── Hashing ObjectId → index ─────────────────────────────────────────────

    /// Hashes an ObjectId into a starting index in the array.
    /// Uses 64-bit FNV-1a condensed to 9 bits.
    #[inline(always)]
    fn hash_index(oid: ObjectId) -> usize {
        let h = oid.0.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let h = h ^ (h >> 30);
        (h as usize) & (N - 1)
    }

    // ── Slot lookup ──────────────────────────────────────────────────────────

    /// Finds the entry index for a given ObjectId (linear probe).
    /// Returns None if not found.
    #[inline]
    fn find_slot(&self, oid: ObjectId) -> Option<usize> {
        let start = Self::hash_index(oid);
        for probe in 0..N {
            let idx = (start + probe) & (N - 1);
            let entry = &self.entries[idx];
            let stored = entry.object_id.load(Ordering::Acquire);
            if stored == oid.0 {
                return Some(idx);
            }
            if stored == SLOT_FREE {
                // No wrapped-around possible without more filling
                return None;
            }
        }
        None
    }

    /// Finds a free slot — used during grant().
    #[inline]
    fn find_free_slot(&self, oid: ObjectId) -> Option<usize> {
        // The slot of this very object, that may be behind one that was given back.
        if let Some(own) = self.find_slot(oid) {
            return Some(own);
        }
        let start = Self::hash_index(oid);
        (0..N).map(|probe| (start + probe) & (N - 1)).find(|&idx| self.entries[idx].is_free())
    }

    // ── Public API ───────────────────────────────────────────────────────────

    /// Adds an entry to the table and returns the corresponding CapToken.
    ///
    /// # Errors
    /// - `CapError::TableFull` if the table is full.
    ///
    /// # Thread-safety
    /// Acquires the write mutex.
    pub fn grant(
        &self,
        object_id: ObjectId,
        rights: Rights,
        type_tag: CapObjectType,
    ) -> Result<CapToken, CapError> {
        let _guard = self.write_lock.lock();
        self.write(object_id, rights, type_tag)
    }

    /// With `write_lock`.
    fn write(&self, object_id: ObjectId, rights: Rights, type_tag: CapObjectType) -> Result<CapToken, CapError> {
        let idx = self.find_free_slot(object_id).ok_or(CapError::TableFull)?;
        let entry = &self.entries[idx];

        let gen = if entry.is_free() {
            // New slot — generation 0
            entry.rights.store(rights.bits(), Ordering::Release);
            entry.type_tag.store(type_tag as u32, Ordering::Release);
            entry.generation.store(0, Ordering::Release);
            // Atomic publication of ObjectId — must be LAST
            entry.object_id.store(object_id.0, Ordering::Release);
            self.count.fetch_add(1, Ordering::Relaxed);
            0
        } else {
            // Update of existing slot (re-grant after revocation) — bump generation to invalidate stale tokens
            let current_gen = entry.generation.load(Ordering::Acquire);
            let next_gen = current_gen.wrapping_add(1).max(1);
            entry.generation.store(next_gen, Ordering::Release);
            entry.rights.store(rights.bits(), Ordering::Release);
            entry.type_tag.store(type_tag as u32, Ordering::Release);
            next_gen
        };

        Ok(CapToken::new(object_id, rights, gen, type_tag))
    }

    /// Completely removes an entry (frees the slot).
    /// Used during object destruction.
    pub fn remove(&self, object_id: ObjectId) -> Result<(), CapError> {
        let _guard = self.write_lock.lock();
        if let Some(idx) = self.find_slot(object_id) {
            // First revoke (increment generation)
            self.entries[idx].generation.fetch_add(1, Ordering::Release);
            // Then free the slot by marking it free
            self.entries[idx]
                .object_id
                .store(SLOT_GIVEN_BACK, Ordering::Release);
            self.entries[idx].rights.store(0, Ordering::Release);
            self.count.fetch_sub(1, Ordering::Relaxed);
            Ok(())
        } else {
            Err(CapError::ObjectNotFound)
        }
    }

    /// Loads the entry for a given ObjectId — used by `revocation::verify()`.
    #[inline]
    pub(super) fn get(&self, object_id: ObjectId) -> Option<CapEntryView> {
        if let Some(idx) = self.find_slot(object_id) {
            let entry = &self.entries[idx];
            let rights = Rights::from_bits_truncate(entry.rights.load(Ordering::Acquire));
            let gen = entry.generation.load(Ordering::Acquire);
            let tt = CapObjectType::from_u16(entry.type_tag.load(Ordering::Acquire) as u16);
            Some(CapEntryView {
                rights,
                generation: gen,
                type_tag: tt,
            })
        } else {
            None
        }
    }

    /// Checks whether the object exists in the table.
    #[cfg(test)]
    #[inline]
    pub fn contains(&self, object_id: ObjectId) -> bool {
        self.find_slot(object_id).is_some()
    }

    /// Whether it has a token for `object_id`, of this type, that gives at least the `required` rights.
    #[inline]
    pub fn check_object(&self, object_id: ObjectId, required: Rights, ty: CapObjectType) -> bool {
        match self.get(object_id) {
            Some(v) => v.type_tag == ty && v.rights.contains(required),
            None => false,
        }
    }

    /// Number of active entries.
    #[cfg(test)]
    #[inline]
    pub fn len(&self) -> usize {
        self.count.load(Ordering::Relaxed) as usize
    }
}

impl<const N: usize> Default for CapTable<N> {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CapEntryView — read view
// ─────────────────────────────────────────────────────────────────────────────

/// Read view of an entry — returned by `get()`.
#[derive(Debug, Clone, Copy)]
pub struct CapEntryView {
    pub rights: Rights,
    pub generation: u32,
    pub type_tag: CapObjectType,
}

#[cfg(test)]
mod tier_sec_tests {
    use super::*;

    const R_READ: u32 = 1 << 0;
    const R_WRITE: u32 = 1 << 1;

    fn oid(v: u64) -> ObjectId {
        ObjectId::from_raw(v)
    }
    fn r(bits: u32) -> Rights {
        Rights::from_bits_truncate(bits)
    }

    /// FIX-SEC-T0: `check_object` really enforces rights + type (not a self-declared
    /// bitmask). This proves that ExoFS enforcement is not theater.
    #[test]
    fn check_object_enforces_rights_and_type() {
        let t = CapTable::<CAP_TABLE_CAPACITY>::new();
        t.grant(oid(42), r(R_READ), CapObjectType::FileInode)
            .unwrap();
        assert!(t.check_object(oid(42), r(R_READ), CapObjectType::FileInode));
        assert!(!t.check_object(oid(42), r(R_WRITE), CapObjectType::FileInode)); // no WRITE
        assert!(!t.check_object(oid(42), r(R_READ), CapObjectType::IpcEndpoint)); // wrong type
        assert!(!t.check_object(oid(99), r(R_READ), CapObjectType::FileInode)); // unknown object
    }

    /// Revocation (remove) invalidates cap → check denies.
    #[test]
    fn revoke_then_check_denies() {
        let t = CapTable::<CAP_TABLE_CAPACITY>::new();
        t.grant(oid(7), r(R_READ | R_WRITE), CapObjectType::FileInode)
            .unwrap();
        assert!(t.check_object(oid(7), r(R_WRITE), CapObjectType::FileInode));
        t.remove(oid(7)).unwrap();
        assert!(!t.check_object(oid(7), r(R_READ), CapObjectType::FileInode));
    }

    #[test]
    fn a_child_has_the_tokens_of_its_parent() {
        let parent = CapTable::<CAP_TABLE_CAPACITY>::new();
        parent.grant(oid(0), r(R_READ | R_WRITE), CapObjectType::FileInode).unwrap();
        let child = CapTable::inherit_from(&parent);
        assert!(child.check_object(oid(0), r(R_READ | R_WRITE), CapObjectType::FileInode));
        assert_eq!(child.len(), 1);
    }

    /// A small table is full, says so, and forgets nothing.
    #[test]
    fn a_full_table_refuses_one_more_and_keeps_the_others() {
        const FILE: CapObjectType = CapObjectType::FileInode;
        let table = CapTable::<TOKENS_OF_A_PROCESS>::new();
        let room = TOKENS_OF_A_PROCESS as u64;
        assert!((1..=room).all(|n| table.grant(oid(n), r(R_READ), FILE).is_ok()));
        assert_eq!(table.grant(oid(99), r(R_READ), FILE).err(), Some(CapError::TableFull));
        // Each one that is given back makes room for one, wherever it is.
        for n in 1..=room {
            table.remove(oid(n)).unwrap();
            assert!(table.grant(oid(100 + n), r(R_READ), FILE).is_ok());
            assert!(!table.check_object(oid(n), r(R_READ), FILE));
            assert!((n + 1..=room).chain(101..=100 + n).all(|n| table.check_object(oid(n), r(R_READ), FILE)));
        }
        let child = CapTable::inherit_from(&table);
        assert!((101..=100 + room).all(|n| child.check_object(oid(n), r(R_READ), FILE)));
    }
}
