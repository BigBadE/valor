//! Timer registry backing `setTimeout` / `setInterval` / `clearTimeout`.
//!
//! Timers hold their JS callback as a `v8::Global<Function>`. Because this engine
//! is headless and single-threaded, the event loop drains timers in *logical*
//! order — earliest `delay` first, insertion order as the tiebreak — rather than
//! against a wall clock. That preserves relative ordering (and microtask-before-
//! macrotask semantics, enforced by the loop) without needing a real scheduler.
//!
//! Repeating (`setInterval`) timers keep a stable id across fires: the event loop
//! re-arms them via [`Timers::rearm`] after running, so `clearInterval(id)` works.
//! Note: under the logical-time loop a repeating timer can starve later one-shot
//! timers until it is cleared — acceptable for deterministic headless runs.

use std::collections::HashSet;
use v8::{Function, Global};

/// A timer the event loop should run now.
pub(crate) struct DueTimer {
    /// The callback to invoke.
    pub(crate) callback: Global<Function>,
    /// `Some((id, interval_ms))` for a repeating timer that must be re-armed.
    pub(crate) repeat: Option<(u32, f64)>,
}

/// A single scheduled timer.
struct Timer {
    id: u32,
    delay_ms: f64,
    seq: u64,
    /// `Some(interval)` if this is a repeating `setInterval` timer.
    interval: Option<f64>,
    callback: Global<Function>,
}

/// Pending timers, ordered on drain.
#[derive(Default)]
pub(super) struct Timers {
    pending: Vec<Timer>,
    next_id: u32,
    seq: u64,
    /// Ids cancelled while not in `pending` — specifically, a repeating timer
    /// cancelled by its own callback after the event loop took it out to fire.
    /// Consulted (and consumed) at re-arm time so such a `clearInterval` sticks.
    cancelled: HashSet<u32>,
}

impl Timers {
    /// Schedule `callback` after `delay_ms`. `interval` is `Some` for a repeating
    /// timer. Returns the new timer id.
    pub(super) fn add(
        &mut self,
        delay_ms: f64,
        interval: Option<f64>,
        callback: Global<Function>,
    ) -> u32 {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.push(id, delay_ms, interval, callback);
        id
    }

    /// Re-arm a repeating timer under its existing id (so `clearInterval` works),
    /// unless its callback cancelled it while it was out being fired.
    pub(super) fn rearm(&mut self, id: u32, interval_ms: f64, callback: Global<Function>) {
        if self.cancelled.remove(&id) {
            return;
        }
        self.push(id, interval_ms, Some(interval_ms), callback);
    }

    fn push(&mut self, id: u32, delay_ms: f64, interval: Option<f64>, callback: Global<Function>) {
        self.seq = self.seq.wrapping_add(1);
        self.pending.push(Timer {
            id,
            delay_ms,
            seq: self.seq,
            interval,
            callback,
        });
    }

    /// Cancel a timer by id (`clearTimeout` / `clearInterval`). If the id is not
    /// pending it may be a repeating timer the loop is currently firing, so record
    /// it to suppress the upcoming re-arm.
    pub(super) fn clear(&mut self, id: u32) {
        let before = self.pending.len();
        self.pending.retain(|timer| timer.id != id);
        if self.pending.len() == before {
            self.cancelled.insert(id);
        }
    }

    /// Remove and return the earliest-due timer, if any.
    pub(super) fn take_next(&mut self) -> Option<DueTimer> {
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
        let timer = self.pending.remove(index);
        Some(DueTimer {
            callback: timer.callback,
            repeat: timer.interval.map(|interval| (timer.id, interval)),
        })
    }
}
