//! Flexbox layout formulas (CSS Flexbox Level 1).
//!
//! Implements the flex layout algorithm for sizing flex containers and
//! positioning flex items. The algorithm follows CSS Flexible Box Layout
//! Module Level 1 (§9).
//!
//! # Architecture
//!
//! Flex container sizing and item offset queries use the formula system:
//! - Container size: sum of children's bases + gaps (main axis), max of cross sizes
//! - Item offset: sum of previous siblings' sizes + gaps + justify-content spacing
//! - Item size: flex-basis + distributed free space via grow/shrink
//!
//! # Supported features
//!
//! - flex-grow, flex-shrink, flex-basis
//! - flex-direction (row, column, row-reverse, column-reverse)
//! - flex-wrap (wrap, nowrap, wrap-reverse)
//! - justify-content (flex-start, flex-end, center, space-between, space-around, space-evenly)
//! - align-items, align-self (flex-start, flex-end, center, stretch)
//! - gap (row-gap, column-gap)

use lightningcss::properties::flex::{FlexDirection, FlexWrap};
use lightningcss::properties::{Property, PropertyId};
use lightningcss::values::length::LengthPercentageOrAuto;
use lightningcss::vendor_prefix::VendorPrefix;
use rewrite_core::{
    Axis, Formula, MultiRelationship, NodeId, QueryFn, SingleRelationship, StylerAccess, Subpixel,
};

use super::size::size_query;

/// Resolve callback type matching `ComputeFn` (see [`compute!`]).
type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;

// ============================================================================
// Static formulas for flex CSS properties
// ============================================================================

/// flex-basis formula (resolves length/percentage, None if auto).
static FLEX_BASIS: Formula = Formula::CssValue(PropertyId::FlexBasis(VendorPrefix::None));

// ============================================================================
// Internal formula macros
//
// These must be macros (not functions) because they are used inside other
// macros that create `static` items — statics cannot call non-const functions.
// Each invocation produces its own distinct `static Formula`.
// ============================================================================

/// Justify-content free space for horizontal row containers.
/// free = parent_content - sum(children's resolved sizes) - total_gaps
///
/// Fused into a single `Compute` (`JUSTIFY_FREE_H_ROW`) — see the fused-justify
/// section below. The former 7-entry declarative tree collapsed into one entry.
macro_rules! justify_free_h_row {
    () => {
        &JUSTIFY_FREE_H_ROW
    };
}

/// Justify-content free space for vertical column containers.
///
/// Fused into a single `Compute` (`JUSTIFY_FREE_V_COL`).
macro_rules! justify_free_v_col {
    () => {
        &JUSTIFY_FREE_V_COL
    };
}

// ============================================================================
// Fused justify-content free space
//
// `justify_free_h_row!` / `justify_free_v_col!` expand to a ~7-entry declarative
// tree (parent content size − sum of children main sizes − total gaps), and that
// tree is materialized PER ITEM at every non-start justify-content mode (FlexEnd,
// Center, Space*) and for auto-margin distribution — each sub-node green-checks
// its own cache entry. The value is identical for every item in a container
// (it reads only parent-level data), so fusing the whole arithmetic into a single
// `Compute` collapses those ~7 entries into 1 per use site, with the same value.
//
// These are `static` (not `compute!`) because the call sites embed them by `&`
// reference inside larger declarative trees, exactly like `ROW_AVAILABLE_MAIN`.
// ============================================================================

/// Sum of children's main margin-box sizes for a row container (resolved on the
/// parent). Matches `aggregate!(Sum, OrderedChildren, flex_item_main_query, H)`.
static JUSTIFY_CHILDREN_SUM_H: Formula =
    Formula::Aggregate(rewrite_core::Aggregation::Sum, &JUSTIFY_CHILDREN_SUM_H_LIST);
static JUSTIFY_CHILDREN_SUM_H_LIST: rewrite_core::FormulaList =
    rewrite_core::FormulaList::Related(MultiRelationship::OrderedChildren, {
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_main_query(sty, Axis::Horizontal)
        }
        q as QueryFn
    });

/// Sum of children's main margin-box sizes for a column container.
static JUSTIFY_CHILDREN_SUM_V: Formula =
    Formula::Aggregate(rewrite_core::Aggregation::Sum, &JUSTIFY_CHILDREN_SUM_V_LIST);
static JUSTIFY_CHILDREN_SUM_V_LIST: rewrite_core::FormulaList =
    rewrite_core::FormulaList::Related(MultiRelationship::OrderedChildren, {
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_main_query(sty, Axis::Vertical)
        }
        q as QueryFn
    });

/// Count of non-excluded ordered children (resolved on the parent).
/// Matches `aggregate!(Count, OrderedChildren, always_query)`.
static JUSTIFY_CHILDREN_COUNT: Formula = Formula::Aggregate(
    rewrite_core::Aggregation::Count,
    &JUSTIFY_CHILDREN_COUNT_LIST,
);
static JUSTIFY_CHILDREN_COUNT_LIST: rewrite_core::FormulaList =
    rewrite_core::FormulaList::Related(MultiRelationship::OrderedChildren, always_query as QueryFn);

/// Fused justify-content free space for horizontal row containers.
/// free = parent_content_width − sum(children main sizes) − column_gap*max(0, n−1)
///
/// Resolved in ITEM context: navigates to the parent and reads every sub-value
/// there, exactly mirroring the `related!(Parent, …)` / `related_val!(Parent, …)`
/// navigation in `justify_free_h_row!`.
static JUSTIFY_FREE_H_ROW: Formula = Formula::Compute(fused_justify_free_h_row);

fn fused_justify_free_h_row(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();

    let psize = size_query(p, Axis::Horizontal)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let pl = resolve(css_prop!(PaddingLeft), pid, p).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), pid, p).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let content = psize - pl - pr - bl - br;

    let children_sum = resolve(&JUSTIFY_CHILDREN_SUM_H, pid, p).unwrap_or(Subpixel::ZERO);

    let gap = resolve(css_prop!(ColumnGap), pid, p).unwrap_or(Subpixel::ZERO);
    let count = resolve(&JUSTIFY_CHILDREN_COUNT, pid, p).unwrap_or(Subpixel::ZERO);
    let gap_count = (count - Subpixel::raw(1)).max(Subpixel::ZERO);

    Some(content - children_sum - gap * gap_count)
}

/// Fused justify-content free space for vertical column containers.
/// free = parent_content_height − sum(children main sizes) − row_gap*max(0, n−1)
static JUSTIFY_FREE_V_COL: Formula = Formula::Compute(fused_justify_free_v_col);

fn fused_justify_free_v_col(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();

    let psize = size_query(p, Axis::Vertical)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let pt = resolve(css_prop!(PaddingTop), pid, p).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), pid, p).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let content = psize - pt - pb - bt - bb;

    let children_sum = resolve(&JUSTIFY_CHILDREN_SUM_V, pid, p).unwrap_or(Subpixel::ZERO);

    let gap = resolve(css_prop!(RowGap), pid, p).unwrap_or(Subpixel::ZERO);
    let count = resolve(&JUSTIFY_CHILDREN_COUNT, pid, p).unwrap_or(Subpixel::ZERO);
    let gap_count = (count - Subpixel::raw(1)).max(Subpixel::ZERO);

    Some(content - children_sum - gap * gap_count)
}

/// Fused parent content-box width (resolved in ITEM context, navigating to the
/// parent): parent_width − PaddingLeft − PaddingRight − BorderLeft − BorderRight.
/// Replaces the 5-entry `sub!(related!(Parent, …), related_val!(Parent, …)…)`
/// tree used in the row-reverse offset builders.
static PARENT_CONTENT_MAIN_H: Formula = Formula::Compute(fused_parent_content_main_h);

fn fused_parent_content_main_h(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    let psize = size_query(p, Axis::Horizontal)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let pl = resolve(css_prop!(PaddingLeft), pid, p).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), pid, p).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), pid, p).unwrap_or(Subpixel::ZERO);
    Some(psize - pl - pr - bl - br)
}

/// Fused parent content-box height (resolved in item context).
static PARENT_CONTENT_MAIN_V: Formula = Formula::Compute(fused_parent_content_main_v);

fn fused_parent_content_main_v(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    let psize = size_query(p, Axis::Vertical)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let pt = resolve(css_prop!(PaddingTop), pid, p).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), pid, p).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), pid, p).unwrap_or(Subpixel::ZERO);
    Some(psize - pt - pb - bt - bb)
}

// ============================================================================
// Public API — called from DisplayType::size() and DisplayType::offset()
// ============================================================================

/// Size formula for a flex container (when no explicit CSS size is set).
///
/// Main axis: sum of all flex items' hypothetical main sizes + gaps.
/// Cross axis: max of all flex items' cross sizes (nowrap) or sum of
/// per-line max cross sizes (wrap).
pub fn flex_size(
    flex_direction: FlexDirection,
    axis: Axis,
    styler: &dyn StylerAccess,
) -> &'static Formula {
    let wrap = flex_wrap_of(styler);

    if is_main_axis(axis, flex_direction) {
        flex_container_main_size(flex_direction, axis)
    } else if is_wrapping(wrap) {
        // Wrap: cross size = sum of per-line max cross sizes + cross gaps.
        flex_container_cross_size_wrap(flex_direction, axis)
    } else {
        // Nowrap: cross size = max of all children's CONTENT-based cross
        // margin-boxes. Must be content-based (not `flex_item_cross_margin_box`,
        // which applies stretch = parent's cross size) or the container's auto
        // cross size would depend on itself and collapse to 0.
        aggregate!(
            Max,
            OrderedChildren,
            flex_item_cross_content_margin_box_query,
            axis
        )
    }
}

/// Min-content size formula for a flex container (CSS Sizing §4 + Flexbox §9.9).
///
/// Main axis:
///   - nowrap: sum of items' min-content contributions (single line).
///   - wrap: max of items' min-content contributions (each on its own line).
/// Cross axis: same as auto cross size.
pub fn flex_min_content_size(
    flex_direction: FlexDirection,
    axis: Axis,
    styler: &dyn StylerAccess,
) -> &'static Formula {
    let wrap = flex_wrap_of(styler);
    if is_main_axis(axis, flex_direction) {
        if is_wrapping(wrap) {
            // Wrap: each item can go on its own line → largest item's
            // min-content contribution.
            aggregate!(Max, OrderedChildren, flex_item_min_content_main_query, axis)
        } else {
            // Nowrap: all items on one line → sum of items' MIN-content
            // contributions (+ gaps). Using base/max-content sizes here (the old
            // behavior) made a nowrap container report min-content == max-content,
            // so as a flex item it could never shrink below its content width —
            // e.g. a nav of menu buttons would overflow its bar instead of
            // shrinking to fit.
            flex_container_min_content_main(flex_direction, axis)
        }
    } else if is_wrapping(wrap) {
        flex_container_cross_size_wrap(flex_direction, axis)
    } else {
        // Use min-content cross margin-box to avoid circular dependencies
        // when computing automatic minimum sizes of nested flex containers.
        aggregate!(
            Max,
            OrderedChildren,
            flex_item_min_content_cross_margin_box_query,
            axis
        )
    }
}

/// Whether the item has a definite main size — a `flex-basis` or width/height
/// resolved to an absolute LENGTH. Such an item does NOT shrink below that size
/// for intrinsic sizing, so its min-content contribution is that size.
///
/// Percentages (and `calc()` involving them) are NOT definite here: a
/// percentage resolves against the container's main size, which is itself being
/// sized from content, so for intrinsic sizing it is treated as `auto` and the
/// item contributes its content min-content (CSS Sizing §4.1). Counting a
/// `width: 100%` child as definite resolves it circularly to 0 and collapses the
/// flex item.
fn has_definite_main_size(styler: &dyn StylerAccess, axis: Axis) -> bool {
    use lightningcss::properties::Property;
    use lightningcss::properties::size::Size;
    use lightningcss::values::length::LengthPercentage;
    if has_definite_flex_basis(styler) {
        return true;
    }
    let prop = match axis {
        Axis::Horizontal => PropertyId::Width,
        Axis::Vertical => PropertyId::Height,
    };
    matches!(
        styler.get_css_property(&prop),
        Some(
            Property::Width(
                Size::LengthPercentage(LengthPercentage::Dimension(_))
                    | Size::FitContentFunction(_)
            ) | Property::Height(
                Size::LengthPercentage(LengthPercentage::Dimension(_))
                    | Size::FitContentFunction(_)
            )
        )
    )
}

/// Whether `flex-basis` is an absolute length (not `auto`, a percentage, or a
/// `calc()`) — see [`has_definite_main_size`] for why percentages don't count.
fn has_definite_flex_basis(styler: &dyn StylerAccess) -> bool {
    use lightningcss::values::length::LengthPercentageOrAuto;
    use lightningcss::values::percentage::DimensionPercentage;
    matches!(
        styler.get_css_property(&PropertyId::FlexBasis(VendorPrefix::None)),
        Some(lightningcss::properties::Property::FlexBasis(
            LengthPercentageOrAuto::LengthPercentage(DimensionPercentage::Dimension(_)),
            _
        ))
    )
}

/// Per-item min-content contribution for the main axis.
/// A definite main size contributes that size (the item won't shrink below it);
/// otherwise the item's content min-content plus its padding and border.
fn flex_item_min_content_main_query(
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    if has_definite_main_size(styler, axis) {
        return flex_item_basis_query(styler, axis);
    }
    Some(match axis {
        Axis::Horizontal => add!(
            min_content_width!(),
            css_prop!(PaddingLeft),
            css_prop!(PaddingRight),
            css_prop!(BorderLeftWidth),
            css_prop!(BorderRightWidth),
        ),
        Axis::Vertical => add!(
            min_content_height!(),
            css_prop!(PaddingTop),
            css_prop!(PaddingBottom),
            css_prop!(BorderTopWidth),
            css_prop!(BorderBottomWidth),
        ),
    })
}

/// Offset formula for a flex item within its container.
pub fn flex_offset(parent_direction: FlexDirection, axis: Axis) -> &'static Formula {
    // Dispatch through a query so we can read flex-wrap at runtime.
    if is_main_axis(axis, parent_direction) {
        flex_main_offset(parent_direction, axis)
    } else {
        // Cross offset: dispatched through query to handle wrap.
        flex_cross_offset(parent_direction, axis)
    }
}

/// Size formula for a flex item (called from size_query when parent is flex).
///
/// Main axis: flex-basis + distributed free space via grow/shrink.
/// Cross axis: the item's natural size (content or explicit CSS), or stretch.
pub fn flex_item_size(parent_direction: FlexDirection, axis: Axis) -> &'static Formula {
    if is_main_axis(axis, parent_direction) {
        // Main axis: dispatched through query to handle wrap at runtime.
        related!(Self_, flex_item_main_dispatch_query, axis)
    } else {
        // Cross axis: defer to query function which handles stretch/explicit/content.
        related!(Self_, flex_item_cross_query, axis)
    }
}

/// Query that dispatches to the imperative §9.7 resolver for main-axis sizing.
fn flex_item_main_dispatch_query(
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    let wrap = parent_flex_wrap(styler);
    let parent = styler.related(SingleRelationship::Parent);
    let parent_display = super::DisplayType::of_element(parent.as_ref());
    let direction = match parent_display {
        Some(super::DisplayType::Flex(dir, _)) => dir,
        _ => return None,
    };

    // This dispatch only yields a main-axis imperative while `axis` actually
    // is the main axis for the *current* direction. The formula is selected
    // for a fixed axis, but the direction is read at resolution time and may
    // have changed since (e.g. `flex-direction: row` → `column` during load):
    // the entry is now de-selected, so there is no main-axis value for it.
    if !is_main_axis(axis, direction) {
        return None;
    }

    Some(flex_item_main_imperative(
        direction,
        axis,
        is_wrapping(wrap),
    ))
}

/// Returns the imperative formula for flex item main-axis sizing.
///
/// Dispatches to one of 4 static imperative formulas based on
/// direction (row/column) and wrap (nowrap/wrap).
fn flex_item_main_imperative(
    direction: FlexDirection,
    axis: Axis,
    wrapping: bool,
) -> &'static Formula {
    match (direction, axis, wrapping) {
        (FlexDirection::Row | FlexDirection::RowReverse, Axis::Horizontal, false) => {
            imperative!(flex_resolve_main_row)
        }
        (FlexDirection::Row | FlexDirection::RowReverse, Axis::Horizontal, true) => {
            imperative!(flex_resolve_main_row_wrap)
        }
        (FlexDirection::Column | FlexDirection::ColumnReverse, Axis::Vertical, false) => {
            imperative!(flex_resolve_main_col)
        }
        (FlexDirection::Column | FlexDirection::ColumnReverse, Axis::Vertical, true) => {
            imperative!(flex_resolve_main_col_wrap)
        }
        _ => unreachable!("flex_item_main_imperative called on cross axis"),
    }
}

// ============================================================================
// Axis helpers
// ============================================================================

fn is_main_axis(axis: Axis, direction: FlexDirection) -> bool {
    match direction {
        FlexDirection::Row | FlexDirection::RowReverse => axis == Axis::Horizontal,
        FlexDirection::Column | FlexDirection::ColumnReverse => axis == Axis::Vertical,
    }
}

fn is_reversed(direction: FlexDirection) -> bool {
    matches!(
        direction,
        FlexDirection::RowReverse | FlexDirection::ColumnReverse
    )
}

/// Read the flex-wrap value from the container's CSS.
fn flex_wrap_of(styler: &dyn StylerAccess) -> FlexWrap {
    match styler.get_css_property(&PropertyId::FlexWrap(VendorPrefix::None)) {
        Some(lightningcss::properties::Property::FlexWrap(wrap, _)) => wrap,
        _ => FlexWrap::NoWrap,
    }
}

/// Read the flex-wrap value from an item's parent container.
fn parent_flex_wrap(styler: &dyn StylerAccess) -> FlexWrap {
    let parent = styler.related(SingleRelationship::Parent);
    flex_wrap_of(parent.as_ref())
}

/// Whether wrapping is enabled (wrap or wrap-reverse).
fn is_wrapping(wrap: FlexWrap) -> bool {
    matches!(wrap, FlexWrap::Wrap | FlexWrap::WrapReverse)
}

// ============================================================================
// Line-breaking parameters for flex-wrap
//
// These statics define the available main-axis space and gap formulas
// used by LineAggregate and LineItemAggregate for flex-wrap line breaking.
// ============================================================================

/// Available main-axis content width for row containers (for line breaking).
/// = self.width - padding - border
/// Fused into one `Compute` (was a 4-deep `BinOp` chain ≈ 4 entries/container).
static ROW_AVAILABLE_MAIN: Formula = Formula::Compute(fused_row_available_main);

fn fused_row_available_main(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Horizontal)
        .and_then(|formula| resolve(formula, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let pl = resolve(css_prop!(PaddingLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), node, styler).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size - pl - pr - bl - br)
}

/// Available main-axis content height for column containers (for line breaking).
/// Fused into one `Compute` (see [`ROW_AVAILABLE_MAIN`]).
static COL_AVAILABLE_MAIN: Formula = Formula::Compute(fused_col_available_main);

fn fused_col_available_main(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Vertical)
        .and_then(|formula| resolve(formula, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size - pt - pb - bt - bb)
}

/// Column gap formula (for row containers' line-breaking gap parameter).
static COLUMN_GAP: Formula = Formula::CssValueOrDefault(PropertyId::ColumnGap, Subpixel::ZERO);

/// Row gap formula (for column containers' line-breaking gap parameter).
static ROW_GAP: Formula = Formula::CssValueOrDefault(PropertyId::RowGap, Subpixel::ZERO);

// Line-breaking parameter accessors for row/column directions.
//
// These are expression-macros because their results are used inside other
// macros that create `static` items. Using `let` bindings to destructure
// is not possible because `let` bindings are never const in Rust.

/// Available main-axis space for line breaking.
macro_rules! lbp_available_main {
    (Row) => {
        &ROW_AVAILABLE_MAIN
    };
    (Column) => {
        &COL_AVAILABLE_MAIN
    };
}

/// Gap between items along the main axis (for line breaking).
macro_rules! lbp_main_gap {
    (Row) => {
        &COLUMN_GAP
    }; // row main-axis gap = column-gap
    (Column) => {
        &ROW_GAP
    }; // column main-axis gap = row-gap
}

/// Gap between lines along the cross axis.
macro_rules! lbp_cross_gap {
    (Row) => {
        &ROW_GAP
    }; // row cross-axis gap = row-gap
    (Column) => {
        &COLUMN_GAP
    }; // column cross-axis gap = column-gap
}

/// Query function returning each item's main-axis size (for line breaking).
///
/// Uses `flex_item_basis_query_for_lines` instead of `flex_item_basis_query`
/// so that whitespace text nodes return `Some(ZERO)` rather than `None`.
/// Returning `None` from the line-breaking query would force a line break
/// (that behaviour is for block children in inline formatting contexts).
macro_rules! lbp_item_main_size {
    (Row) => {{
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_basis_query_for_lines(sty, Axis::Horizontal)
        }
        q as QueryFn
    }};
    (Column) => {{
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_basis_query_for_lines(sty, Axis::Vertical)
        }
        q as QueryFn
    }};
}

/// Query function returning each item's cross-axis margin-box size.
/// Uses margin-box so container cross size includes child margins.
macro_rules! lbp_cross_query {
    (Row) => {{
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_cross_margin_box_query(sty, Axis::Vertical)
        }
        q as QueryFn
    }};
    (Column) => {{
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_cross_margin_box_query(sty, Axis::Horizontal)
        }
        q as QueryFn
    }};
}

/// The cross size of an item's flex line: the max content cross margin-box over
/// the items sharing that line. A stretched item in a wrap container fills this
/// (minus its own cross margins). Uses the content-based cross query (no
/// stretch) to avoid the stretch self-cycle. Row form (cross = vertical).
macro_rules! line_cross_max_row {
    () => {
        line_item_aggregate!(
            agg: Max,
            rel: OrderedChildren,
            query: {
                fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                    flex_item_cross_content_margin_box_query(sty, Axis::Vertical)
                }
                q as QueryFn
            },
            item_main_size: lbp_item_main_size!(Row),
            available_main: lbp_available_main!(Row),
            gap: lbp_main_gap!(Row),
        )
    };
}

/// Column form of [`line_cross_max_row`] (cross = horizontal).
macro_rules! line_cross_max_col {
    () => {
        line_item_aggregate!(
            agg: Max,
            rel: OrderedChildren,
            query: {
                fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                    flex_item_cross_content_margin_box_query(sty, Axis::Horizontal)
                }
                q as QueryFn
            },
            item_main_size: lbp_item_main_size!(Column),
            available_main: lbp_available_main!(Column),
            gap: lbp_main_gap!(Column),
        )
    };
}

/// Query function returning each item's baseline offset (for baseline alignment).
macro_rules! lbp_baseline_query {
    (Row) => {{
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_baseline_query(sty, Axis::Vertical)
        }
        q as QueryFn
    }};
    (Column) => {{
        fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
            flex_item_baseline_query(sty, Axis::Horizontal)
        }
        q as QueryFn
    }};
}

// ============================================================================
// Reading flex CSS properties (for query-time dispatch)
// ============================================================================

/// Check if the item has an explicit `flex-basis` (not `auto`).
fn has_explicit_flex_basis(styler: &dyn StylerAccess) -> bool {
    use lightningcss::values::length::LengthPercentageOrAuto;
    match styler.get_css_property(&PropertyId::FlexBasis(VendorPrefix::None)) {
        Some(lightningcss::properties::Property::FlexBasis(basis, _)) => {
            !matches!(basis, LengthPercentageOrAuto::Auto)
        }
        _ => false,
    }
}

// ============================================================================
// Auto margin helpers
// ============================================================================

/// Check if a margin property is `auto`.
fn is_margin_auto(styler: &dyn StylerAccess, prop_id: &PropertyId<'static>) -> bool {
    match styler.get_css_property(prop_id) {
        Some(lightningcss::properties::Property::MarginLeft(LengthPercentageOrAuto::Auto))
        | Some(lightningcss::properties::Property::MarginRight(LengthPercentageOrAuto::Auto))
        | Some(lightningcss::properties::Property::MarginTop(LengthPercentageOrAuto::Auto))
        | Some(lightningcss::properties::Property::MarginBottom(LengthPercentageOrAuto::Auto)) => {
            true
        }
        _ => false,
    }
}

// ============================================================================
// Main-axis auto margin queries
// ============================================================================

/// Query: returns the number of auto margins on the main axis for this item.
/// Used in aggregate(Sum, OrderedChildren, ...) to get total auto margin count.
///
/// Row direction: checks margin-left and margin-right.
fn flex_auto_margin_count_row_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    let ml = is_margin_auto(styler, &PropertyId::MarginLeft);
    let mr = is_margin_auto(styler, &PropertyId::MarginRight);
    match (ml, mr) {
        (true, true) => Some(constant!(Subpixel::raw(2))),
        (true, false) | (false, true) => Some(constant!(Subpixel::raw(1))),
        (false, false) => Some(constant!(Subpixel::ZERO)),
    }
}

/// Column direction: checks margin-top and margin-bottom.
fn flex_auto_margin_count_col_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    let mt = is_margin_auto(styler, &PropertyId::MarginTop);
    let mb = is_margin_auto(styler, &PropertyId::MarginBottom);
    match (mt, mb) {
        (true, true) => Some(constant!(Subpixel::raw(2))),
        (true, false) | (false, true) => Some(constant!(Subpixel::raw(1))),
        (false, false) => Some(constant!(Subpixel::ZERO)),
    }
}

/// Query: returns the total auto margin space consumed by this item on the main axis.
/// = auto_count * (max(0, free_space) / max(1, total_auto_count))
///
/// Row direction (horizontal main axis).
fn flex_item_auto_margin_row_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    let ml = is_margin_auto(styler, &PropertyId::MarginLeft);
    let mr = is_margin_auto(styler, &PropertyId::MarginRight);

    macro_rules! per_auto_row {
        () => {
            div!(
                max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                max!(
                    related_val!(
                        Parent,
                        aggregate!(Sum, OrderedChildren, flex_auto_margin_count_row_query)
                    ),
                    constant!(Subpixel::raw(1))
                )
            )
        };
    }

    match (ml, mr) {
        (true, true) => Some(mul!(constant!(Subpixel::raw(2)), per_auto_row!())),
        (true, false) | (false, true) => Some(per_auto_row!()),
        (false, false) => Some(constant!(Subpixel::ZERO)),
    }
}

/// Column direction (vertical main axis).
fn flex_item_auto_margin_col_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    let mt = is_margin_auto(styler, &PropertyId::MarginTop);
    let mb = is_margin_auto(styler, &PropertyId::MarginBottom);

    macro_rules! per_auto_col {
        () => {
            div!(
                max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                max!(
                    related_val!(
                        Parent,
                        aggregate!(Sum, OrderedChildren, flex_auto_margin_count_col_query)
                    ),
                    constant!(Subpixel::raw(1))
                )
            )
        };
    }

    match (mt, mb) {
        (true, true) => Some(mul!(constant!(Subpixel::raw(2)), per_auto_col!())),
        (true, false) | (false, true) => Some(per_auto_col!()),
        (false, false) => Some(constant!(Subpixel::ZERO)),
    }
}

// ============================================================================
// Public flex auto margin value queries (used by property.rs)
// ============================================================================

/// Compute the used auto margin value for a flex item on the given side.
///
/// Returns `None` if the element is not a flex item or the margin is not auto.
/// Returns `Some(formula)` that computes the used auto margin px value.
pub fn flex_auto_margin_value(
    styler: &dyn StylerAccess,
    prop_id: &PropertyId<'static>,
) -> Option<&'static Formula> {
    // Check parent is flex
    let parent = styler.related(SingleRelationship::Parent);
    let parent_display = super::DisplayType::of_element(parent.as_ref())?;
    let direction = match parent_display {
        super::DisplayType::Flex(dir, _) => dir,
        _ => return None,
    };

    // Check the specific margin property is auto
    if !is_margin_auto(styler, prop_id) {
        return None;
    }

    // Determine if this is a main-axis or cross-axis margin
    let is_main_axis = match (prop_id, direction) {
        (
            PropertyId::MarginLeft | PropertyId::MarginRight,
            FlexDirection::Row | FlexDirection::RowReverse,
        ) => true,
        (
            PropertyId::MarginTop | PropertyId::MarginBottom,
            FlexDirection::Column | FlexDirection::ColumnReverse,
        ) => true,
        _ => false,
    };

    if is_main_axis {
        // Main-axis auto margin: free_space / total_auto_count
        let per_auto = match direction {
            FlexDirection::Row | FlexDirection::RowReverse => {
                div!(
                    max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                    max!(
                        related_val!(
                            Parent,
                            aggregate!(Sum, OrderedChildren, flex_auto_margin_count_row_query)
                        ),
                        constant!(Subpixel::raw(1))
                    )
                )
            }
            FlexDirection::Column | FlexDirection::ColumnReverse => {
                div!(
                    max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                    max!(
                        related_val!(
                            Parent,
                            aggregate!(Sum, OrderedChildren, flex_auto_margin_count_col_query)
                        ),
                        constant!(Subpixel::raw(1))
                    )
                )
            }
        };
        Some(per_auto)
    } else {
        // Cross-axis auto margin: (cross_content - item_cross) / auto_count
        // Must expand fully into match arms to avoid runtime values in static formulas.

        // Cross free space macros for each axis
        macro_rules! cross_free_v {
            () => {
                sub!(
                    sub!(
                        related!(Parent, size_query, Axis::Vertical),
                        related_val!(Parent, css_prop!(PaddingTop)),
                        related_val!(Parent, css_prop!(PaddingBottom)),
                        related_val!(Parent, css_prop!(BorderTopWidth)),
                        related_val!(Parent, css_prop!(BorderBottomWidth))
                    ),
                    related!(Self_, flex_item_cross_query, Axis::Vertical)
                )
            };
        }
        macro_rules! cross_free_h {
            () => {
                sub!(
                    sub!(
                        related!(Parent, size_query, Axis::Horizontal),
                        related_val!(Parent, css_prop!(PaddingLeft)),
                        related_val!(Parent, css_prop!(PaddingRight)),
                        related_val!(Parent, css_prop!(BorderLeftWidth)),
                        related_val!(Parent, css_prop!(BorderRightWidth))
                    ),
                    related!(Self_, flex_item_cross_query, Axis::Horizontal)
                )
            };
        }

        let is_start = matches!(prop_id, PropertyId::MarginTop | PropertyId::MarginLeft);
        let both_auto = match direction {
            FlexDirection::Row | FlexDirection::RowReverse => {
                // Cross is vertical
                is_margin_auto(styler, &PropertyId::MarginTop)
                    && is_margin_auto(styler, &PropertyId::MarginBottom)
            }
            FlexDirection::Column | FlexDirection::ColumnReverse => {
                // Cross is horizontal
                is_margin_auto(styler, &PropertyId::MarginLeft)
                    && is_margin_auto(styler, &PropertyId::MarginRight)
            }
        };

        match (both_auto, direction) {
            // Both auto: each gets half the cross free space
            (true, FlexDirection::Row | FlexDirection::RowReverse) => Some(max!(
                div!(cross_free_v!(), constant!(Subpixel::raw(2))),
                constant!(Subpixel::ZERO)
            )),
            (true, FlexDirection::Column | FlexDirection::ColumnReverse) => Some(max!(
                div!(cross_free_h!(), constant!(Subpixel::raw(2))),
                constant!(Subpixel::ZERO)
            )),
            // Single auto: gets all the cross free space
            (false, FlexDirection::Row | FlexDirection::RowReverse) => {
                if is_start {
                    // start-only auto: push to end → all free space
                    Some(max!(cross_free_v!(), constant!(Subpixel::ZERO)))
                } else {
                    // end-only auto: stays at start → all free space
                    Some(max!(cross_free_v!(), constant!(Subpixel::ZERO)))
                }
            }
            (false, FlexDirection::Column | FlexDirection::ColumnReverse) => {
                if is_start {
                    Some(max!(cross_free_h!(), constant!(Subpixel::ZERO)))
                } else {
                    Some(max!(cross_free_h!(), constant!(Subpixel::ZERO)))
                }
            }
        }
    }
}

// ============================================================================
// Alignment helpers
// ============================================================================

/// Simplified cross-alignment enum for formula dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrossAlign {
    FlexStart,
    FlexEnd,
    Center,
    Stretch,
    Baseline,
}

/// Simplified justify-content enum for formula dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JustifyMode {
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Stretch,
}

/// Simplified align-content enum for formula dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlignContentMode {
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Stretch,
}

fn self_position_to_cross(pos: lightningcss::properties::align::SelfPosition) -> CrossAlign {
    use lightningcss::properties::align::SelfPosition;
    match pos {
        SelfPosition::Center => CrossAlign::Center,
        SelfPosition::End | SelfPosition::FlexEnd | SelfPosition::SelfEnd => CrossAlign::FlexEnd,
        SelfPosition::Start | SelfPosition::FlexStart | SelfPosition::SelfStart => {
            CrossAlign::FlexStart
        }
    }
}

/// Determine the effective cross-axis alignment for a flex item.
/// Checks align-self first; if auto/absent, falls back to parent's align-items.
fn effective_cross_alignment(styler: &dyn StylerAccess) -> CrossAlign {
    use lightningcss::properties::Property;
    use lightningcss::properties::align::*;

    if let Some(Property::AlignSelf(align_self, _)) =
        styler.get_css_property(&PropertyId::AlignSelf(VendorPrefix::None))
    {
        match align_self {
            AlignSelf::Auto | AlignSelf::Normal => {}
            AlignSelf::Stretch => return CrossAlign::Stretch,
            AlignSelf::BaselinePosition(_) => return CrossAlign::Baseline,
            AlignSelf::SelfPosition { value, .. } => return self_position_to_cross(value),
        }
    }

    let parent = styler.related(SingleRelationship::Parent);
    if let Some(Property::AlignItems(align_items, _)) =
        parent.get_css_property(&PropertyId::AlignItems(VendorPrefix::None))
    {
        match align_items {
            AlignItems::Normal | AlignItems::Stretch => return CrossAlign::Stretch,
            AlignItems::BaselinePosition(_) => return CrossAlign::Baseline,
            AlignItems::SelfPosition { value, .. } => return self_position_to_cross(value),
        }
    }

    CrossAlign::Stretch
}

/// Determine the justify-content mode from the parent's CSS.
fn justify_content_of(styler: &dyn StylerAccess) -> JustifyMode {
    use lightningcss::properties::Property;
    use lightningcss::properties::align::*;

    let parent = styler.related(SingleRelationship::Parent);
    if let Some(Property::JustifyContent(jc, _)) =
        parent.get_css_property(&PropertyId::JustifyContent(VendorPrefix::None))
    {
        match jc {
            JustifyContent::Normal => JustifyMode::FlexStart,
            JustifyContent::ContentDistribution(dist) => match dist {
                ContentDistribution::SpaceBetween => JustifyMode::SpaceBetween,
                ContentDistribution::SpaceAround => JustifyMode::SpaceAround,
                ContentDistribution::SpaceEvenly => JustifyMode::SpaceEvenly,
                ContentDistribution::Stretch => JustifyMode::Stretch,
            },
            JustifyContent::ContentPosition { value, .. } => match value {
                ContentPosition::Center => JustifyMode::Center,
                ContentPosition::End | ContentPosition::FlexEnd => JustifyMode::FlexEnd,
                ContentPosition::Start | ContentPosition::FlexStart => JustifyMode::FlexStart,
            },
            JustifyContent::Left { .. } => JustifyMode::FlexStart,
            JustifyContent::Right { .. } => JustifyMode::FlexEnd,
        }
    } else {
        JustifyMode::FlexStart
    }
}

/// Determine the effective align-content mode for a flex container.
/// Reads align-content from the parent container.
fn align_content_of_parent(styler: &dyn StylerAccess) -> AlignContentMode {
    use lightningcss::properties::Property;
    use lightningcss::properties::align::*;

    let parent = styler.related(SingleRelationship::Parent);
    if let Some(Property::AlignContent(ac, _)) =
        parent.get_css_property(&PropertyId::AlignContent(VendorPrefix::None))
    {
        match ac {
            AlignContent::Normal => AlignContentMode::Stretch,
            AlignContent::ContentDistribution(dist) => match dist {
                ContentDistribution::SpaceBetween => AlignContentMode::SpaceBetween,
                ContentDistribution::SpaceAround => AlignContentMode::SpaceAround,
                ContentDistribution::SpaceEvenly => AlignContentMode::SpaceEvenly,
                ContentDistribution::Stretch => AlignContentMode::Stretch,
            },
            AlignContent::ContentPosition { value, .. } => match value {
                ContentPosition::Center => AlignContentMode::Center,
                ContentPosition::End | ContentPosition::FlexEnd => AlignContentMode::FlexEnd,
                ContentPosition::Start | ContentPosition::FlexStart => AlignContentMode::FlexStart,
            },
            AlignContent::BaselinePosition(_) => AlignContentMode::FlexStart,
        }
    } else {
        // Default align-content is normal, which behaves as stretch for flex.
        AlignContentMode::Stretch
    }
}

// ============================================================================
// Query functions (used in Aggregate formulas)
// ============================================================================

/// CSS Flexbox §4: certain children of a flex container should be excluded
/// from flex item aggregation:
/// - Whitespace-only text runs (§4, collapsed anonymous items)
/// - Absolutely/fixed positioned children (§4.1, out-of-flow)
fn is_flex_excluded(styler: &dyn StylerAccess) -> bool {
    // Whitespace-only text nodes
    if styler.is_intrinsic() && styler.text_content().is_none() {
        return true;
    }
    // Absolutely or fixed positioned children are out-of-flow per §4.1
    matches!(
        styler.get_css_property(&PropertyId::Position),
        Some(lightningcss::properties::Property::Position(
            lightningcss::properties::position::Position::Absolute
                | lightningcss::properties::position::Position::Fixed
        ))
    )
}

/// Query: always returns Some (used for Count aggregation to count children).
/// Excludes whitespace-only text nodes per CSS Flexbox §4.
fn always_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    Some(constant!(Subpixel::ZERO))
}

/// Query: returns the flex-basis of an item for aggregation.
fn flex_item_basis_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    if has_explicit_flex_basis(styler) {
        return Some(&FLEX_BASIS);
    }

    // CSS Flexbox §9.2.3(B): an item with an aspect-ratio and a DEFINITE cross
    // size but an auto main size has a flex base size transferred through the
    // ratio (main = cross × ratio). An inline `<svg>` icon sized by CSS `height`
    // in a row flex (so `width:auto`) gets its width this way instead of
    // collapsing to 0. Gated on auto main + ratio + definite cross so no other
    // flex item is affected.
    if let Some(formula) = flex_aspect_ratio_main(styler, axis) {
        return Some(formula);
    }

    let size_prop = match axis {
        Axis::Horizontal => PropertyId::Width,
        Axis::Vertical => PropertyId::Height,
    };
    if let Some(prop) = styler.get_css_property(&size_prop) {
        // A keyword main size (`fit-content`/`min-content`/`max-content`) is not
        // a length, so `css_val!` yields 0 and the item collapses. Route it
        // through the keyword-size machinery so the flex base size is the item's
        // content size (e.g. a `width:fit-content` flex item — Stripe's `hds-*`
        // nav links/buttons — sizes to its label/icon instead of vanishing).
        if let Some(f) = super::size::keyword_size_formula(prop, styler, axis) {
            return Some(f);
        }
        return Some(match axis {
            Axis::Horizontal => css_val!(Width),
            Axis::Vertical => css_val!(Height),
        });
    }

    content_based_size(styler, axis)
}

/// If the item has an aspect-ratio, an auto (or absent) MAIN size, and a definite
/// cross size, return a formula transferring the cross size through the ratio to
/// the main size (CSS Flexbox §9.2.3 / CSS Sizing §4). `axis` is the MAIN axis.
fn flex_aspect_ratio_main(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    use lightningcss::properties::size::Size;
    let (main_id, cross_id) = match axis {
        Axis::Horizontal => (PropertyId::Width, PropertyId::Height),
        Axis::Vertical => (PropertyId::Height, PropertyId::Width),
    };
    // A definite explicit main size wins via the normal path — only act on auto.
    if let Some(p) = styler.get_css_property(&main_id) {
        if !super::size::is_auto_size(&p) {
            return None;
        }
    }
    let has_ratio = matches!(
        styler.get_css_property(&PropertyId::AspectRatio),
        Some(Property::AspectRatio(ar)) if ar.ratio.is_some()
    );
    let cross_definite = matches!(
        styler.get_css_property(&cross_id),
        Some(
            Property::Width(Size::LengthPercentage(_))
                | Property::Height(Size::LengthPercentage(_))
        )
    );
    if has_ratio && cross_definite {
        Some(match axis {
            Axis::Horizontal => compute!(flex_aspect_main_h),
            Axis::Vertical => compute!(flex_aspect_main_v),
        })
    } else {
        None
    }
}

/// Row-main transferred size: `width = height × ratio.w / ratio.h`.
fn flex_aspect_main_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let ratio = match styler.get_css_property(&PropertyId::AspectRatio) {
        Some(Property::AspectRatio(ar)) => ar.ratio?,
        _ => return None,
    };
    if ratio.0 <= 0.0 || ratio.1 <= 0.0 {
        return None;
    }
    let h = resolve(css_val!(Height), node, styler)?;
    Some(Subpixel::from_f32(h.to_f32() * ratio.0 / ratio.1))
}

/// Column-main transferred size: `height = width × ratio.h / ratio.w`.
fn flex_aspect_main_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let ratio = match styler.get_css_property(&PropertyId::AspectRatio) {
        Some(Property::AspectRatio(ar)) => ar.ratio?,
        _ => return None,
    };
    if ratio.0 <= 0.0 || ratio.1 <= 0.0 {
        return None;
    }
    let w = resolve(css_val!(Width), node, styler)?;
    Some(Subpixel::from_f32(w.to_f32() * ratio.1 / ratio.0))
}

/// Per-item flex base size for computing the CONTAINER's intrinsic (max-content)
/// main size — i.e. when the container itself is auto-sized (indefinite). Unlike
/// [`flex_item_basis_query`], a percentage main size is treated as content
/// (max-content), not resolved: the container is indefinite here, so resolving
/// `width:100%` against it is circular and collapses/inflates the container.
/// Definite lengths and an explicit length `flex-basis` are still used directly.
/// The real per-item basis (against the definite container) keeps using
/// `flex_item_basis_query`.
fn flex_item_basis_intrinsic_query(
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    if has_definite_main_size(styler, axis) {
        return if has_definite_flex_basis(styler) {
            Some(&FLEX_BASIS)
        } else {
            Some(match axis {
                Axis::Horizontal => css_val!(Width),
                Axis::Vertical => css_val!(Height),
            })
        };
    }
    content_based_size(styler, axis)
}

/// Like `flex_item_basis_query` but returns `Some(ZERO)` for whitespace
/// text nodes instead of `None`. Used for line-breaking in
/// `compute_line_assignments` where `None` means "force a line break"
/// (intended for block children in inline formatting contexts, not for
/// excluded flex items).
fn flex_item_basis_query_for_lines(
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return Some(constant!(Subpixel::ZERO));
    }
    flex_item_basis_query(styler, axis)
}

/// Query: returns the item's resolved main size (margin-box) for offset aggregation.
/// Per CSS Flexbox spec, flex items are laid out using their outer (margin-box) size.
///
/// Fused into one `Compute` per axis (margin-box = border-box size + margins):
/// the former `add!`/`related!` tree was ~3 entries per item; resolved per item
/// inside aggregations, so this is hot. Same value as the declarative formula.
fn flex_item_main_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    Some(match axis {
        Axis::Horizontal => compute!(fused_flex_item_main_h),
        Axis::Vertical => compute!(fused_flex_item_main_v),
    })
}

fn fused_flex_item_main_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
    let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size + ml + mr)
}

fn fused_flex_item_main_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
    let mb = resolve(css_prop!(MarginBottom), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size + mt + mb)
}

/// Query: returns the item's cross size, handling stretch.
///
/// Fused into one `Compute` per axis. The branch logic (explicit size /
/// percentage / nowrap-stretch / wrap- or non-stretch content size) runs
/// inline; only the nowrap-stretch case — the common one for stretched items —
/// previously built a 6-deep `sub!` tree with `related!`/`related_val!` parent
/// reads (~7 entries/item). Same values as the declarative formula.
fn flex_item_cross_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    Some(match axis {
        Axis::Horizontal => compute!(fused_flex_item_cross_h),
        Axis::Vertical => compute!(fused_flex_item_cross_v),
    })
}

fn fused_flex_item_cross_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    if let Some(prop) = styler.get_css_property(&PropertyId::Width) {
        if let Some(formula) = flex_cross_percentage_formula(&prop, Axis::Horizontal) {
            return resolve(formula, node, styler);
        }
        // Keyword widths (`fit-content`/`min-content`/`max-content`) on the item
        // are not lengths, so `css_val!` yields 0; route them through the
        // size-query keyword machinery (which honors the item's own content).
        if let Some(f) = super::size::keyword_size_formula(prop, styler, Axis::Horizontal) {
            return resolve(f, node, styler);
        }
        return resolve(css_val!(Width), node, styler);
    }
    if effective_cross_alignment(styler) == CrossAlign::Stretch {
        if is_wrapping(parent_flex_wrap(styler)) {
            // Wrap stretch: fill the LINE's cross size (widest same-line item's
            // content margin-box) minus own cross margins (column direction).
            let line_cross = resolve(line_cross_max_col!(), node, styler)?;
            let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
            let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
            return Some((line_cross - ml - mr).max(Subpixel::ZERO));
        }
        // nowrap stretch: parent content width − own horizontal margins.
        let parent = styler.related(SingleRelationship::Parent);
        let p = parent.as_ref();
        let pid = parent.node_id();
        let psize = size_query(p, Axis::Horizontal).and_then(|f| resolve(f, pid, p))?;
        let pl = resolve(css_prop!(PaddingLeft), pid, p).unwrap_or(Subpixel::ZERO);
        let pr = resolve(css_prop!(PaddingRight), pid, p).unwrap_or(Subpixel::ZERO);
        let bl = resolve(css_prop!(BorderLeftWidth), pid, p).unwrap_or(Subpixel::ZERO);
        let br = resolve(css_prop!(BorderRightWidth), pid, p).unwrap_or(Subpixel::ZERO);
        let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
        let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
        return Some(psize - pl - pr - bl - br - ml - mr);
    }
    let content =
        content_based_size(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
    Some(fit_content_cap(
        node,
        styler,
        Axis::Horizontal,
        content,
        resolve,
    ))
}

/// Cap a non-stretched flex item's auto cross size at fit-content: a non-stretched
/// item with an auto cross size is sized to `min(max-content, available)`, where
/// `available` is the flex container's cross content size — but only when that
/// size is DEFINITE (an explicit length/percentage on the container's cross
/// dimension). Without the cap, a non-stretched item (`align-items` other than
/// stretch) overflowed its container with its full max-content (e.g. the GitHub
/// hero's centered column, whose heading never wrapped). Skipped for a content-
/// based container cross (the cap is a no-op there and reading it would cycle:
/// the container cross is the max of its items' content sizes).
fn fit_content_cap(
    node: NodeId,
    styler: &dyn StylerAccess,
    item_cross: Axis,
    content: Subpixel,
    resolve: &mut ResolveFn<'_>,
) -> Subpixel {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    // The container's USED cross size. Capping here is acyclic: a content-based
    // container cross is the max of its items' *content* cross sizes
    // (`flex_item_cross_content_*`, which never reads this capped value), so the
    // cap is a no-op there; it only bites when the container cross is externally
    // constrained (an explicit size, or the container is itself a flex item
    // shrunk by its own container) — exactly when a non-stretched item must wrap.
    let Some(psize) = size_query(p, item_cross).and_then(|f| resolve(f, pid, p)) else {
        return content;
    };
    let inset = match item_cross {
        Axis::Horizontal => {
            resolve(css_prop!(PaddingLeft), pid, p).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(PaddingRight), pid, p).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(BorderLeftWidth), pid, p).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(BorderRightWidth), pid, p).unwrap_or(Subpixel::ZERO)
        }
        Axis::Vertical => {
            resolve(css_prop!(PaddingTop), pid, p).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(PaddingBottom), pid, p).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(BorderTopWidth), pid, p).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(BorderBottomWidth), pid, p).unwrap_or(Subpixel::ZERO)
        }
    };
    let available = (psize - inset).max(Subpixel::ZERO);
    // fit-content = min(max-content, max(min-content, available)): never shrink
    // below the item's own min-content (rigid content — a fixed-width child —
    // keeps its size and overflows; only wrappable content shrinks to available).
    let min_content = content_based_min_size(styler, item_cross)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    content.min(available.max(min_content))
}

fn fused_flex_item_cross_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    if let Some(prop) = styler.get_css_property(&PropertyId::Height) {
        if let Some(formula) = flex_cross_percentage_formula(&prop, Axis::Vertical) {
            return resolve(formula, node, styler);
        }
        return resolve(css_val!(Height), node, styler);
    }
    if effective_cross_alignment(styler) == CrossAlign::Stretch {
        if is_wrapping(parent_flex_wrap(styler)) {
            // Wrap stretch: a stretched item fills its LINE's cross size (the
            // tallest same-line item's content margin-box), minus its own cross
            // margins — not the whole container, and not just its own content.
            let line_cross = resolve(line_cross_max_row!(), node, styler)?;
            let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
            let mb = resolve(css_prop!(MarginBottom), node, styler).unwrap_or(Subpixel::ZERO);
            return Some((line_cross - mt - mb).max(Subpixel::ZERO));
        }
        // nowrap stretch: parent content height − own vertical margins.
        let parent = styler.related(SingleRelationship::Parent);
        let p = parent.as_ref();
        let pid = parent.node_id();
        let psize = size_query(p, Axis::Vertical).and_then(|f| resolve(f, pid, p))?;
        let pt = resolve(css_prop!(PaddingTop), pid, p).unwrap_or(Subpixel::ZERO);
        let pb = resolve(css_prop!(PaddingBottom), pid, p).unwrap_or(Subpixel::ZERO);
        let bt = resolve(css_prop!(BorderTopWidth), pid, p).unwrap_or(Subpixel::ZERO);
        let bb = resolve(css_prop!(BorderBottomWidth), pid, p).unwrap_or(Subpixel::ZERO);
        let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
        let mb = resolve(css_prop!(MarginBottom), node, styler).unwrap_or(Subpixel::ZERO);
        return Some(psize - pt - pb - bt - bb - mt - mb);
    }
    let content =
        content_based_size(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    Some(fit_content_cap(
        node,
        styler,
        Axis::Vertical,
        content,
        resolve,
    ))
}

/// Check if a size property is a percentage and return a formula that resolves
/// it against the flex container's content size.
///
/// CSS Flexbox §4.5: Percentage values in the flex item's width/height resolve
/// against the flex container, not the generic containing block. This matters
/// when the flex container's size is determined by flex layout (not explicit CSS).
fn flex_cross_percentage_formula(prop: &Property<'static>, axis: Axis) -> Option<&'static Formula> {
    use lightningcss::properties::size::Size;
    use lightningcss::values::percentage::DimensionPercentage;

    let size = match prop {
        Property::Width(s) | Property::Height(s) => s,
        _ => return None,
    };

    // Only handle pure percentage values; mixed calc() uses standard resolution.
    if !matches!(
        size,
        Size::LengthPercentage(DimensionPercentage::Percentage(_))
    ) {
        return None;
    }

    // Return an imperative formula that reads the percentage at runtime and
    // resolves it against the parent's content size.
    Some(match axis {
        Axis::Horizontal => &FLEX_CROSS_PCT_WIDTH,
        Axis::Vertical => &FLEX_CROSS_PCT_HEIGHT,
    })
}

/// Imperative formula for percentage width on flex items.
/// Reads the Width property, extracts the percentage, and resolves against
/// the parent flex container's content width.
static FLEX_CROSS_PCT_WIDTH: Formula = Formula::Imperative(flex_cross_pct_width_impl);

fn flex_cross_pct_width_impl(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_cross_pct_all(node, styler, Axis::Horizontal, resolve)
}

/// Percentage of a container axis for a child's Width/Height property, if it is
/// a pure percentage; `None` otherwise.
fn child_cross_pct(styler: &dyn StylerAccess, axis: Axis) -> Option<f32> {
    use lightningcss::properties::size::Size;
    use lightningcss::values::percentage::DimensionPercentage;
    let prop = match axis {
        Axis::Horizontal => styler.get_css_property(&PropertyId::Width)?,
        Axis::Vertical => styler.get_css_property(&PropertyId::Height)?,
    };
    match prop {
        Property::Width(Size::LengthPercentage(DimensionPercentage::Percentage(p)))
        | Property::Height(Size::LengthPercentage(DimensionPercentage::Percentage(p))) => Some(p.0),
        _ => None,
    }
}

/// Batch imperative for a flex item's percentage CROSS size. The batch is cached
/// per CONTAINER (`(parent, imp_ptr)`), so it MUST produce a value for EVERY
/// percentage-cross child of the container, not just the item that triggered it
/// — otherwise the first sibling's single-entry map is marked verified for the
/// revision and every other sibling looks it up and gets `None` (width/height 0).
/// Resolves each child's percentage against the container's content cross size.
fn flex_cross_pct_all(
    _node: NodeId,
    styler: &dyn StylerAccess,
    axis: Axis,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    let parent_size_formula = size_query(parent.as_ref(), axis)?;
    let parent_size = resolve(parent_size_formula, parent.node_id(), parent.as_ref())?;

    let (pad_a, pad_b, bdr_a, bdr_b) = match axis {
        Axis::Horizontal => (
            PropertyId::PaddingLeft,
            PropertyId::PaddingRight,
            PropertyId::BorderLeftWidth,
            PropertyId::BorderRightWidth,
        ),
        Axis::Vertical => (
            PropertyId::PaddingTop,
            PropertyId::PaddingBottom,
            PropertyId::BorderTopWidth,
            PropertyId::BorderBottomWidth,
        ),
    };
    let pa = parent.get_property(&pad_a).unwrap_or(Subpixel::ZERO);
    let pb = parent.get_property(&pad_b).unwrap_or(Subpixel::ZERO);
    let ba = parent.get_property(&bdr_a).unwrap_or(Subpixel::ZERO);
    let bb = parent.get_property(&bdr_b).unwrap_or(Subpixel::ZERO);
    let parent_content = parent_size - pa - pb - ba - bb;

    let children = parent.related_iter(MultiRelationship::OrderedChildren);
    let mut out = Vec::new();
    for child in &children {
        if let Some(pct) = child_cross_pct(child.as_ref(), axis) {
            out.push((
                child.node_id(),
                Subpixel::from_f32(parent_content.to_f32() * pct),
            ));
        }
    }
    Some(out)
}

/// Imperative formula for percentage height on flex items.
/// Reads the Height property, extracts the percentage, and resolves against
/// the parent flex container's content height.
static FLEX_CROSS_PCT_HEIGHT: Formula = Formula::Imperative(flex_cross_pct_height_impl);

fn flex_cross_pct_height_impl(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_cross_pct_all(node, styler, Axis::Vertical, resolve)
}

/// Query: returns the item's cross size as margin-box for container sizing.
/// The container's cross size should be based on the margin-boxes of its children.
fn flex_item_cross_margin_box_query(
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    Some(match axis {
        Axis::Horizontal => compute!(fused_flex_item_cross_margin_box_h),
        Axis::Vertical => compute!(fused_flex_item_cross_margin_box_v),
    })
}

fn fused_flex_item_cross_margin_box_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let cross =
        flex_item_cross_query(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
    let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
    Some(cross + ml + mr)
}

fn fused_flex_item_cross_margin_box_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let cross =
        flex_item_cross_query(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
    let mb = resolve(css_prop!(MarginBottom), node, styler).unwrap_or(Subpixel::ZERO);
    Some(cross + mt + mb)
}

/// The item's CONTENT-based (hypothetical) cross size, ignoring `stretch`.
///
/// `flex_item_cross_query` applies `align-items: stretch` by returning the
/// *parent's* cross size — correct for the item's final size, but it makes a
/// container's auto cross size (an aggregate over its items) depend on the
/// parent's own size, i.e. a cycle the resolver breaks to 0. That collapsed
/// every row-flex container whose items have auto height (the common case) to
/// zero height. Container auto cross-sizing must instead use each item's
/// hypothetical cross size — explicit size if set, else content size — which has
/// no parent dependency. Stretch is then applied to the item afterwards against
/// the now-known container cross size (no longer circular).
fn flex_item_cross_content_size(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
    axis: Axis,
) -> Option<Subpixel> {
    let size_prop = match axis {
        Axis::Horizontal => PropertyId::Width,
        Axis::Vertical => PropertyId::Height,
    };
    if let Some(prop) = styler.get_css_property(&size_prop) {
        // A PERCENTAGE cross size resolves against the flex container's cross
        // size — but this very function computes that container size (it is the
        // per-item aggregate the container sums/maxes). Resolving the percentage
        // here would depend on the container depending on this item: a cycle the
        // resolver breaks to 0, collapsing the container to zero (the GitHub hero
        // `width:100%` grid in a column flex item). Per CSS Sizing §5.1, a
        // percentage resolving against a content-dependent (indefinite) container
        // is treated as `auto` for the container's intrinsic size — so fall
        // through to the item's content-based size, which has no parent
        // dependency. The percentage is still applied to the item's *final* size
        // later, once the container cross size is known (`fused_flex_item_cross_*`).
        if flex_cross_percentage_formula(&prop, axis).is_none() {
            let css = match axis {
                Axis::Horizontal => css_val!(Width),
                Axis::Vertical => css_val!(Height),
            };
            return resolve(css, node, styler);
        }
    }
    content_based_size(styler, axis).and_then(|f| resolve(f, node, styler))
}

/// Query: the item's content-based cross size as a margin-box, for computing a
/// container's auto cross size without the stretch cycle (see
/// [`flex_item_cross_content_size`]).
fn flex_item_cross_content_margin_box_query(
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    Some(match axis {
        Axis::Horizontal => compute!(fused_flex_item_cross_content_mb_h),
        Axis::Vertical => compute!(fused_flex_item_cross_content_mb_v),
    })
}

fn fused_flex_item_cross_content_mb_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let cross = flex_item_cross_content_size(node, styler, resolve, Axis::Horizontal)?;
    let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
    Some(cross + ml + mr)
}

fn fused_flex_item_cross_content_mb_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let cross = flex_item_cross_content_size(node, styler, resolve, Axis::Vertical)?;
    let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
    let mb = resolve(css_prop!(MarginBottom), node, styler).unwrap_or(Subpixel::ZERO);
    Some(cross + mt + mb)
}

/// Query: returns the item's MIN-CONTENT cross size as margin-box.
/// Used for computing the min-content cross size of a flex container,
/// avoiding circular dependencies by not using resolved flex item sizes.
fn flex_item_min_content_cross_margin_box_query(
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    // Return margin-box: min-content size + margins + padding + border
    Some(match axis {
        Axis::Horizontal => add!(
            min_content_width!(),
            css_prop!(MarginLeft),
            css_prop!(MarginRight),
            css_prop!(PaddingLeft),
            css_prop!(PaddingRight),
            css_prop!(BorderLeftWidth),
            css_prop!(BorderRightWidth),
        ),
        Axis::Vertical => add!(
            min_content_height!(),
            css_prop!(MarginTop),
            css_prop!(MarginBottom),
            css_prop!(PaddingTop),
            css_prop!(PaddingBottom),
            css_prop!(BorderTopWidth),
            css_prop!(BorderBottomWidth),
        ),
    })
}

/// Baseline query: returns the item's baseline distance from its top
/// (cross-start) edge.
///
/// Per CSS Flexbox §9.4 / CSS Alignment §9.1:
/// - Text nodes: ascent (distance from top to first baseline)
/// - Elements with text content: first baseline from inline content
/// - Elements without any text descendants: synthesized baseline = cross size
///
/// Only returns a value for items that participate in baseline alignment
/// (i.e. `align-self: baseline`). Other items return `None` so they are
/// excluded from the max-baseline aggregation.
fn flex_item_baseline_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    if is_flex_excluded(styler) {
        return None;
    }
    // Only include items that participate in baseline alignment.
    if effective_cross_alignment(styler) != CrossAlign::Baseline {
        return None;
    }
    flex_item_baseline_value(styler, axis)
}

/// Returns the baseline value for a flex item regardless of its alignment.
/// Used both by `flex_item_baseline_query` (for baseline-aligned items)
/// and by the cross-offset formula (for `related!(Self_, ...)`).
fn flex_item_baseline_value(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    // Intrinsic (text) nodes: the baseline is the ascent.
    if styler.is_intrinsic() {
        return Some(inline_baseline!());
    }
    // Non-intrinsic element: check if it has any children.
    // If it does, the baseline is the first child's text baseline
    // plus padding and border on the cross-start edge.
    let children = styler.related_iter(MultiRelationship::Children);
    if !children.is_empty() {
        return Some(match axis {
            Axis::Vertical => add!(
                inline_baseline!(),
                css_prop!(PaddingTop),
                css_prop!(BorderTopWidth),
            ),
            Axis::Horizontal => add!(
                inline_baseline!(),
                css_prop!(PaddingLeft),
                css_prop!(BorderLeftWidth),
            ),
        });
    }
    // Empty element: synthesized baseline = item's cross size.
    flex_item_cross_query(styler, axis)
}

/// Max baseline query: resolved on the flex container (parent),
/// returns the maximum baseline across all ordered children.
fn max_baseline_query(_styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    Some(aggregate!(
        Max,
        OrderedChildren,
        flex_item_baseline_query,
        axis
    ))
}

// ============================================================================
// Container main-axis size
// ============================================================================

/// Container auto main size = sum of children's bases + total gaps.
/// Total gaps = gap * max(0, count - 1).
fn flex_container_main_size(direction: FlexDirection, axis: Axis) -> &'static Formula {
    match (direction, axis) {
        (FlexDirection::Row | FlexDirection::RowReverse, Axis::Horizontal) => add!(
            aggregate!(
                Sum,
                OrderedChildren,
                flex_item_basis_intrinsic_query,
                Axis::Horizontal
            ),
            mul!(
                css_prop!(ColumnGap),
                max!(
                    sub!(
                        aggregate!(Count, OrderedChildren, always_query),
                        constant!(Subpixel::raw(1))
                    ),
                    constant!(Subpixel::ZERO)
                )
            )
        ),
        (FlexDirection::Column | FlexDirection::ColumnReverse, Axis::Vertical) => add!(
            aggregate!(
                Sum,
                OrderedChildren,
                flex_item_basis_intrinsic_query,
                Axis::Vertical
            ),
            mul!(
                css_prop!(RowGap),
                max!(
                    sub!(
                        aggregate!(Count, OrderedChildren, always_query),
                        constant!(Subpixel::raw(1))
                    ),
                    constant!(Subpixel::ZERO)
                )
            )
        ),
        _ => unreachable!("flex_container_main_size called on cross axis"),
    }
}

/// Nowrap main-axis MIN-content size: sum of items' min-content contributions
/// plus main-axis gaps. Mirrors [`flex_container_main_size`] but uses each
/// item's min-content (not its base size), so a single-line flex container can
/// shrink to its true minimum when it is itself a flex item.
fn flex_container_min_content_main(direction: FlexDirection, axis: Axis) -> &'static Formula {
    match (direction, axis) {
        (FlexDirection::Row | FlexDirection::RowReverse, Axis::Horizontal) => add!(
            aggregate!(
                Sum,
                OrderedChildren,
                flex_item_min_content_main_query,
                Axis::Horizontal
            ),
            mul!(
                css_prop!(ColumnGap),
                max!(
                    sub!(
                        aggregate!(Count, OrderedChildren, always_query),
                        constant!(Subpixel::raw(1))
                    ),
                    constant!(Subpixel::ZERO)
                )
            )
        ),
        (FlexDirection::Column | FlexDirection::ColumnReverse, Axis::Vertical) => add!(
            aggregate!(
                Sum,
                OrderedChildren,
                flex_item_min_content_main_query,
                Axis::Vertical
            ),
            mul!(
                css_prop!(RowGap),
                max!(
                    sub!(
                        aggregate!(Count, OrderedChildren, always_query),
                        constant!(Subpixel::raw(1))
                    ),
                    constant!(Subpixel::ZERO)
                )
            )
        ),
        _ => unreachable!("flex_container_min_content_main called on cross axis"),
    }
}

// ============================================================================
// Container cross-axis size (flex-wrap)
// ============================================================================

/// Cross-axis auto size for a wrapping flex container.
/// = sum of per-line max cross sizes + cross gaps between lines.
fn flex_container_cross_size_wrap(direction: FlexDirection, axis: Axis) -> &'static Formula {
    match (direction, axis) {
        // Row direction → cross axis is vertical.
        (FlexDirection::Row | FlexDirection::RowReverse, Axis::Vertical) => {
            line_aggregate!(
                line_agg: Sum,
                within_line_agg: Max,
                item_main_size: lbp_item_main_size!(Row),
                item_value: lbp_cross_query!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
                line_gap: lbp_cross_gap!(Row),
            )
        }
        // Column direction → cross axis is horizontal.
        (FlexDirection::Column | FlexDirection::ColumnReverse, Axis::Horizontal) => {
            line_aggregate!(
                line_agg: Sum,
                within_line_agg: Max,
                item_main_size: lbp_item_main_size!(Column),
                item_value: lbp_cross_query!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
                line_gap: lbp_cross_gap!(Column),
            )
        }
        _ => unreachable!("flex_container_cross_size_wrap called on main axis"),
    }
}

// ============================================================================
// Flex item main-axis sizing — imperative §9.7 resolvers
// ============================================================================

/// Per-item data collected for the §9.7 algorithm.
struct FlexItemInfo {
    node_id: NodeId,
    basis: f32,
    grow: f32,
    shrink: f32,
    min_main: f32,
    max_main: f32,
    frozen: bool,
    target: f32,
}

/// Large sentinel for unconstrained max-width/max-height.
const MAX_MAIN_SENTINEL: f32 = 1_000_000.0;

/// Compute the automatic minimum size for a flex item per CSS Flexbox §4.5.
///
/// When `min-width` / `min-height` is `auto` (returns `None` from
/// `get_property`), the automatic minimum is:
/// - 0 if the item's `overflow` is not `visible`
/// - Otherwise: `min(content_size, flex_basis)` (clamped to any specified
///   max constraint)
///
/// The content size is the min-content size in the main axis.
fn auto_minimum_size(
    child: &dyn StylerAccess,
    main_axis: Axis,
    _basis: f32,
    max_main: f32,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> f32 {
    // §4.5: If the item's overflow is not visible in the main axis,
    // the automatic minimum size is 0.
    let overflow_prop = match main_axis {
        Axis::Horizontal => PropertyId::OverflowX,
        Axis::Vertical => PropertyId::OverflowY,
    };
    if let Some(Property::OverflowX(ov)) | Some(Property::OverflowY(ov)) =
        child.get_css_property(&overflow_prop)
    {
        use lightningcss::properties::overflow::OverflowKeyword;
        if ov != OverflowKeyword::Visible {
            return 0.0;
        }
    }

    // Compute min-content size in the main axis.
    // For intrinsic (text) nodes, use min-content measurement directly.
    // For element nodes, compute the min-content size of their children.
    let content_size = if child.is_intrinsic() {
        let content_formula = match main_axis {
            Axis::Horizontal => min_content_width!(),
            Axis::Vertical => min_content_height!(),
        };
        resolve(content_formula, child.node_id(), child)
            .unwrap_or(Subpixel::ZERO)
            .to_f32()
    } else if let Some(super::DisplayType::Flex(child_dir, _)) =
        super::DisplayType::of_element(child)
    {
        // Flex container child: use flex min-content formula.
        let content_formula = flex_min_content_size(child_dir, main_axis, child);
        resolve(content_formula, child.node_id(), child)
            .unwrap_or(Subpixel::ZERO)
            .to_f32()
    } else {
        // Element node: compute min-content from children.
        // Walk children and find the max min-content width (for the
        // horizontal axis) since each child is a potential line-breaker.
        let el_children = child.related_iter(MultiRelationship::Children);
        if el_children.is_empty() {
            0.0
        } else {
            let min_content_formula = match main_axis {
                Axis::Horizontal => min_content_width!(),
                Axis::Vertical => min_content_height!(),
            };
            let mut max_child_min: f32 = 0.0;
            for grandchild in &el_children {
                if let Some(val) = resolve(
                    min_content_formula,
                    grandchild.node_id(),
                    grandchild.as_ref(),
                ) {
                    max_child_min = max_child_min.max(val.to_f32());
                }
            }
            max_child_min
        }
    };

    // §4.5: The automatic minimum is:
    //   min(specified_size_suggestion, content_size_suggestion)
    // where specified_size_suggestion is the item's explicit width/height
    // (NOT the flex-basis). If no explicit size is set, the auto minimum
    // is just the content size.
    let size_prop = match main_axis {
        Axis::Horizontal => PropertyId::Width,
        Axis::Vertical => PropertyId::Height,
    };
    let specified_size = child.get_property(&size_prop);

    let min = match specified_size {
        Some(specified) => content_size.min(specified.to_f32()),
        None => content_size,
    };

    // Clamp to the specified max constraint if any.
    min.min(max_main)
}

/// Collect flex item info for §9.7 from a set of children.
///
/// `main_axis` determines which CSS properties to read (Width vs Height,
/// MinWidth vs MinHeight, MaxWidth vs MaxHeight).
///
/// Implements CSS Flexbox §4.5 for automatic minimum sizes when
/// `min-width`/`min-height` is `auto`.
fn collect_flex_items(
    children: &[Box<dyn StylerAccess>],
    main_axis: Axis,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Vec<FlexItemInfo> {
    let (min_prop, max_prop) = match main_axis {
        Axis::Horizontal => (PropertyId::MinWidth, PropertyId::MaxWidth),
        Axis::Vertical => (PropertyId::MinHeight, PropertyId::MaxHeight),
    };

    let mut items = Vec::with_capacity(children.len());
    for child in children {
        if is_flex_excluded(child.as_ref()) {
            continue;
        }

        let basis_formula = flex_item_basis_query(child.as_ref(), main_axis);
        let basis = basis_formula
            .and_then(|f| resolve(f, child.node_id(), child.as_ref()))
            .unwrap_or(Subpixel::ZERO)
            .to_f32();

        let grow = child
            .get_property(&PropertyId::FlexGrow(VendorPrefix::None))
            .unwrap_or(Subpixel::ZERO)
            .to_f32();

        let shrink = child
            .get_property(&PropertyId::FlexShrink(VendorPrefix::None))
            .unwrap_or(Subpixel::from_f32(1.0))
            .to_f32();

        // Explicit max constraint (unset → effectively infinity).
        let max_main = child
            .get_property(&max_prop)
            .map_or(MAX_MAIN_SENTINEL, Subpixel::to_f32);

        // Min constraint: explicit value or §4.5 automatic minimum.
        let min_main = match child.get_property(&min_prop) {
            Some(explicit) => explicit.to_f32(),
            None => auto_minimum_size(child.as_ref(), main_axis, basis, max_main, resolve),
        };

        items.push(FlexItemInfo {
            node_id: child.node_id(),
            basis,
            grow,
            shrink,
            min_main,
            max_main,
            frozen: false,
            target: basis,
        });
    }
    items
}

/// Run the §9.7 freeze-and-redistribute algorithm on a set of items.
///
/// `container_main` is the available content-box main size.
/// `gap` is the gap between items.
fn resolve_flexible_lengths(items: &mut [FlexItemInfo], container_main: f32, gap: f32) {
    let total_gaps = gap * items.len().saturating_sub(1) as f32;

    for _ in 0..items.len() {
        // Compute free space: container - frozen targets - unfrozen bases - gaps.
        let frozen_sum: f32 = items.iter().filter(|i| i.frozen).map(|i| i.target).sum();
        let unfrozen_basis_sum: f32 = items.iter().filter(|i| !i.frozen).map(|i| i.basis).sum();
        let free = container_main - frozen_sum - unfrozen_basis_sum - total_gaps;

        let growing = free >= 0.0;

        let total_factor: f32 = items
            .iter()
            .filter(|i| !i.frozen)
            .map(|i| if growing { i.grow } else { i.shrink * i.basis })
            .sum();

        // If no flex factor among unfrozen items, freeze them all at basis.
        if total_factor <= 0.0 {
            for item in items.iter_mut().filter(|i| !i.frozen) {
                item.target = item.basis;
                item.frozen = true;
            }
            break;
        }

        // Distribute free space proportionally.
        for item in items.iter_mut().filter(|i| !i.frozen) {
            let ratio = if growing {
                item.grow
            } else {
                item.shrink * item.basis
            };
            item.target = item.basis + free * ratio / total_factor;
        }

        // Check for min/max violations and freeze.
        let mut any_violation = false;
        for item in items.iter_mut().filter(|i| !i.frozen) {
            if item.target < item.min_main {
                item.target = item.min_main;
                item.frozen = true;
                any_violation = true;
            } else if item.target > item.max_main {
                item.target = item.max_main;
                item.frozen = true;
                any_violation = true;
            }
        }

        if !any_violation {
            break;
        }
    }

    // Floor all targets at zero.
    for item in items.iter_mut() {
        if item.target < 0.0 {
            item.target = 0.0;
        }
    }
}

/// Compute the parent's content-box main size for a given axis.
fn resolve_container_content_main(
    parent: &dyn StylerAccess,
    axis: Axis,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<f32> {
    let size_formula = size_query(parent, axis)?;
    let total = resolve(size_formula, parent.node_id(), parent)?.to_f32();

    let (pad_a, pad_b, bdr_a, bdr_b) = match axis {
        Axis::Horizontal => (
            PropertyId::PaddingLeft,
            PropertyId::PaddingRight,
            PropertyId::BorderLeftWidth,
            PropertyId::BorderRightWidth,
        ),
        Axis::Vertical => (
            PropertyId::PaddingTop,
            PropertyId::PaddingBottom,
            PropertyId::BorderTopWidth,
            PropertyId::BorderBottomWidth,
        ),
    };

    let pa = parent
        .get_property(&pad_a)
        .unwrap_or(Subpixel::ZERO)
        .to_f32();
    let pb = parent
        .get_property(&pad_b)
        .unwrap_or(Subpixel::ZERO)
        .to_f32();
    let ba = parent
        .get_property(&bdr_a)
        .unwrap_or(Subpixel::ZERO)
        .to_f32();
    let bb = parent
        .get_property(&bdr_b)
        .unwrap_or(Subpixel::ZERO)
        .to_f32();

    Some((total - pa - pb - ba - bb).max(0.0))
}

/// Get the gap value for the main axis.
fn resolve_main_gap(parent: &dyn StylerAccess, axis: Axis) -> f32 {
    let gap_prop = match axis {
        Axis::Horizontal => PropertyId::ColumnGap,
        Axis::Vertical => PropertyId::RowGap,
    };
    parent
        .get_property(&gap_prop)
        .unwrap_or(Subpixel::ZERO)
        .to_f32()
}

/// Build the batch result Vec from one line's resolved items, snapping to
/// Subpixel. See [`snap_line_targets`].
fn build_batch_result(items: &[FlexItemInfo]) -> Vec<(NodeId, Subpixel)> {
    snap_line_targets(items)
}

/// Snap a flex line's fractional-pixel item sizes to the 1/64 subpixel grid so
/// the line fills its container exactly, distributing the rounding remainder
/// the way Chrome does.
///
/// Snapping each item independently with round-half lets the error accumulate,
/// so a line ends up ~1/64 px short and every following item's offset (a prefix
/// sum of these sizes) drifts by a subpixel — the long-standing `flex_*` fixture
/// diffs. Instead this floors every item and hands out the leftover subpixels
/// (`Σ floor` vs the snapped line total) by the **largest-remainder** method:
/// the items with the largest size fractional parts are bumped by 1/64. Exact
/// ties (e.g. N equal `flex` children, all the same fraction) are broken by the
/// item's *cumulative edge* fractional part — i.e. positionally, matching a
/// browser's box-edge pixel snapping — so three thirds snap to `[a, a+1, a]`
/// with the middle item absorbing the remainder, while a weighted line gives the
/// remainder to its genuinely-largest-fraction item. Operates per flex line
/// (each independently fills the container).
fn snap_line_targets(items: &[FlexItemInfo]) -> Vec<(NodeId, Subpixel)> {
    const SCALE: f32 = 64.0;
    let n = items.len();
    let raw: Vec<f32> = items.iter().map(|i| i.target * SCALE).collect();
    let floors: Vec<i64> = raw.iter().map(|r| r.floor() as i64).collect();
    let floor_sum: i64 = floors.iter().sum();
    let line_total: i64 = (raw.iter().sum::<f32>()).round() as i64;
    // Leftover subpixels to distribute (in [0, n]).
    let bumps = (line_total - floor_sum).clamp(0, n as i64) as usize;

    // Cumulative-edge fractional part of each item (the tie-break key).
    let mut cum_frac = vec![0.0_f32; n];
    let mut cum = 0.0_f32;
    for (i, r) in raw.iter().enumerate() {
        cum += *r;
        cum_frac[i] = cum - cum.floor();
    }

    // Rank: largest size fraction first; ties broken by largest cumulative-edge
    // fraction (positional), then source order.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        let fa = raw[a] - floors[a] as f32;
        let fb = raw[b] - floors[b] as f32;
        fb.partial_cmp(&fa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                cum_frac[b]
                    .partial_cmp(&cum_frac[a])
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then(a.cmp(&b))
    });

    let mut bump = vec![0i64; n];
    for &idx in order.iter().take(bumps) {
        bump[idx] = 1;
    }

    items
        .iter()
        .enumerate()
        .map(|(i, item)| (item.node_id, Subpixel::from_raw(floors[i] + bump[i])))
        .collect()
}

// --- Nowrap imperative resolvers ---

/// §9.7 resolver for row nowrap.
fn flex_resolve_main_row(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_resolve_main_nowrap_impl(styler, Axis::Horizontal, resolve)
}

/// §9.7 resolver for column nowrap.
fn flex_resolve_main_col(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_resolve_main_nowrap_impl(styler, Axis::Vertical, resolve)
}

/// Shared nowrap implementation for both row and column.
fn flex_resolve_main_nowrap_impl(
    styler: &dyn StylerAccess,
    axis: Axis,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    let children = parent.related_iter(MultiRelationship::OrderedChildren);

    let mut items = collect_flex_items(&children, axis, resolve);
    if items.is_empty() {
        return Some(Vec::new());
    }

    let gap = resolve_main_gap(parent.as_ref(), axis);
    // When the container's main size is INDEFINITE (e.g. a `flex-direction:
    // column` container whose height resolves against an indefinite/absolute
    // ancestor — GitHub's mobile `.HeaderMenu`), there is no free space to
    // distribute: each item uses its flex base size (CSS Flexbox §9.2/§9.7).
    // Returning `None` here instead collapsed every item to no box, wiping whole
    // subtrees. Fall back to the sum of bases+gaps so `resolve_flexible_lengths`
    // sees zero free space and leaves items at their (min/max-clamped) bases.
    let container_main = match resolve_container_content_main(parent.as_ref(), axis, resolve) {
        Some(m) => m,
        None => {
            let n = items.len() as f32;
            items.iter().map(|it| it.basis).sum::<f32>() + gap * (n - 1.0).max(0.0)
        }
    };

    resolve_flexible_lengths(&mut items, container_main, gap);
    Some(build_batch_result(&items))
}

// --- Wrap imperative resolvers ---

/// §9.7 resolver for row wrap.
fn flex_resolve_main_row_wrap(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_resolve_main_wrap_impl(styler, Axis::Horizontal, resolve)
}

/// §9.7 resolver for column wrap.
fn flex_resolve_main_col_wrap(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_resolve_main_wrap_impl(styler, Axis::Vertical, resolve)
}

/// Shared wrap implementation for both row and column.
///
/// Computes line assignments (greedy line breaking on basis sizes),
/// then runs §9.7 independently per line.
fn flex_resolve_main_wrap_impl(
    styler: &dyn StylerAccess,
    axis: Axis,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    let children = parent.related_iter(MultiRelationship::OrderedChildren);

    let all_items = collect_flex_items(&children, axis, resolve);
    if all_items.is_empty() {
        return Some(Vec::new());
    }

    let gap = resolve_main_gap(parent.as_ref(), axis);
    // Indefinite container main size → no free space, items keep their bases and
    // (with infinite available main) never wrap. See the nowrap variant. Sum of
    // bases+gaps makes line-breaking below place everything on one line.
    let container_main = match resolve_container_content_main(parent.as_ref(), axis, resolve) {
        Some(m) => m,
        None => {
            let n = all_items.len() as f32;
            all_items.iter().map(|it| it.basis).sum::<f32>() + gap * (n - 1.0).max(0.0)
        }
    };

    // Greedy line breaking: accumulate basis sizes, break when exceeding
    // available main. This matches the resolver's compute_line_assignments.
    let mut lines: Vec<Vec<usize>> = vec![Vec::new()];
    let mut line_used: f32 = 0.0;

    for (idx, item) in all_items.iter().enumerate() {
        let needed = if lines.last().unwrap().is_empty() {
            item.basis
        } else {
            item.basis + gap
        };

        if !lines.last().unwrap().is_empty() && line_used + needed > container_main {
            lines.push(Vec::new());
            line_used = item.basis;
        } else {
            line_used += needed;
        }

        lines.last_mut().unwrap().push(idx);
    }

    // Run §9.7 independently per line.
    let mut results: Vec<(NodeId, Subpixel)> = Vec::with_capacity(all_items.len());

    for line_indices in &lines {
        let mut line_items: Vec<FlexItemInfo> = line_indices
            .iter()
            .map(|&idx| {
                let item = &all_items[idx];
                FlexItemInfo {
                    node_id: item.node_id,
                    basis: item.basis,
                    grow: item.grow,
                    shrink: item.shrink,
                    min_main: item.min_main,
                    max_main: item.max_main,
                    frozen: false,
                    target: item.basis,
                }
            })
            .collect();

        resolve_flexible_lengths(&mut line_items, container_main, gap);

        // Snap this line's targets so its rounded sizes fill the container
        // exactly (largest-remainder), matching Chrome (see `snap_line_targets`).
        results.extend(snap_line_targets(&line_items));
    }

    Some(results)
}

// ============================================================================
// Main-axis offset
// ============================================================================

/// Main-axis offset for a flex item. Dispatches based on direction.
fn flex_main_offset(direction: FlexDirection, axis: Axis) -> &'static Formula {
    if is_reversed(direction) {
        // Reversed: dispatch through query to handle justify-content at runtime.
        match (direction, axis) {
            (FlexDirection::RowReverse, Axis::Horizontal) => {
                related!(Self_, flex_offset_row_reverse_query, Axis::Horizontal)
            }
            (FlexDirection::ColumnReverse, Axis::Vertical) => {
                related!(Self_, flex_offset_col_reverse_query, Axis::Vertical)
            }
            _ => unreachable!(),
        }
    } else {
        // Normal: dispatch through query to handle justify-content at runtime.
        match (direction, axis) {
            (FlexDirection::Row, Axis::Horizontal) => {
                related!(Self_, flex_offset_row_query, Axis::Horizontal)
            }
            (FlexDirection::Column, Axis::Vertical) => {
                related!(Self_, flex_offset_col_query, Axis::Vertical)
            }
            _ => unreachable!(),
        }
    }
}

/// Offset query for row (horizontal main, normal order).
fn flex_offset_row_query(styler: &dyn StylerAccess, _axis: Axis) -> Option<&'static Formula> {
    // Per CSS Flexbox §8.1: auto margins on the main axis absorb free space
    // before justify-content is applied.
    let ml_auto = is_margin_auto(styler, &PropertyId::MarginLeft);
    let mr_auto = is_margin_auto(styler, &PropertyId::MarginRight);
    if ml_auto || mr_auto {
        return Some(build_main_auto_margin_offset_h_row(ml_auto));
    }

    let jc = justify_content_of(styler);
    let wrap = parent_flex_wrap(styler);
    if is_wrapping(wrap) {
        return Some(build_main_offset_wrap_h_row(jc));
    }
    // Common case (flex-start / stretch): fuse the `margin + prefix + count*gap`
    // tree into one Compute. Other justify modes keep their declarative trees —
    // returning the fused form only here means no extra entry for those modes.
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            Some(compute!(fused_flex_main_offset_h_row_start))
        }
        _ => Some(build_main_offset_normal_h_row(jc)),
    }
}

fn fused_flex_main_offset_h_row_start(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let prefix = resolve(imperative!(flex_prefix_main_h), node, styler).unwrap_or(Subpixel::ZERO);
    let count = resolve(imperative!(flex_prefix_count), node, styler).unwrap_or(Subpixel::ZERO);
    let parent = styler.related(SingleRelationship::Parent);
    let gap =
        resolve(css_prop!(ColumnGap), parent.node_id(), parent.as_ref()).unwrap_or(Subpixel::ZERO);
    Some(ml + prefix + count * gap)
}

/// Offset query for column (vertical main, normal order).
fn flex_offset_col_query(styler: &dyn StylerAccess, _axis: Axis) -> Option<&'static Formula> {
    // Per CSS Flexbox §8.1: auto margins on the main axis.
    let mt_auto = is_margin_auto(styler, &PropertyId::MarginTop);
    let mb_auto = is_margin_auto(styler, &PropertyId::MarginBottom);
    if mt_auto || mb_auto {
        return Some(build_main_auto_margin_offset_v_col(mt_auto));
    }

    let jc = justify_content_of(styler);
    let wrap = parent_flex_wrap(styler);
    if is_wrapping(wrap) {
        return Some(build_main_offset_wrap_v_col(jc));
    }
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            Some(compute!(fused_flex_main_offset_v_col_start))
        }
        _ => Some(build_main_offset_normal_v_col(jc)),
    }
}

fn fused_flex_main_offset_v_col_start(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
    let prefix = resolve(imperative!(flex_prefix_main_v), node, styler).unwrap_or(Subpixel::ZERO);
    let count = resolve(imperative!(flex_prefix_count), node, styler).unwrap_or(Subpixel::ZERO);
    let parent = styler.related(SingleRelationship::Parent);
    let gap =
        resolve(css_prop!(RowGap), parent.node_id(), parent.as_ref()).unwrap_or(Subpixel::ZERO);
    Some(mt + prefix + count * gap)
}

/// Offset query for row-reverse.
fn flex_offset_row_reverse_query(
    styler: &dyn StylerAccess,
    _axis: Axis,
) -> Option<&'static Formula> {
    let jc = justify_content_of(styler);
    let wrap = parent_flex_wrap(styler);
    if is_wrapping(wrap) {
        Some(build_main_offset_wrap_reversed_h_row(jc))
    } else {
        Some(build_main_offset_reversed_h_row(jc))
    }
}

/// Offset query for column-reverse.
fn flex_offset_col_reverse_query(
    styler: &dyn StylerAccess,
    _axis: Axis,
) -> Option<&'static Formula> {
    let jc = justify_content_of(styler);
    let wrap = parent_flex_wrap(styler);
    if is_wrapping(wrap) {
        Some(build_main_offset_wrap_reversed_v_col(jc))
    } else {
        Some(build_main_offset_reversed_v_col(jc))
    }
}

// ============================================================================
// Prefix-sum offset batches (O(n) per container, replacing O(n²) per-item
// `aggregate!(Sum/Count, OrderedPrevSiblings, ...)`).
//
// A flex item's main offset is built from two prefix quantities over its
// preceding (ordered, non-excluded) siblings: the sum of their main margin-box
// sizes, and their count (for inter-item gaps). Computed per item via
// `aggregate!(... OrderedPrevSiblings ...)`, each is O(i), making a container
// O(n²). These imperative batches compute the whole prefix sequence for a
// container in one O(n) left-to-right pass, cached once per container; each
// item then reads its value in O(1). The surrounding justify-content / spacing
// math is unchanged — only the prefix sub-expressions are linearized.
// ============================================================================

/// Per item, the sum of preceding ordered siblings' main margin-box sizes
/// (matches `aggregate!(Sum, OrderedPrevSiblings, flex_item_main_query, axis)`).
fn flex_prefix_main_impl(
    axis: Axis,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    let children = parent.related_iter(MultiRelationship::OrderedChildren);
    let mut out = Vec::with_capacity(children.len());
    let mut running = Subpixel::ZERO;
    for child in &children {
        out.push((child.node_id(), running));
        if let Some(formula) = flex_item_main_query(child.as_ref(), axis)
            && let Some(size) = resolve(formula, child.node_id(), child.as_ref())
        {
            running += size;
        }
    }
    Some(out)
}

/// Horizontal main-axis prefix-sum batch.
fn flex_prefix_main_h(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_prefix_main_impl(Axis::Horizontal, styler, resolve)
}

/// Vertical main-axis prefix-sum batch.
fn flex_prefix_main_v(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    flex_prefix_main_impl(Axis::Vertical, styler, resolve)
}

/// Per item, the count of preceding non-excluded ordered siblings, as
/// `Subpixel::raw(count)` (matches `aggregate!(Count, OrderedPrevSiblings,
/// always_query)`, where `Count` yields `Subpixel::raw(len)`).
fn flex_prefix_count(
    _node: NodeId,
    styler: &dyn StylerAccess,
    _resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    let children = parent.related_iter(MultiRelationship::OrderedChildren);
    let mut out = Vec::with_capacity(children.len());
    let mut count: i32 = 0;
    for child in &children {
        out.push((child.node_id(), Subpixel::raw(count)));
        if always_query(child.as_ref()).is_some() {
            count += 1;
        }
    }
    Some(out)
}

// ============================================================================
// Main-axis auto margin offset formulas
// ============================================================================

/// Main-axis offset for items with auto margins (row = horizontal main).
///
/// offset = sum(prev_main) + sum(prev_auto_margins) + start_auto_margin + prev_count * gap
///
/// `start_auto`: whether this item's margin-left is auto.
fn build_main_auto_margin_offset_h_row(start_auto: bool) -> &'static Formula {
    // per_auto = max(0, free) / max(1, total_auto_count)
    macro_rules! per_auto_h {
        () => {
            div!(
                max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                max!(
                    related_val!(
                        Parent,
                        aggregate!(Sum, OrderedChildren, flex_auto_margin_count_row_query)
                    ),
                    constant!(Subpixel::raw(1))
                )
            )
        };
    }

    if start_auto {
        // Include this item's start auto margin in offset
        add!(
            imperative!(flex_prefix_main_h),
            aggregate!(Sum, OrderedPrevSiblings, flex_item_auto_margin_row_query),
            per_auto_h!(),
            mul!(
                imperative!(flex_prefix_count),
                related_val!(Parent, css_prop!(ColumnGap))
            )
        )
    } else {
        // margin-right only auto: no start margin offset, but prev siblings may have auto margins
        add!(
            imperative!(flex_prefix_main_h),
            aggregate!(Sum, OrderedPrevSiblings, flex_item_auto_margin_row_query),
            mul!(
                imperative!(flex_prefix_count),
                related_val!(Parent, css_prop!(ColumnGap))
            )
        )
    }
}

/// Main-axis offset for items with auto margins (column = vertical main).
fn build_main_auto_margin_offset_v_col(start_auto: bool) -> &'static Formula {
    macro_rules! per_auto_v {
        () => {
            div!(
                max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                max!(
                    related_val!(
                        Parent,
                        aggregate!(Sum, OrderedChildren, flex_auto_margin_count_col_query)
                    ),
                    constant!(Subpixel::raw(1))
                )
            )
        };
    }

    if start_auto {
        add!(
            imperative!(flex_prefix_main_v),
            aggregate!(Sum, OrderedPrevSiblings, flex_item_auto_margin_col_query),
            per_auto_v!(),
            mul!(
                imperative!(flex_prefix_count),
                related_val!(Parent, css_prop!(RowGap))
            )
        )
    } else {
        add!(
            imperative!(flex_prefix_main_v),
            aggregate!(Sum, OrderedPrevSiblings, flex_item_auto_margin_col_query),
            mul!(
                imperative!(flex_prefix_count),
                related_val!(Parent, css_prop!(RowGap))
            )
        )
    }
}

// ============================================================================
// Normal main-axis offset formulas (row = horizontal main)
// ============================================================================

/// Build main-axis offset for row direction based on justify-content.
///
/// base = sum(prev_siblings' main sizes) + prev_count * gap
/// Then add justify-content spacing.
fn build_main_offset_normal_h_row(jc: JustifyMode) -> &'static Formula {
    // Shared sub-formulas as inline macro calls (each produces a distinct static).
    // Add this item's start margin to position the border-box correctly.
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            // offset = margin_left + prev_sizes + prev_count * gap
            add!(
                css_prop!(MarginLeft),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                )
            )
        }
        JustifyMode::FlexEnd => {
            // offset = margin_left + justify_free + prev_sizes + prev_count * gap
            add!(
                css_prop!(MarginLeft),
                max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                )
            )
        }
        JustifyMode::Center => {
            add!(
                css_prop!(MarginLeft),
                div!(
                    max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                ),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                )
            )
        }
        JustifyMode::SpaceBetween => {
            // per_gap = free / max(1, count - 1)
            // offset = margin_left + prev_sizes + prev_count * (gap + per_gap)
            add!(
                css_prop!(MarginLeft),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(
                                    related_val!(
                                        Parent,
                                        aggregate!(Count, OrderedChildren, always_query)
                                    ),
                                    constant!(Subpixel::raw(1))
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            // per_gap = free / max(1, count)
            // start = per_gap / 2
            // offset = margin_left + start + prev_sizes + prev_count * (gap + per_gap)
            add!(
                css_prop!(MarginLeft),
                div!(
                    div!(
                        max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                        max!(
                            related_val!(Parent, aggregate!(Count, OrderedChildren, always_query)),
                            constant!(Subpixel::raw(1))
                        )
                    ),
                    constant!(Subpixel::raw(2))
                ),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                            max!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            // per_gap = free / max(1, count + 1)
            // start = per_gap (one gap before first item)
            // offset = margin_left + (prev_count + 1) * per_gap + prev_sizes + prev_count * gap
            add!(
                css_prop!(MarginLeft),
                mul!(
                    add!(imperative!(flex_prefix_count), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            ),
                            constant!(Subpixel::raw(1))
                        )
                    )
                ),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                )
            )
        }
    }
}

// ============================================================================
// Normal main-axis offset formulas (column = vertical main)
// ============================================================================

fn build_main_offset_normal_v_col(jc: JustifyMode) -> &'static Formula {
    // Add this item's start margin to position the border-box correctly.
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            add!(
                css_prop!(MarginTop),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                )
            )
        }
        JustifyMode::FlexEnd => {
            add!(
                css_prop!(MarginTop),
                max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                )
            )
        }
        JustifyMode::Center => {
            add!(
                css_prop!(MarginTop),
                div!(
                    max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                ),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                )
            )
        }
        JustifyMode::SpaceBetween => {
            add!(
                css_prop!(MarginTop),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(
                                    related_val!(
                                        Parent,
                                        aggregate!(Count, OrderedChildren, always_query)
                                    ),
                                    constant!(Subpixel::raw(1))
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            add!(
                css_prop!(MarginTop),
                div!(
                    div!(
                        max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                        max!(
                            related_val!(Parent, aggregate!(Count, OrderedChildren, always_query)),
                            constant!(Subpixel::raw(1))
                        )
                    ),
                    constant!(Subpixel::raw(2))
                ),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                            max!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            add!(
                css_prop!(MarginTop),
                mul!(
                    add!(imperative!(flex_prefix_count), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            ),
                            constant!(Subpixel::raw(1))
                        )
                    )
                ),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                )
            )
        }
    }
}

// ============================================================================
// Wrap main-axis offset formulas
// ============================================================================

// Per-line free space macros for justify-content with wrapping.
// These compute free_space = parent_content - line_sum(item_sizes) - line_gaps,
// scoped to the current line via line_item_aggregate.

/// Per-line free space for row-direction wrapping.
macro_rules! justify_free_wrap_h_row {
    () => {
        sub!(
            sub!(
                related!(Parent, size_query, Axis::Horizontal),
                related_val!(Parent, css_prop!(PaddingLeft)),
                related_val!(Parent, css_prop!(PaddingRight)),
                related_val!(Parent, css_prop!(BorderLeftWidth)),
                related_val!(Parent, css_prop!(BorderRightWidth))
            ),
            line_item_aggregate!(
                agg: Sum,
                rel: OrderedChildren,
                query: {
                    fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                        flex_item_main_query(sty, Axis::Horizontal)
                    }
                    q as QueryFn
                },
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            ),
            mul!(
                related_val!(Parent, css_prop!(ColumnGap)),
                max!(
                    sub!(
                        line_item_aggregate!(
                            agg: Count,
                            rel: OrderedChildren,
                            query: always_query,
                            item_main_size: lbp_item_main_size!(Row),
                            available_main: lbp_available_main!(Row),
                            gap: lbp_main_gap!(Row),
                        ),
                        constant!(Subpixel::raw(1))
                    ),
                    constant!(Subpixel::ZERO)
                )
            )
        )
    };
}

/// Per-line free space for column-direction wrapping.
macro_rules! justify_free_wrap_v_col {
    () => {
        sub!(
            sub!(
                related!(Parent, size_query, Axis::Vertical),
                related_val!(Parent, css_prop!(PaddingTop)),
                related_val!(Parent, css_prop!(PaddingBottom)),
                related_val!(Parent, css_prop!(BorderTopWidth)),
                related_val!(Parent, css_prop!(BorderBottomWidth))
            ),
            line_item_aggregate!(
                agg: Sum,
                rel: OrderedChildren,
                query: {
                    fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                        flex_item_main_query(sty, Axis::Vertical)
                    }
                    q as QueryFn
                },
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            ),
            mul!(
                related_val!(Parent, css_prop!(RowGap)),
                max!(
                    sub!(
                        line_item_aggregate!(
                            agg: Count,
                            rel: OrderedChildren,
                            query: always_query,
                            item_main_size: lbp_item_main_size!(Column),
                            available_main: lbp_available_main!(Column),
                            gap: lbp_main_gap!(Column),
                        ),
                        constant!(Subpixel::raw(1))
                    ),
                    constant!(Subpixel::ZERO)
                )
            )
        )
    };
}

/// Build main-axis offset for row direction with wrapping.
/// Uses LineItemAggregate to only sum same-line prev siblings.
/// Supports all justify-content modes with per-line free space.
fn build_main_offset_wrap_h_row(jc: JustifyMode) -> &'static Formula {
    // Shared sub-expressions as macros (line-scoped versions of the nowrap formulas).
    macro_rules! prev_sum {
        () => {
            line_item_aggregate!(
                agg: Sum,
                rel: OrderedPrevSiblings,
                query: {
                    fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                        flex_item_main_query(sty, Axis::Horizontal)
                    }
                    q as QueryFn
                },
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            )
        };
    }
    macro_rules! prev_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedPrevSiblings,
                query: always_query,
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            )
        };
    }
    macro_rules! line_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedChildren,
                query: always_query,
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            )
        };
    }

    // Add this item's start margin to position the border-box correctly.
    // prev_sum aggregates margin-box sizes, so we need to add our margin-left.
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            add!(
                css_prop!(MarginLeft),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap)))
            )
        }
        JustifyMode::FlexEnd => {
            add!(
                css_prop!(MarginLeft),
                max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap)))
            )
        }
        JustifyMode::Center => {
            add!(
                css_prop!(MarginLeft),
                div!(
                    max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                ),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap)))
            )
        }
        JustifyMode::SpaceBetween => {
            add!(
                css_prop!(MarginLeft),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(line_count!(), constant!(Subpixel::raw(1))),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            add!(
                css_prop!(MarginLeft),
                div!(
                    div!(
                        max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                        max!(line_count!(), constant!(Subpixel::raw(1)))
                    ),
                    constant!(Subpixel::raw(2))
                ),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                            max!(line_count!(), constant!(Subpixel::raw(1)))
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            add!(
                css_prop!(MarginLeft),
                mul!(
                    add!(prev_count!(), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(line_count!(), constant!(Subpixel::raw(1))),
                            constant!(Subpixel::raw(1))
                        )
                    )
                ),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap)))
            )
        }
    }
}

/// Build main-axis offset for column direction with wrapping.
/// Supports all justify-content modes with per-line free space.
fn build_main_offset_wrap_v_col(jc: JustifyMode) -> &'static Formula {
    macro_rules! prev_sum {
        () => {
            line_item_aggregate!(
                agg: Sum,
                rel: OrderedPrevSiblings,
                query: {
                    fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                        flex_item_main_query(sty, Axis::Vertical)
                    }
                    q as QueryFn
                },
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            )
        };
    }
    macro_rules! prev_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedPrevSiblings,
                query: always_query,
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            )
        };
    }
    macro_rules! line_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedChildren,
                query: always_query,
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            )
        };
    }

    // Add this item's start margin to position the border-box correctly.
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            add!(
                css_prop!(MarginTop),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap)))
            )
        }
        JustifyMode::FlexEnd => {
            add!(
                css_prop!(MarginTop),
                max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap)))
            )
        }
        JustifyMode::Center => {
            add!(
                css_prop!(MarginTop),
                div!(
                    max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                ),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap)))
            )
        }
        JustifyMode::SpaceBetween => {
            add!(
                css_prop!(MarginTop),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(line_count!(), constant!(Subpixel::raw(1))),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            add!(
                css_prop!(MarginTop),
                div!(
                    div!(
                        max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                        max!(line_count!(), constant!(Subpixel::raw(1)))
                    ),
                    constant!(Subpixel::raw(2))
                ),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                            max!(line_count!(), constant!(Subpixel::raw(1)))
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            add!(
                css_prop!(MarginTop),
                mul!(
                    add!(prev_count!(), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(line_count!(), constant!(Subpixel::raw(1))),
                            constant!(Subpixel::raw(1))
                        )
                    )
                ),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap)))
            )
        }
    }
}

// ============================================================================
// Wrap + reversed main-axis offset formulas
// ============================================================================

/// Build main-axis offset for row-reverse with wrapping.
/// Combines the wrap pattern (line_item_aggregate) with the reversed pattern
/// (content_size - self_size - prev_sum - gaps - justify_adjust).
/// Supports all justify-content modes with per-line free space.
fn build_main_offset_wrap_reversed_h_row(jc: JustifyMode) -> &'static Formula {
    macro_rules! content_h {
        () => {
            &PARENT_CONTENT_MAIN_H
        };
    }
    macro_rules! prev_sum {
        () => {
            line_item_aggregate!(
                agg: Sum,
                rel: OrderedPrevSiblings,
                query: {
                    fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                        flex_item_main_query(sty, Axis::Horizontal)
                    }
                    q as QueryFn
                },
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            )
        };
    }
    macro_rules! prev_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedPrevSiblings,
                query: always_query,
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            )
        };
    }
    macro_rules! line_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedChildren,
                query: always_query,
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            )
        };
    }

    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            sub!(
                content_h!(),
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap)))
            )
        }
        JustifyMode::FlexEnd => {
            sub!(
                content_h!(),
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap))),
                max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO))
            )
        }
        JustifyMode::Center => {
            sub!(
                content_h!(),
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap))),
                div!(
                    max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceBetween => {
            sub!(
                content_h!(),
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(line_count!(), constant!(Subpixel::raw(1))),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            sub!(
                content_h!(),
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                            max!(line_count!(), constant!(Subpixel::raw(1)))
                        )
                    )
                ),
                div!(
                    div!(
                        max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                        max!(line_count!(), constant!(Subpixel::raw(1)))
                    ),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            sub!(
                content_h!(),
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(ColumnGap))),
                mul!(
                    add!(prev_count!(), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_wrap_h_row!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(line_count!(), constant!(Subpixel::raw(1))),
                            constant!(Subpixel::raw(1))
                        )
                    )
                )
            )
        }
    }
}

/// Build main-axis offset for column-reverse with wrapping.
/// Supports all justify-content modes with per-line free space.
fn build_main_offset_wrap_reversed_v_col(jc: JustifyMode) -> &'static Formula {
    macro_rules! content_v {
        () => {
            &PARENT_CONTENT_MAIN_V
        };
    }
    macro_rules! prev_sum {
        () => {
            line_item_aggregate!(
                agg: Sum,
                rel: OrderedPrevSiblings,
                query: {
                    fn q(sty: &dyn StylerAccess) -> Option<&'static Formula> {
                        flex_item_main_query(sty, Axis::Vertical)
                    }
                    q as QueryFn
                },
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            )
        };
    }
    macro_rules! prev_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedPrevSiblings,
                query: always_query,
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            )
        };
    }
    macro_rules! line_count {
        () => {
            line_item_aggregate!(
                agg: Count,
                rel: OrderedChildren,
                query: always_query,
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            )
        };
    }

    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            sub!(
                content_v!(),
                related!(Self_, flex_item_main_query, Axis::Vertical),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap)))
            )
        }
        JustifyMode::FlexEnd => {
            sub!(
                content_v!(),
                related!(Self_, flex_item_main_query, Axis::Vertical),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap))),
                max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO))
            )
        }
        JustifyMode::Center => {
            sub!(
                content_v!(),
                related!(Self_, flex_item_main_query, Axis::Vertical),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap))),
                div!(
                    max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceBetween => {
            sub!(
                content_v!(),
                related!(Self_, flex_item_main_query, Axis::Vertical),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(line_count!(), constant!(Subpixel::raw(1))),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            sub!(
                content_v!(),
                related!(Self_, flex_item_main_query, Axis::Vertical),
                prev_sum!(),
                mul!(
                    prev_count!(),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                            max!(line_count!(), constant!(Subpixel::raw(1)))
                        )
                    )
                ),
                div!(
                    div!(
                        max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                        max!(line_count!(), constant!(Subpixel::raw(1)))
                    ),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            sub!(
                content_v!(),
                related!(Self_, flex_item_main_query, Axis::Vertical),
                prev_sum!(),
                mul!(prev_count!(), related_val!(Parent, css_prop!(RowGap))),
                mul!(
                    add!(prev_count!(), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_wrap_v_col!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(line_count!(), constant!(Subpixel::raw(1))),
                            constant!(Subpixel::raw(1))
                        )
                    )
                )
            )
        }
    }
}

// ============================================================================
// Reversed main-axis offset formulas
// ============================================================================

/// Reversed row: items pack from the right edge.
/// offset = parent_content - my_size - sum(prev_siblings' sizes) - prev_count * gap - justify_offset
///
/// In reverse layout the first DOM child is placed at the far end. Its offset
/// depends on the items that precede it in DOM order (which appear visually
/// after it). Hence we aggregate over `OrderedPrevSiblings`, not `NextSiblings`.
fn build_main_offset_reversed_h_row(jc: JustifyMode) -> &'static Formula {
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                )
            )
        }
        JustifyMode::FlexEnd => {
            sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                ),
                max!(justify_free_h_row!(), constant!(Subpixel::ZERO))
            )
        }
        JustifyMode::Center => {
            sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                ),
                div!(
                    max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceBetween => {
            sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(
                                    related_val!(
                                        Parent,
                                        aggregate!(Count, OrderedChildren, always_query)
                                    ),
                                    constant!(Subpixel::raw(1))
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(ColumnGap)),
                        div!(
                            max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                            max!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                ),
                div!(
                    div!(
                        max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                        max!(
                            related_val!(Parent, aggregate!(Count, OrderedChildren, always_query)),
                            constant!(Subpixel::raw(1))
                        )
                    ),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_main_query, Axis::Horizontal),
                imperative!(flex_prefix_main_h),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(ColumnGap))
                ),
                mul!(
                    add!(imperative!(flex_prefix_count), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_h_row!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            ),
                            constant!(Subpixel::raw(1))
                        )
                    )
                )
            )
        }
    }
}

/// Reversed column: items pack from the bottom edge.
/// Uses `OrderedPrevSiblings` (see `build_main_offset_reversed_h_row` for rationale).
fn build_main_offset_reversed_v_col(jc: JustifyMode) -> &'static Formula {
    match jc {
        JustifyMode::FlexStart | JustifyMode::Stretch => {
            sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_main_query, Axis::Vertical),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                )
            )
        }
        JustifyMode::FlexEnd => {
            sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_main_query, Axis::Vertical),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                ),
                max!(justify_free_v_col!(), constant!(Subpixel::ZERO))
            )
        }
        JustifyMode::Center => {
            sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_main_query, Axis::Vertical),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                ),
                div!(
                    max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceBetween => {
            sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_main_query, Axis::Vertical),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                            max!(
                                sub!(
                                    related_val!(
                                        Parent,
                                        aggregate!(Count, OrderedChildren, always_query)
                                    ),
                                    constant!(Subpixel::raw(1))
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                )
            )
        }
        JustifyMode::SpaceAround => {
            sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_main_query, Axis::Vertical),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    add!(
                        related_val!(Parent, css_prop!(RowGap)),
                        div!(
                            max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                            max!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            )
                        )
                    )
                ),
                div!(
                    div!(
                        max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                        max!(
                            related_val!(Parent, aggregate!(Count, OrderedChildren, always_query)),
                            constant!(Subpixel::raw(1))
                        )
                    ),
                    constant!(Subpixel::raw(2))
                )
            )
        }
        JustifyMode::SpaceEvenly => {
            sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_main_query, Axis::Vertical),
                imperative!(flex_prefix_main_v),
                mul!(
                    imperative!(flex_prefix_count),
                    related_val!(Parent, css_prop!(RowGap))
                ),
                mul!(
                    add!(imperative!(flex_prefix_count), constant!(Subpixel::raw(1))),
                    div!(
                        max!(justify_free_v_col!(), constant!(Subpixel::ZERO)),
                        max!(
                            add!(
                                related_val!(
                                    Parent,
                                    aggregate!(Count, OrderedChildren, always_query)
                                ),
                                constant!(Subpixel::raw(1))
                            ),
                            constant!(Subpixel::raw(1))
                        )
                    )
                )
            )
        }
    }
}

// ============================================================================
// Cross-axis offset
// ============================================================================

/// Cross-axis offset for a flex item. Dispatches via query for alignment.
/// For wrapping containers, also adds the sum of previous lines' cross sizes.
fn flex_cross_offset(parent_direction: FlexDirection, axis: Axis) -> &'static Formula {
    // Dispatch through a query that checks wrap at runtime.
    match (parent_direction, axis) {
        // Row direction → cross axis is vertical
        (FlexDirection::Row | FlexDirection::RowReverse, Axis::Vertical) => {
            related!(Self_, flex_cross_offset_row_query, Axis::Vertical)
        }
        // Column direction → cross axis is horizontal
        (FlexDirection::Column | FlexDirection::ColumnReverse, Axis::Horizontal) => {
            related!(Self_, flex_cross_offset_col_query, Axis::Horizontal)
        }
        _ => unreachable!("flex_cross_offset called on main axis"),
    }
}

/// Cross-offset query for row containers (cross = vertical).
fn flex_cross_offset_row_query(styler: &dyn StylerAccess, _axis: Axis) -> Option<&'static Formula> {
    // Per CSS Flexbox §8.1: auto margins on the cross axis are resolved
    // before alignment via align-self.
    let mt_auto = is_margin_auto(styler, &PropertyId::MarginTop);
    let mb_auto = is_margin_auto(styler, &PropertyId::MarginBottom);
    if mt_auto || mb_auto {
        return Some(build_cross_auto_margin_offset(
            mt_auto,
            mb_auto,
            Axis::Vertical,
        ));
    }

    let wrap = parent_flex_wrap(styler);
    let alignment = effective_cross_alignment(styler);
    let reverse = wrap == FlexWrap::WrapReverse;

    if is_wrapping(wrap) {
        let ac = align_content_of_parent(styler);
        Some(build_cross_offset_wrap_row(alignment, ac, reverse))
    } else {
        Some(build_cross_offset_nowrap(alignment, Axis::Vertical))
    }
}

/// Cross-offset query for column containers (cross = horizontal).
fn flex_cross_offset_col_query(styler: &dyn StylerAccess, _axis: Axis) -> Option<&'static Formula> {
    // Per CSS Flexbox §8.1: auto margins on the cross axis.
    let ml_auto = is_margin_auto(styler, &PropertyId::MarginLeft);
    let mr_auto = is_margin_auto(styler, &PropertyId::MarginRight);
    if ml_auto || mr_auto {
        return Some(build_cross_auto_margin_offset(
            ml_auto,
            mr_auto,
            Axis::Horizontal,
        ));
    }

    let wrap = parent_flex_wrap(styler);
    let alignment = effective_cross_alignment(styler);
    let reverse = wrap == FlexWrap::WrapReverse;

    if is_wrapping(wrap) {
        let ac = align_content_of_parent(styler);
        Some(build_cross_offset_wrap_col(alignment, ac, reverse))
    } else {
        Some(build_cross_offset_nowrap(alignment, Axis::Horizontal))
    }
}

/// Cross-axis offset when the item has auto margins on the cross axis.
///
/// Per CSS Flexbox §8.1, auto cross margins absorb free cross-space
/// before align-self is applied.
///
/// - Both auto: center → `(cross_content - item_cross) / 2`
/// - Start auto only: push to end → `cross_content - item_cross`
/// - End auto only: stays at start → `0`
fn build_cross_auto_margin_offset(
    start_auto: bool,
    end_auto: bool,
    axis: Axis,
) -> &'static Formula {
    match (start_auto, end_auto, axis) {
        // Both auto → center
        (true, true, Axis::Vertical) => div!(
            sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_cross_query, Axis::Vertical)
            ),
            constant!(Subpixel::raw(2))
        ),
        (true, true, Axis::Horizontal) => div!(
            sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_cross_query, Axis::Horizontal)
            ),
            constant!(Subpixel::raw(2))
        ),
        // Only start auto → push to end
        (true, false, Axis::Vertical) => sub!(
            sub!(
                related!(Parent, size_query, Axis::Vertical),
                related_val!(Parent, css_prop!(PaddingTop)),
                related_val!(Parent, css_prop!(PaddingBottom)),
                related_val!(Parent, css_prop!(BorderTopWidth)),
                related_val!(Parent, css_prop!(BorderBottomWidth))
            ),
            related!(Self_, flex_item_cross_query, Axis::Vertical)
        ),
        (true, false, Axis::Horizontal) => sub!(
            sub!(
                related!(Parent, size_query, Axis::Horizontal),
                related_val!(Parent, css_prop!(PaddingLeft)),
                related_val!(Parent, css_prop!(PaddingRight)),
                related_val!(Parent, css_prop!(BorderLeftWidth)),
                related_val!(Parent, css_prop!(BorderRightWidth))
            ),
            related!(Self_, flex_item_cross_query, Axis::Horizontal)
        ),
        // Only end auto → stays at start
        (false, true, _) => constant!(Subpixel::ZERO),
        // Neither auto → shouldn't be called, but return 0
        (false, false, _) => constant!(Subpixel::ZERO),
    }
}

/// Cross-axis offset for nowrap containers.
/// Alignment is relative to the full container cross content size.
fn build_cross_offset_nowrap(alignment: CrossAlign, axis: Axis) -> &'static Formula {
    match alignment {
        CrossAlign::FlexStart | CrossAlign::Stretch => constant!(Subpixel::ZERO),
        CrossAlign::FlexEnd => match axis {
            Axis::Horizontal => sub!(
                &PARENT_CONTENT_MAIN_H,
                related!(Self_, flex_item_cross_query, Axis::Horizontal)
            ),
            Axis::Vertical => sub!(
                &PARENT_CONTENT_MAIN_V,
                related!(Self_, flex_item_cross_query, Axis::Vertical)
            ),
        },
        CrossAlign::Center => match axis {
            Axis::Horizontal => div!(
                sub!(
                    sub!(
                        related!(Parent, size_query, Axis::Horizontal),
                        related_val!(Parent, css_prop!(PaddingLeft)),
                        related_val!(Parent, css_prop!(PaddingRight)),
                        related_val!(Parent, css_prop!(BorderLeftWidth)),
                        related_val!(Parent, css_prop!(BorderRightWidth))
                    ),
                    related!(Self_, flex_item_cross_query, Axis::Horizontal)
                ),
                constant!(Subpixel::raw(2))
            ),
            Axis::Vertical => div!(
                sub!(
                    sub!(
                        related!(Parent, size_query, Axis::Vertical),
                        related_val!(Parent, css_prop!(PaddingTop)),
                        related_val!(Parent, css_prop!(PaddingBottom)),
                        related_val!(Parent, css_prop!(BorderTopWidth)),
                        related_val!(Parent, css_prop!(BorderBottomWidth))
                    ),
                    related!(Self_, flex_item_cross_query, Axis::Vertical)
                ),
                constant!(Subpixel::raw(2))
            ),
        },
        // Baseline alignment: offset = max_baseline - my_baseline
        // All items on the line are shifted so their baselines align.
        // The max baseline must be computed over the parent's OrderedChildren
        // (siblings), not the current item's children.
        CrossAlign::Baseline => match axis {
            Axis::Horizontal => sub!(
                related!(Parent, max_baseline_query, Axis::Horizontal),
                related!(Self_, flex_item_baseline_query, Axis::Horizontal)
            ),
            Axis::Vertical => sub!(
                related!(Parent, max_baseline_query, Axis::Vertical),
                related!(Self_, flex_item_baseline_query, Axis::Vertical)
            ),
        },
    }
}

/// Cross-axis offset for wrapping row containers (cross = vertical).
///
/// offset = sum of previous lines' max cross sizes + cross gaps
///        + within-line alignment offset
///        + align-content stretch adjustment.
fn build_cross_offset_wrap_row(
    alignment: CrossAlign,
    ac: AlignContentMode,
    reverse: bool,
) -> &'static Formula {
    // These must be macros (not `let` bindings) because they produce
    // `&'static Formula` via macros that create `static` items.
    macro_rules! line_position {
        () => {
            prev_lines_aggregate!(
                line_agg: Sum,
                within_line_agg: Max,
                item_main_size: lbp_item_main_size!(Row),
                item_value: lbp_cross_query!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
                line_gap: lbp_cross_gap!(Row),
            )
        };
    }

    macro_rules! my_line_cross {
        () => {
            line_item_aggregate!(
                agg: Max,
                rel: OrderedChildren,
                query: lbp_cross_query!(Row),
                item_main_size: lbp_item_main_size!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
            )
        };
    }

    // Helper macros for align-content distribution (shared across all modes).
    // These must be macros because they produce `&'static Formula`.

    /// Number of previous lines (raw count, no gap contribution).
    macro_rules! prev_line_count {
        () => {
            prev_lines_aggregate!(
                line_agg: Count,
                within_line_agg: Max,
                item_main_size: lbp_item_main_size!(Row),
                item_value: lbp_cross_query!(Row),
                available_main: lbp_available_main!(Row),
                gap: lbp_main_gap!(Row),
                line_gap: constant!(Subpixel::ZERO),
            )
        };
    }

    /// Total number of lines (raw count), resolved on parent.
    macro_rules! total_line_count {
        () => {
            related_val!(
                Parent,
                line_aggregate!(
                    line_agg: Count,
                    within_line_agg: Max,
                    item_main_size: lbp_item_main_size!(Row),
                    item_value: lbp_cross_query!(Row),
                    available_main: lbp_available_main!(Row),
                    gap: lbp_main_gap!(Row),
                    line_gap: constant!(Subpixel::ZERO),
                )
            )
        };
    }

    /// Sum of all lines' max cross sizes (no gaps).
    macro_rules! total_lines_cross {
        () => {
            related_val!(
                Parent,
                line_aggregate!(
                    line_agg: Sum,
                    within_line_agg: Max,
                    item_main_size: lbp_item_main_size!(Row),
                    item_value: lbp_cross_query!(Row),
                    available_main: lbp_available_main!(Row),
                    gap: lbp_main_gap!(Row),
                    line_gap: constant!(Subpixel::ZERO),
                )
            )
        };
    }

    /// Parent cross content size (vertical for row containers).
    macro_rules! cross_content {
        () => {
            sub!(
                related!(Parent, size_query, Axis::Vertical),
                related_val!(Parent, css_prop!(PaddingTop)),
                related_val!(Parent, css_prop!(PaddingBottom)),
                related_val!(Parent, css_prop!(BorderTopWidth)),
                related_val!(Parent, css_prop!(BorderBottomWidth))
            )
        };
    }

    /// free_cross = max(0, cross_content - total_lines_cross - (line_count - 1) * cross_gap)
    macro_rules! free_cross {
        () => {
            max!(
                sub!(
                    cross_content!(),
                    total_lines_cross!(),
                    mul!(
                        max!(
                            sub!(total_line_count!(), constant!(Subpixel::raw(1))),
                            constant!(Subpixel::ZERO)
                        ),
                        related_val!(Parent, css_prop!(RowGap))
                    )
                ),
                constant!(Subpixel::ZERO)
            )
        };
    }

    // Align-content offset formulas for each mode.
    // These must be separate macros (not a match on runtime `ac`) because
    // the formula macros create `static` items.

    macro_rules! ac_stretch {
        () => {
            mul!(
                prev_line_count!(),
                div!(
                    free_cross!(),
                    max!(total_line_count!(), constant!(Subpixel::raw(1)))
                )
            )
        };
    }

    macro_rules! ac_flex_end {
        () => {
            free_cross!()
        };
    }

    macro_rules! ac_center {
        () => {
            div!(free_cross!(), constant!(Subpixel::raw(2)))
        };
    }

    macro_rules! ac_space_between {
        () => {
            mul!(
                prev_line_count!(),
                div!(
                    free_cross!(),
                    max!(
                        sub!(total_line_count!(), constant!(Subpixel::raw(1))),
                        constant!(Subpixel::raw(1))
                    )
                )
            )
        };
    }

    macro_rules! ac_space_around {
        () => {
            mul!(
                add!(
                    mul!(prev_line_count!(), constant!(Subpixel::raw(2))),
                    constant!(Subpixel::raw(1))
                ),
                div!(
                    free_cross!(),
                    mul!(total_line_count!(), constant!(Subpixel::raw(2)))
                )
            )
        };
    }

    macro_rules! ac_space_evenly {
        () => {
            mul!(
                add!(prev_line_count!(), constant!(Subpixel::raw(1))),
                div!(
                    free_cross!(),
                    add!(total_line_count!(), constant!(Subpixel::raw(1)))
                )
            )
        };
    }

    // Within-line alignment offset macros (from align-items / align-self).
    macro_rules! wl_flex_end {
        () => {
            sub!(
                my_line_cross!(),
                related!(Self_, flex_item_cross_query, Axis::Vertical)
            )
        };
    }

    macro_rules! wl_center {
        () => {
            div!(
                sub!(
                    my_line_cross!(),
                    related!(Self_, flex_item_cross_query, Axis::Vertical)
                ),
                constant!(Subpixel::raw(2))
            )
        };
    }

    macro_rules! wl_baseline {
        () => {
            sub!(
                line_item_aggregate!(
                    agg: Max,
                    rel: OrderedChildren,
                    query: lbp_baseline_query!(Row),
                    item_main_size: lbp_item_main_size!(Row),
                    available_main: lbp_available_main!(Row),
                    gap: lbp_main_gap!(Row),
                ),
                related!(Self_, flex_item_baseline_query, Axis::Vertical)
            )
        };
    }

    // Helper to apply wrap-reverse mirroring.
    // reverse_offset = cross_content - normal - item_cross
    macro_rules! rev {
        ($normal:expr) => {
            sub!(
                cross_content!(),
                $normal,
                related!(Self_, flex_item_cross_query, Axis::Vertical)
            )
        };
    }

    // Helper that wraps a formula in reverse if needed.
    macro_rules! maybe_rev {
        ($normal:expr) => {
            if reverse { rev!($normal) } else { $normal }
        };
    }

    // Add the item's cross-axis start margin to position the border-box correctly.
    // line_position aggregates margin-boxes, so we need to add margin-top.
    macro_rules! cross_margin {
        () => {
            css_prop!(MarginTop)
        };
    }

    // Full cartesian product: (alignment, ac) → formula.
    // Each arm must be a top-level return so the match is outside all static contexts.
    match (alignment, ac) {
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::FlexStart) => {
            maybe_rev!(add!(cross_margin!(), line_position!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::Stretch) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), ac_stretch!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), ac_flex_end!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::Center) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), ac_center!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), ac_space_between!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), ac_space_around!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), ac_space_evenly!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::FlexStart) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), wl_flex_end!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::Stretch) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_stretch!(),
                wl_flex_end!()
            ))
        }
        (CrossAlign::FlexEnd, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_flex_end!(),
                wl_flex_end!()
            ))
        }
        (CrossAlign::FlexEnd, AlignContentMode::Center) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_center!(),
                wl_flex_end!()
            ))
        }
        (CrossAlign::FlexEnd, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_between!(),
                wl_flex_end!()
            ))
        }
        (CrossAlign::FlexEnd, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_around!(),
                wl_flex_end!()
            ))
        }
        (CrossAlign::FlexEnd, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_evenly!(),
                wl_flex_end!()
            ))
        }
        (CrossAlign::Center, AlignContentMode::FlexStart) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), wl_center!()))
        }
        (CrossAlign::Center, AlignContentMode::Stretch) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_stretch!(),
                wl_center!()
            ))
        }
        (CrossAlign::Center, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_flex_end!(),
                wl_center!()
            ))
        }
        (CrossAlign::Center, AlignContentMode::Center) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_center!(),
                wl_center!()
            ))
        }
        (CrossAlign::Center, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_between!(),
                wl_center!()
            ))
        }
        (CrossAlign::Center, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_around!(),
                wl_center!()
            ))
        }
        (CrossAlign::Center, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_evenly!(),
                wl_center!()
            ))
        }
        (CrossAlign::Baseline, AlignContentMode::FlexStart) => {
            maybe_rev!(add!(cross_margin!(), line_position!(), wl_baseline!()))
        }
        (CrossAlign::Baseline, AlignContentMode::Stretch) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_stretch!(),
                wl_baseline!()
            ))
        }
        (CrossAlign::Baseline, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_flex_end!(),
                wl_baseline!()
            ))
        }
        (CrossAlign::Baseline, AlignContentMode::Center) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_center!(),
                wl_baseline!()
            ))
        }
        (CrossAlign::Baseline, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_between!(),
                wl_baseline!()
            ))
        }
        (CrossAlign::Baseline, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_around!(),
                wl_baseline!()
            ))
        }
        (CrossAlign::Baseline, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(
                cross_margin!(),
                line_position!(),
                ac_space_evenly!(),
                wl_baseline!()
            ))
        }
    }
}

/// Cross-axis offset for wrapping column containers (cross = horizontal).
///
/// offset = sum of previous lines' max cross sizes + cross gaps
///        + within-line alignment offset
///        + align-content stretch adjustment.
fn build_cross_offset_wrap_col(
    alignment: CrossAlign,
    ac: AlignContentMode,
    reverse: bool,
) -> &'static Formula {
    macro_rules! line_position {
        () => {
            prev_lines_aggregate!(
                line_agg: Sum,
                within_line_agg: Max,
                item_main_size: lbp_item_main_size!(Column),
                item_value: lbp_cross_query!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
                line_gap: lbp_cross_gap!(Column),
            )
        };
    }

    macro_rules! my_line_cross {
        () => {
            line_item_aggregate!(
                agg: Max,
                rel: OrderedChildren,
                query: lbp_cross_query!(Column),
                item_main_size: lbp_item_main_size!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
            )
        };
    }

    // Helper macros for align-content distribution (shared across all modes).

    macro_rules! prev_line_count {
        () => {
            prev_lines_aggregate!(
                line_agg: Count,
                within_line_agg: Max,
                item_main_size: lbp_item_main_size!(Column),
                item_value: lbp_cross_query!(Column),
                available_main: lbp_available_main!(Column),
                gap: lbp_main_gap!(Column),
                line_gap: constant!(Subpixel::ZERO),
            )
        };
    }

    macro_rules! total_line_count {
        () => {
            related_val!(
                Parent,
                line_aggregate!(
                    line_agg: Count,
                    within_line_agg: Max,
                    item_main_size: lbp_item_main_size!(Column),
                    item_value: lbp_cross_query!(Column),
                    available_main: lbp_available_main!(Column),
                    gap: lbp_main_gap!(Column),
                    line_gap: constant!(Subpixel::ZERO),
                )
            )
        };
    }

    macro_rules! total_lines_cross {
        () => {
            related_val!(
                Parent,
                line_aggregate!(
                    line_agg: Sum,
                    within_line_agg: Max,
                    item_main_size: lbp_item_main_size!(Column),
                    item_value: lbp_cross_query!(Column),
                    available_main: lbp_available_main!(Column),
                    gap: lbp_main_gap!(Column),
                    line_gap: constant!(Subpixel::ZERO),
                )
            )
        };
    }

    macro_rules! cross_content {
        () => {
            sub!(
                related!(Parent, size_query, Axis::Horizontal),
                related_val!(Parent, css_prop!(PaddingLeft)),
                related_val!(Parent, css_prop!(PaddingRight)),
                related_val!(Parent, css_prop!(BorderLeftWidth)),
                related_val!(Parent, css_prop!(BorderRightWidth))
            )
        };
    }

    macro_rules! free_cross {
        () => {
            max!(
                sub!(
                    cross_content!(),
                    total_lines_cross!(),
                    mul!(
                        max!(
                            sub!(total_line_count!(), constant!(Subpixel::raw(1))),
                            constant!(Subpixel::ZERO)
                        ),
                        related_val!(Parent, css_prop!(ColumnGap))
                    )
                ),
                constant!(Subpixel::ZERO)
            )
        };
    }

    macro_rules! ac_stretch {
        () => {
            mul!(
                prev_line_count!(),
                div!(
                    free_cross!(),
                    max!(total_line_count!(), constant!(Subpixel::raw(1)))
                )
            )
        };
    }

    macro_rules! ac_flex_end {
        () => {
            free_cross!()
        };
    }

    macro_rules! ac_center {
        () => {
            div!(free_cross!(), constant!(Subpixel::raw(2)))
        };
    }

    macro_rules! ac_space_between {
        () => {
            mul!(
                prev_line_count!(),
                div!(
                    free_cross!(),
                    max!(
                        sub!(total_line_count!(), constant!(Subpixel::raw(1))),
                        constant!(Subpixel::raw(1))
                    )
                )
            )
        };
    }

    macro_rules! ac_space_around {
        () => {
            mul!(
                add!(
                    mul!(prev_line_count!(), constant!(Subpixel::raw(2))),
                    constant!(Subpixel::raw(1))
                ),
                div!(
                    free_cross!(),
                    mul!(total_line_count!(), constant!(Subpixel::raw(2)))
                )
            )
        };
    }

    macro_rules! ac_space_evenly {
        () => {
            mul!(
                add!(prev_line_count!(), constant!(Subpixel::raw(1))),
                div!(
                    free_cross!(),
                    add!(total_line_count!(), constant!(Subpixel::raw(1)))
                )
            )
        };
    }

    macro_rules! wl_flex_end {
        () => {
            sub!(
                my_line_cross!(),
                related!(Self_, flex_item_cross_query, Axis::Horizontal)
            )
        };
    }

    macro_rules! wl_center {
        () => {
            div!(
                sub!(
                    my_line_cross!(),
                    related!(Self_, flex_item_cross_query, Axis::Horizontal)
                ),
                constant!(Subpixel::raw(2))
            )
        };
    }

    macro_rules! wl_baseline {
        () => {
            sub!(
                line_item_aggregate!(
                    agg: Max,
                    rel: OrderedChildren,
                    query: lbp_baseline_query!(Column),
                    item_main_size: lbp_item_main_size!(Column),
                    available_main: lbp_available_main!(Column),
                    gap: lbp_main_gap!(Column),
                ),
                related!(Self_, flex_item_baseline_query, Axis::Horizontal)
            )
        };
    }

    macro_rules! rev {
        ($normal:expr) => {
            sub!(
                cross_content!(),
                $normal,
                related!(Self_, flex_item_cross_query, Axis::Horizontal)
            )
        };
    }

    macro_rules! maybe_rev {
        ($normal:expr) => {
            if reverse { rev!($normal) } else { $normal }
        };
    }

    match (alignment, ac) {
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::FlexStart) => {
            maybe_rev!(line_position!())
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::Stretch) => {
            maybe_rev!(add!(line_position!(), ac_stretch!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(line_position!(), ac_flex_end!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::Center) => {
            maybe_rev!(add!(line_position!(), ac_center!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(line_position!(), ac_space_between!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(line_position!(), ac_space_around!()))
        }
        (CrossAlign::FlexStart | CrossAlign::Stretch, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(line_position!(), ac_space_evenly!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::FlexStart) => {
            maybe_rev!(add!(line_position!(), wl_flex_end!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::Stretch) => {
            maybe_rev!(add!(line_position!(), ac_stretch!(), wl_flex_end!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(line_position!(), ac_flex_end!(), wl_flex_end!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::Center) => {
            maybe_rev!(add!(line_position!(), ac_center!(), wl_flex_end!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(line_position!(), ac_space_between!(), wl_flex_end!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(line_position!(), ac_space_around!(), wl_flex_end!()))
        }
        (CrossAlign::FlexEnd, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(line_position!(), ac_space_evenly!(), wl_flex_end!()))
        }
        (CrossAlign::Center, AlignContentMode::FlexStart) => {
            maybe_rev!(add!(line_position!(), wl_center!()))
        }
        (CrossAlign::Center, AlignContentMode::Stretch) => {
            maybe_rev!(add!(line_position!(), ac_stretch!(), wl_center!()))
        }
        (CrossAlign::Center, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(line_position!(), ac_flex_end!(), wl_center!()))
        }
        (CrossAlign::Center, AlignContentMode::Center) => {
            maybe_rev!(add!(line_position!(), ac_center!(), wl_center!()))
        }
        (CrossAlign::Center, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(line_position!(), ac_space_between!(), wl_center!()))
        }
        (CrossAlign::Center, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(line_position!(), ac_space_around!(), wl_center!()))
        }
        (CrossAlign::Center, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(line_position!(), ac_space_evenly!(), wl_center!()))
        }
        (CrossAlign::Baseline, AlignContentMode::FlexStart) => {
            maybe_rev!(add!(line_position!(), wl_baseline!()))
        }
        (CrossAlign::Baseline, AlignContentMode::Stretch) => {
            maybe_rev!(add!(line_position!(), ac_stretch!(), wl_baseline!()))
        }
        (CrossAlign::Baseline, AlignContentMode::FlexEnd) => {
            maybe_rev!(add!(line_position!(), ac_flex_end!(), wl_baseline!()))
        }
        (CrossAlign::Baseline, AlignContentMode::Center) => {
            maybe_rev!(add!(line_position!(), ac_center!(), wl_baseline!()))
        }
        (CrossAlign::Baseline, AlignContentMode::SpaceBetween) => {
            maybe_rev!(add!(line_position!(), ac_space_between!(), wl_baseline!()))
        }
        (CrossAlign::Baseline, AlignContentMode::SpaceAround) => {
            maybe_rev!(add!(line_position!(), ac_space_around!(), wl_baseline!()))
        }
        (CrossAlign::Baseline, AlignContentMode::SpaceEvenly) => {
            maybe_rev!(add!(line_position!(), ac_space_evenly!(), wl_baseline!()))
        }
    }
}

// ============================================================================
// Content-based sizing (avoids size_query to prevent recursion)
// ============================================================================

/// Get content-based size for a node without going through size_query.
///
/// For flex containers, returns the container's auto main/cross size formula
/// so that nested flex containers correctly report their content width.
fn content_based_size(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    if styler.is_intrinsic() {
        return Some(match axis {
            Axis::Horizontal => inline_width!(),
            Axis::Vertical => inline_height!(),
        });
    }

    // If this node is itself a flex container, compute its auto size
    // using flex layout (sum of children bases + gaps) rather than
    // falling through to block sizing.
    if let Some(super::DisplayType::Flex(dir, _)) = super::DisplayType::of_element(styler) {
        return Some(flex_size(dir, axis, styler));
    }

    // For block-level elements used as flex items, the horizontal
    // content-based size is the max-content width (the width the
    // element needs to display its content without wrapping) plus
    // padding and border.  block_size() would return "fill parent",
    // which is wrong for flex-basis auto.
    match axis {
        Axis::Horizontal => Some(add!(
            max_content_width!(),
            css_prop!(PaddingLeft),
            css_prop!(PaddingRight),
            css_prop!(BorderLeftWidth),
            css_prop!(BorderRightWidth),
        )),
        Axis::Vertical => Some(super::block::block_size(styler, axis)),
    }
}

/// The content-based **border-box** auto size of a node used as a *grid item*
/// (an `auto`-track's content contribution), resolved to a value.
///
/// For a plain block item this is `block::block_size` (which already yields the
/// border box). But when the item is itself a **flex container**, sizing it via
/// `block_size` walks its flex-item children through `block_child_height_query`,
/// and each such child's main size re-enters this container's size — a cycle
/// (grid auto-row → nav's block height → ul flex-item main → nav's grid item
/// height) that the resolver breaks by returning a stale 0, collapsing the whole
/// footer subtree to no box. `flex_size` instead sums the items' *bases* (which
/// never read the container's own size), so it is acyclic; we add the
/// container's own padding + border to convert its content size to the border
/// box the grid track expects.
pub fn grid_item_content_size(
    node: NodeId,
    styler: &dyn StylerAccess,
    axis: Axis,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    if let Some(super::DisplayType::Flex(dir, _)) = super::DisplayType::of_element(styler) {
        let content = resolve(flex_size(dir, axis, styler), node, styler)?;
        let (pa, pb, ba, bb) = match axis {
            Axis::Horizontal => (
                PropertyId::PaddingLeft,
                PropertyId::PaddingRight,
                PropertyId::BorderLeftWidth,
                PropertyId::BorderRightWidth,
            ),
            Axis::Vertical => (
                PropertyId::PaddingTop,
                PropertyId::PaddingBottom,
                PropertyId::BorderTopWidth,
                PropertyId::BorderBottomWidth,
            ),
        };
        let read = |p: &PropertyId<'static>| styler.get_property(p).unwrap_or(Subpixel::ZERO);
        let extra = read(&pa) + read(&pb) + read(&ba) + read(&bb);
        return Some(content + extra);
    }
    resolve(super::block::block_size(styler, axis), node, styler)
}

/// The MIN-content analog of [`content_based_size`] — the smallest the node's
/// content can be without overflowing (text wraps to its longest word; a flex
/// container sums/maxes its items' min-content; a definite-width child keeps that
/// width). Used as the fit-content floor when capping a non-stretched flex item:
/// `min(max-content, max(min-content, available))` (CSS Sizing §5.1) — so rigid
/// content (a fixed-width child) is NOT shrunk below its min-content, while
/// wrappable text is.
fn content_based_min_size(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    if styler.is_intrinsic() {
        return Some(match axis {
            Axis::Horizontal => min_content_width!(),
            Axis::Vertical => inline_height!(),
        });
    }
    if let Some(super::DisplayType::Flex(dir, _)) = super::DisplayType::of_element(styler) {
        return Some(flex_min_content_size(dir, axis, styler));
    }
    match axis {
        Axis::Horizontal => Some(add!(
            min_content_width!(),
            css_prop!(PaddingLeft),
            css_prop!(PaddingRight),
            css_prop!(BorderLeftWidth),
            css_prop!(BorderRightWidth),
        )),
        Axis::Vertical => Some(super::block::block_size(styler, axis)),
    }
}
