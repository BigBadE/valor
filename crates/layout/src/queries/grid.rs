//! CSS Grid layout formulas.

use rewrite_core::{Axis, Formula};

use super::size::size_query;

/// Compute grid container size formula.
pub fn grid_size(axis: Axis) -> &'static Formula {
    aggregate!(Sum, Children, size_query, axis)
}

/// Compute grid item offset formula.
///
/// A grid item's offset is the prefix sum of preceding siblings' sizes. Uses
/// the O(n)-per-container imperative batch instead of a per-item
/// `aggregate!(Sum, PrevSiblings, ...)` (which is O(n²) per container).
pub fn grid_offset(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => imperative!(super::offset::prefix_size_offset_h),
        Axis::Vertical => imperative!(super::offset::prefix_size_offset_v),
    }
}
