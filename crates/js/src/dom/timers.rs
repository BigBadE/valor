//! Timer registry backing `setTimeout` / `clearTimeout`.
//!
//! Timers hold their JS callback as a `v8::Global<Function>`. Because this engine
//! is headless and single-threaded, the event loop drains timers in *logical*
//! order — earliest `delay` first, insertion order as the tiebreak — rather than
//! against a wall clock. That preserves relative ordering (and microtask-before-
//! macrotask semantics, enforced by the loop) without needing a real scheduler.

use v8::{Function, Global};

/// A single scheduled (one-shot) timer.
pub(super) struct Timer {
    id: u32,
    delay_ms: f64,
    seq: u64,
    callback: Global<Function>,
}

/// Pending one-shot timers, ordered on drain.
#[derive(Default)]
pub(super) struct Timers {
    pending: Vec<Timer>,
    next_id: u32,
    seq: u64,
}

impl Timers {
    /// Schedule `callback` after `delay_ms`; returns the timer id.
    pub(super) fn add(&mut self, delay_ms: f64, callback: Global<Function>) -> u32 {
        self.next_id = self.next_id.wrapping_add(1);
        self.seq = self.seq.wrapping_add(1);
        let id = self.next_id;
        self.pending.push(Timer {
            id,
            delay_ms,
            seq: self.seq,
            callback,
        });
        id
    }

    /// Cancel a pending timer by id (no-op if already fired/unknown).
    pub(super) fn clear(&mut self, id: u32) {
        self.pending.retain(|timer| timer.id != id);
    }

    /// Remove and return the earliest-due timer's callback, if any.
    pub(super) fn take_next(&mut self) -> Option<Global<Function>> {
        let index = self
            .pending
            .iter()
            .enumerate()
            .min_by(|(_, lhs), (_, rhs)| {
                lhs.delay_ms
                    .partial_cmp(&rhs.delay_ms)
                    .unwrap_or(core::cmp::Ordering::Equal)
                    .then(lhs.seq.cmp(&rhs.seq))
            })
            .map(|(index, _)| index)?;
        Some(self.pending.remove(index).callback)
    }
}
