//! Threads with a fixed priority, the highest first.

use super::super::task::ThreadControlBlock;
use alloc::vec::Vec;
use core::ptr::NonNull;

/// Number of RT levels (priorities 0–99).
pub const RT_LEVELS: usize = 100;

// ─────────────────────────────────────────────────────────────────────────────
// RtBitmap — O(1) find_first_set for 100 RT levels
// ─────────────────────────────────────────────────────────────────────────────

/// 128-bit bitmap for 100 RT priority levels.
/// Bit N = 1 -> at least one thread of priority N is ready.
#[derive(Default)]
#[repr(C)]
pub(super) struct RtBitmap {
    bits: [u64; 2], // 128 bits -> covers 100 levels with margin
}

impl RtBitmap {
    #[inline(always)]
    fn set(&mut self, prio: u8) {
        debug_assert!((prio as usize) < RT_LEVELS);
        let word = prio as usize / 64;
        let bit = prio as usize % 64;
        self.bits[word] |= 1u64 << bit;
    }

    #[inline(always)]
    pub(super) fn clear(&mut self, prio: u8) {
        let word = prio as usize / 64;
        let bit = prio as usize % 64;
        self.bits[word] &= !(1u64 << bit);
    }

    /// Returns highest priority (lowest value) ready.
    /// O(1) via leading/trailing zeros instruction.
    #[inline(always)]
    pub(super) fn find_highest_prio(&self) -> Option<u8> {
        if self.bits[0] != 0 {
            Some(self.bits[0].trailing_zeros() as u8)
        } else if self.bits[1] != 0 {
            Some(64 + self.bits[1].trailing_zeros() as u8)
        } else {
            None
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RT Run Queue — per priority level, doubly linked (static indices)
// ─────────────────────────────────────────────────────────────────────────────

/// A slot in the RT queue (stores a TCB pointer + doubly-linked link).
pub(super) struct RtEntry {
    pub(super) tcb: Option<NonNull<ThreadControlBlock>>,
    pub(super) next: u16, // next index in array (0xFFFF = end)
    pub(super) prev: u16, // previous index
}

pub(super) const RT_QUEUE_NONE: u16 = 0xFFFF;

/// Complete RT queue: 100 heads + entry pool.
pub(super) struct RtRunQueue {
    /// Head of each level (index in `entries`, RT_QUEUE_NONE if empty).
    pub(super) heads: [u16; RT_LEVELS],
    /// Doubly-linked entry pool.
    pub(super) entries: Vec<RtEntry>,
    /// Next free slot in entries.
    free_head: u16,
    /// Bitmap of non-empty levels.
    pub(super) bitmap: RtBitmap,
    /// Total number of ready RT threads.
    pub(super) count: u32,
}

impl RtRunQueue {
    pub(super) fn new(capacity: usize) -> Self {
        let entries = (0..capacity).map(|_| RtEntry { tcb: None, next: RT_QUEUE_NONE, prev: RT_QUEUE_NONE }).collect();
        let mut queue = Self { heads: [RT_QUEUE_NONE; RT_LEVELS], entries, free_head: 0, bitmap: RtBitmap::default(), count: 0 };
        queue.empty();
        queue
    }

    /// Forgets all threads.
    pub(super) fn empty(&mut self) {
        // Free list: 0 -> 1 -> 2 -> ... -> capacity-1 -> NONE
        let last = self.entries.len() - 1;
        for (i, entry) in self.entries.iter_mut().enumerate() {
            *entry = RtEntry { tcb: None, next: if i == last { RT_QUEUE_NONE } else { i as u16 + 1 }, prev: RT_QUEUE_NONE };
        }
        (self.heads, self.free_head, self.bitmap, self.count) = ([RT_QUEUE_NONE; RT_LEVELS], 0, RtBitmap::default(), 0);
    }

    /// Enqueues an RT thread at the end of its priority queue (FIFO within level).
    pub(super) fn enqueue(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
        // SAFETY: tcb is a valid NonNull<ThreadControlBlock> supplied by
        // pick_next / enqueue — run queue is the sole owner.
        // Preemption is disabled (PerCpuRunQueue invariant).
        let raw_prio = unsafe { tcb.as_ref() }.priority.0 as usize;
        let prio = raw_prio.min(RT_LEVELS - 1);
        debug_assert!(raw_prio < RT_LEVELS, "RT priority >= RT_LEVELS clamped");

        let slot = self.alloc_slot();
        let Some(slot_idx) = slot else {
            return false;
        };

        self.entries[slot_idx].tcb = Some(tcb);
        self.entries[slot_idx].next = RT_QUEUE_NONE;

        // Add to end of level list (FIFO = Round-Robin fairness).
        let head = self.heads[prio];
        if head == RT_QUEUE_NONE {
            self.entries[slot_idx].prev = RT_QUEUE_NONE;
            self.heads[prio] = slot_idx as u16;
        } else {
            // Find tail.
            let mut cur = head;
            loop {
                let nxt = self.entries[cur as usize].next;
                if nxt == RT_QUEUE_NONE {
                    break;
                }
                cur = nxt;
            }
            self.entries[cur as usize].next = slot_idx as u16;
            self.entries[slot_idx].prev = cur;
        }

        self.bitmap.set(prio as u8);
        self.count += 1;
        true
    }

    /// Dequeues and returns highest priority thread (O(1) via bitmap).
    pub(super) fn dequeue_highest(&mut self) -> Option<NonNull<ThreadControlBlock>> {
        let prio = self.bitmap.find_highest_prio()? as usize;
        let slot_idx = self.heads[prio] as usize;
        let tcb = self.entries[slot_idx].tcb.take()?;

        // Advance list head.
        let next = self.entries[slot_idx].next;
        self.heads[prio] = next;
        if next != RT_QUEUE_NONE {
            self.entries[next as usize].prev = RT_QUEUE_NONE;
        } else {
            // Empty level -> clear bit.
            self.bitmap.clear(prio as u8);
        }

        self.free_slot(slot_idx);
        self.count -= 1;
        Some(tcb)
    }

    fn alloc_slot(&mut self) -> Option<usize> {
        if self.free_head == RT_QUEUE_NONE {
            return None;
        }
        let idx = self.free_head as usize;
        self.free_head = self.entries[idx].next;
        self.entries[idx].next = RT_QUEUE_NONE;
        self.entries[idx].prev = RT_QUEUE_NONE;
        Some(idx)
    }

    pub(super) fn free_slot(&mut self, idx: usize) {
        self.entries[idx].tcb = None;
        self.entries[idx].next = self.free_head;
        self.free_head = idx as u16;
    }
}
