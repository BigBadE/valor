//! Memoization cache for text measurement.
//!
//! cosmic-text shaping is expensive and the layout engine re-measures the
//! same text under the same font attributes many times — once per restyle,
//! per finalize pass, and from many threads during parallel finalize. The
//! result of measuring a given `(text, font family, weight, style, size,
//! max_width)` tuple is fully deterministic, so we cache it.
//!
//! # Correctness
//!
//! The cache key captures *every* input that affects the measured value.
//! Therefore a change to any input (font, size, available width, …) yields
//! a *different* key and a fresh measurement. No explicit invalidation is
//! ever required — stale keys are simply never read again.
//!
//! # Concurrency
//!
//! Backed by a [`DashMap`], which is safe under concurrent reads and writes.
//! Crucially, callers should consult the cache *before* taking the global
//! `FontSystem` mutex, so that cache hits never serialize on that lock (see
//! `StylerAccess::measure_text`). On a miss the caller locks the font
//! system, measures, and inserts.
//!
//! # Growth
//!
//! A viewport resize varies `max_width`, which varies the key, so the cache
//! would grow without bound over a long session. We cap it: once the entry
//! count exceeds [`MAX_ENTRIES`] the whole map is cleared. This is a crude
//! but cheap bound — the next measurements simply repopulate it.

use dashmap::DashMap;
use rustc_hash::FxBuildHasher;
use std::sync::OnceLock;

/// Maximum number of cached entries before the cache is cleared wholesale.
///
/// Each entry is tiny (a key string plus four `f32`s), so 200k entries is a
/// few tens of MB at most. A clear-on-threshold keeps memory bounded across
/// long sessions with many viewport resizes without per-entry eviction
/// bookkeeping.
pub const MAX_ENTRIES: usize = 200_000;

/// Cache key: all inputs that affect a measurement.
///
/// `font_size` and `max_width` are stored as raw IEEE-754 bits so the key is
/// `Hash + Eq` (`f32` is neither). The three font properties are stored in
/// their exact textual (`ToCss`) form, which captures complex family/weight/
/// style values losslessly and matches exactly the values `build_attrs`
/// consumes. `max_width` is `Some(bits)` for a wrapped measurement and
/// `None` for an unwrapped one, so the two logical states never collide.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct MeasureKey {
    /// The text being measured.
    pub text: String,
    /// CSS `font-family` value in its exact textual (`ToCss`) form.
    pub family: String,
    /// CSS `font-weight` value in its exact textual (`ToCss`) form.
    pub weight: String,
    /// CSS `font-style` value in its exact textual (`ToCss`) form.
    pub style: String,
    /// Font size in pixels, as raw `f32` bits.
    pub font_size_bits: u32,
    /// Available width: `Some(bits)` for wrapped, `None` for unwrapped.
    pub max_width_bits: Option<u32>,
    /// CSS `line-height` override in px as raw `f32` bits, or `None` for the
    /// font-natural line height. Part of the key so a `line-height` change
    /// (or its absence) is never served a stale measurement.
    pub line_height_bits: Option<u32>,
    /// CSS `letter-spacing` in EM as raw `f32` bits (`0.0` = none). Affects the
    /// measured advance, so it's part of the key.
    pub letter_spacing_bits: u32,
}

/// Cached measurement result. Small and `Copy`, stored by value.
#[derive(Clone, Copy)]
pub struct CachedMetrics {
    /// Width in pixels.
    pub width: f32,
    /// Height in pixels.
    pub height: f32,
    /// Ascent above baseline in pixels.
    pub ascent: f32,
    /// Descent below baseline in pixels.
    pub descent: f32,
    /// Single line-box height in pixels (the used `line-height`).
    pub line_height: f32,
    /// x-height in pixels (for `vertical-align: middle`).
    pub x_height: f32,
}

/// The process-wide measurement cache, lazily initialized.
static CACHE: OnceLock<DashMap<MeasureKey, CachedMetrics, FxBuildHasher>> = OnceLock::new();

fn cache() -> &'static DashMap<MeasureKey, CachedMetrics, FxBuildHasher> {
    CACHE.get_or_init(|| DashMap::with_hasher(FxBuildHasher))
}

/// Look up a cached measurement, returning `Some` on a hit.
///
/// This is cheap and lock-free relative to the global `FontSystem` mutex —
/// call it *before* locking the font system.
#[must_use]
pub fn lookup(key: &MeasureKey) -> Option<CachedMetrics> {
    cache().get(key).map(|entry| *entry)
}

/// Clear the entire measurement cache.
///
/// Needed when a global input that the key does *not* capture changes — namely
/// registering a web font, which alters what a `(family, weight, style)` key
/// resolves to in the shared font database.
pub fn clear() {
    cache().clear();
}

/// Insert a freshly computed measurement.
///
/// Applies the [`MAX_ENTRIES`] growth cap by clearing the whole cache when it
/// grows too large (see module docs).
pub fn insert(key: MeasureKey, metrics: CachedMetrics) {
    let map = cache();
    if map.len() >= MAX_ENTRIES {
        map.clear();
    }
    map.insert(key, metrics);
}
