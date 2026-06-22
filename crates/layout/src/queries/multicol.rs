//! CSS Multi-column layout (CSS Multi-column Level 1).
//!
//! Scope: a block container with `column-count` and/or `column-width` (or the
//! `columns` shorthand) becomes a multi-column container. Its in-flow block
//! children are distributed into equal-width columns laid left-to-right, and
//! (for the default `column-fill: balance`) the column heights are balanced so
//! the container is as short as possible.
//!
//! Architecture mirrors [`super::grid`]: the per-container balancing decision
//! (which column each child lands in, and its y within that column) is computed
//! once and memoized through the resolver's batch mechanism; per-item x/y read
//! their value in O(1). The column *width* is computed independently of the
//! children (it depends only on the container's content width, gap, and count),
//! so width — which children read to measure their own height — never cycles
//! through the balancing pass.
//!
//! Not modeled: fragmenting a single tall child across columns (each child is an
//! unbreakable atom — its full border-box height stays in one column), column
//! rules, `column-span: all`, `column-fill: auto`, and vertical margins between
//! children (fixtures keep children margin-free so border-box stacking is exact).

use lightningcss::properties::align::GapValue;
use lightningcss::properties::custom::{CustomPropertyName, Token, TokenOrValue};
use lightningcss::properties::{Property, PropertyId};
use lightningcss::values::ident::Ident;
use lightningcss::values::length::{LengthPercentage, LengthValue};
use lightningcss::values::percentage::DimensionPercentage;
use rewrite_core::{
    Axis, Formula, MultiRelationship, NodeId, SingleRelationship, StylerAccess, Subpixel,
    record_children_read,
};

use super::DisplayType;

type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;
type Styler = Box<dyn StylerAccess>;

// ===========================================================================
// Reading the multicol-defining properties (untyped Custom values)
// ===========================================================================

/// Read a multi-column Custom property's token list off `container` by name.
fn custom_tokens<'a>(
    container: &dyn StylerAccess,
    name: &str,
) -> Option<Vec<TokenOrValue<'static>>> {
    let pid = PropertyId::Custom(CustomPropertyName::Unknown(Ident(name.to_string().into())));
    match container.get_css_property(&pid)? {
        Property::Custom(custom) => Some(custom.value.0.clone()),
        _ => None,
    }
}

/// The first integer in a token list (e.g. `column-count: 3`).
fn first_int(tokens: &[TokenOrValue<'static>]) -> Option<usize> {
    tokens.iter().find_map(|t| match t {
        TokenOrValue::Token(Token::Number {
            int_value: Some(n), ..
        }) if *n >= 1 => Some(*n as usize),
        TokenOrValue::Token(Token::Number { value, .. }) if *value >= 1.0 => Some(*value as usize),
        _ => None,
    })
}

/// The first px length in a token list (e.g. `column-width: 200px`). Lengths in
/// a Custom value land either as a parsed `Length` or a raw `Dimension` token.
fn first_px(tokens: &[TokenOrValue<'static>]) -> Option<f32> {
    tokens.iter().find_map(|t| match t {
        TokenOrValue::Length(LengthValue::Px(px)) => Some(*px),
        TokenOrValue::Token(Token::Dimension { value, unit, .. }) if unit.as_ref() == "px" => {
            Some(*value)
        }
        _ => None,
    })
}

/// The container's `(column-count, column-width-px)` request, reading the
/// `column-count` / `column-width` longhands and the `columns` shorthand
/// (which may supply either or both). Either component may be absent (`auto`).
fn column_request(container: &dyn StylerAccess) -> (Option<usize>, Option<f32>) {
    let mut count = custom_tokens(container, "column-count").and_then(|t| first_int(&t));
    let mut width = custom_tokens(container, "column-width").and_then(|t| first_px(&t));
    if count.is_none() || width.is_none() {
        if let Some(shorthand) = custom_tokens(container, "columns") {
            count = count.or_else(|| first_int(&shorthand));
            width = width.or_else(|| first_px(&shorthand));
        }
    }
    (count, width)
}

/// Whether `styler` is a multi-column container: a block-level box carrying at
/// least one multicol-defining property. Gated on the per-document `has_columns`
/// flag so multicol-free pages pay nothing.
pub fn is_multicol_container(styler: &dyn StylerAccess) -> bool {
    if !styler.has_columns() || styler.is_intrinsic() {
        return false;
    }
    if !matches!(DisplayType::of_element(styler), Some(DisplayType::Block)) {
        return false;
    }
    let (count, width) = column_request(styler);
    count.is_some() || width.is_some()
}

// ===========================================================================
// Gap + used column count / width
// ===========================================================================

/// The default font-size in px, used as the `1em` fallback for a `normal`
/// `column-gap` when the container's own font-size can't be resolved.
const DEFAULT_FONT_PX: f32 = 16.0;

/// The container's column gap in px. `column-gap` is the only typed multicol
/// property; its initial value `normal` resolves to `1em` for multi-column
/// containers (CSS Multicol §6), i.e. the container's font-size.
fn column_gap_px(container: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    match container.get_css_property(&PropertyId::ColumnGap) {
        Some(Property::ColumnGap(GapValue::LengthPercentage(lp))) => {
            Subpixel::from_f32(lp_to_px(&lp, 0.0))
        }
        // `normal` (or unset) → 1em.
        _ => {
            let em = resolve(css_prop!(FontSize), container.node_id(), container)
                .filter(|s| *s > Subpixel::ZERO)
                .unwrap_or_else(|| Subpixel::from_f32(DEFAULT_FONT_PX));
            em
        }
    }
}

/// Resolve a `LengthPercentage` to px (px + percentage of `base`); other units
/// fall back to 0, matching the grid helper.
fn lp_to_px(lp: &LengthPercentage, base: f32) -> f32 {
    match lp {
        DimensionPercentage::Dimension(LengthValue::Px(px)) => *px,
        DimensionPercentage::Percentage(p) => base * p.0,
        DimensionPercentage::Dimension(_) | DimensionPercentage::Calc(_) => 0.0,
    }
}

/// The used column count for a content width `cw` and gap `g` (both px),
/// following CSS Multicol §3.4's resolution of `column-count`/`column-width`.
fn used_count(req_count: Option<usize>, req_width: Option<f32>, cw: f32, g: f32) -> usize {
    // How many columns of width `w` (plus gaps) fit in `cw`.
    let fit = |w: f32| -> usize {
        if w + g <= 0.0 {
            return 1;
        }
        (((cw + g) / (w + g)).floor() as i32).max(1) as usize
    };
    match (req_count, req_width) {
        (Some(c), None) => c.max(1),
        (None, Some(w)) => fit(w),
        (Some(c), Some(w)) => c.max(1).min(fit(w)).max(1),
        (None, None) => 1,
    }
}

/// The (equal) used column width in px: `(content − (count−1)·gap) / count`.
fn used_width(cw: f32, g: f32, count: usize) -> f32 {
    if count == 0 {
        return cw;
    }
    ((cw - (count as f32 - 1.0) * g) / count as f32).max(0.0)
}

/// The container's content (border-box minus padding/border) width.
fn container_content_width(container: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    super::size::content_size_query(container, Axis::Horizontal)
        .and_then(|f| resolve(f, container.node_id(), container))
        .unwrap_or(Subpixel::ZERO)
}

/// The resolved `(column_width, gap, count)` for a container — children read the
/// width to size themselves, so this MUST NOT depend on any child (it reads only
/// the container's content width, gap, and column request).
fn column_metrics(
    container: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> (Subpixel, Subpixel, usize) {
    let content_w = container_content_width(container, resolve);
    let gap = column_gap_px(container, resolve);
    let (rc, rw) = column_request(container);
    let count = used_count(rc, rw, content_w.to_f32(), gap.to_f32());
    let width = Subpixel::from_f32(used_width(content_w.to_f32(), gap.to_f32(), count));
    (width, gap, count)
}

// ===========================================================================
// Column items + balancing
// ===========================================================================

/// A child placed into a column: which column, and its y within that column.
struct ColItem {
    node: NodeId,
    col: usize,
    y: Subpixel,
}

/// The container's balanced layout: each child's column + within-column y, plus
/// the resolved column width, gap, and the content height (tallest column).
struct ColPlan {
    items: Vec<ColItem>,
    col_width: Subpixel,
    gap: Subpixel,
    content_height: Subpixel,
}

/// Whether a node is a column item (an in-flow element child with a box).
fn is_column_item(styler: &dyn StylerAccess) -> bool {
    if styler.is_intrinsic() || DisplayType::of_element(styler).is_none() {
        return false;
    }
    !is_out_of_flow(styler)
}

/// True for `position: absolute` / `fixed` (out of normal flow — not a column item).
pub(crate) fn is_out_of_flow(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::position::Position;
    matches!(
        styler.get_css_property(&PropertyId::Position),
        Some(Property::Position(Position::Absolute | Position::Fixed))
    )
}

/// Children of the container in DOM order (see [`super::grid`] for the reverse).
fn children_in_order(styler: &dyn StylerAccess) -> Vec<Styler> {
    let mut children = styler.related_iter(MultiRelationship::Children);
    children.reverse();
    children
}

/// Number of columns a greedy fill needs to keep every column ≤ `h` (raw
/// fixed-point subpixel). A child taller than `h` still occupies a column alone.
fn cols_needed(heights: &[i64], h: i64) -> usize {
    let mut cols = 1usize;
    let mut used = 0i64;
    for &ht in heights {
        if used > 0 && used + ht > h {
            cols += 1;
            used = 0;
        }
        used += ht;
    }
    cols
}

/// Balance `heights` (raw fixed-point, in document order) into at most `count`
/// columns: returns each item's `(col, y_raw)` and the content height (tallest
/// column, raw). Uses a binary search for the minimum feasible column height,
/// then a single greedy assignment at that height (CSS Multicol §3.3 balancing).
fn balance(heights: &[i64], count: usize) -> (Vec<(usize, i64)>, i64) {
    if heights.is_empty() {
        return (Vec::new(), 0);
    }
    let total: i64 = heights.iter().sum();
    let tallest_child = heights.iter().copied().max().unwrap_or(0);
    // A single column (or fewer) holds everything stacked.
    if count <= 1 {
        let mut placed = Vec::with_capacity(heights.len());
        let mut y = 0i64;
        for &ht in heights {
            placed.push((0usize, y));
            y += ht;
        }
        return (placed, total);
    }
    // Minimum column height in [tallest_child, total] that fits in ≤ count cols.
    let mut lo = tallest_child;
    let mut hi = total;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if cols_needed(heights, mid) <= count {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let target = lo;
    // Assign greedily at the chosen height; track each column's running fill.
    let mut placed = Vec::with_capacity(heights.len());
    let mut col = 0usize;
    let mut used = 0i64;
    let mut tallest = 0i64;
    for &ht in heights {
        if used > 0 && used + ht > target {
            col += 1;
            used = 0;
        }
        placed.push((col, used));
        used += ht;
        tallest = tallest.max(used);
    }
    (placed, tallest)
}

/// Build (and the resolver memoizes) the balanced column plan for a container.
/// Records a child dependency so structural mutations invalidate the plan.
fn build_plan(container: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> ColPlan {
    record_children_read(container.node_id());
    let (col_width, gap, count) = column_metrics(container, resolve);

    let items: Vec<Styler> = children_in_order(container)
        .into_iter()
        .filter(|c| is_column_item(c.as_ref()))
        .collect();

    // Each child's border-box height, measured at the column width (its width is
    // routed to `col_width`, so `size_query` here resolves height at that width).
    let heights: Vec<i64> = items
        .iter()
        .map(|c| {
            super::size::size_query(c.as_ref(), Axis::Vertical)
                .and_then(|f| resolve(f, c.node_id(), c.as_ref()))
                .unwrap_or(Subpixel::ZERO)
                .to_raw()
        })
        .collect();

    let (placed, tallest) = balance(&heights, count);
    let col_items = items
        .iter()
        .zip(placed)
        .map(|(c, (col, y))| ColItem {
            node: c.node_id(),
            col,
            y: Subpixel::from_raw(y),
        })
        .collect();

    ColPlan {
        items: col_items,
        col_width,
        gap,
        content_height: Subpixel::from_raw(tallest),
    }
}

// ===========================================================================
// Memoized batches (one plan per container) + public entry points
// ===========================================================================

static MULTICOL_ITEM_X: Formula = Formula::Imperative(multicol_item_x_batch);
static MULTICOL_ITEM_Y: Formula = Formula::Imperative(multicol_item_y_batch);

/// The container of an item (its DOM parent).
fn container_of(item: &dyn StylerAccess) -> Styler {
    item.related(SingleRelationship::Parent)
}

/// Local x of each item = its column's left edge: `col · (col_width + gap)`.
fn multicol_item_x_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let container = container_of(styler);
    let plan = build_plan(container.as_ref(), resolve);
    let stride = plan.col_width + plan.gap;
    Some(
        plan.items
            .iter()
            .map(|it| (it.node, stride * Subpixel::raw(it.col as i32)))
            .collect(),
    )
}

/// Local y of each item = its within-column offset from the balancing pass.
fn multicol_item_y_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let container = container_of(styler);
    let plan = build_plan(container.as_ref(), resolve);
    Some(plan.items.iter().map(|it| (it.node, it.y)).collect())
}

/// Local offset of a multicol item within its container's content box.
pub fn item_offset(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => &MULTICOL_ITEM_X,
        Axis::Vertical => &MULTICOL_ITEM_Y,
    }
}

/// Size formula for a multicol item. Width is the column width (unless the child
/// has an explicit width); height is its natural block height.
pub fn item_size(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => compute!(multicol_item_width),
        Axis::Vertical => compute!(multicol_item_height),
    }
}

fn multicol_item_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    // An explicit, non-auto width wins over the column width.
    if let Some(prop) = styler.get_css_property(&PropertyId::Width)
        && !super::size::is_auto_size(&prop)
    {
        return explicit_border_box(node, styler, resolve, Axis::Horizontal);
    }
    let container = container_of(styler);
    let (col_width, _gap, _count) = column_metrics(container.as_ref(), resolve);
    Some(col_width)
}

fn multicol_item_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    // An explicit, non-auto height wins over the natural block height. (The
    // generic explicit-size handling in `size_query` is bypassed for multicol
    // items, so honor it here — exactly as the grid item path does.)
    if let Some(prop) = styler.get_css_property(&PropertyId::Height)
        && !super::size::is_auto_size(&prop)
    {
        return explicit_border_box(node, styler, resolve, Axis::Vertical);
    }
    resolve(
        super::block::block_size(styler, Axis::Vertical),
        node,
        styler,
    )
}

/// Border-box size from an explicit `width`/`height`: the value itself under
/// `box-sizing: border-box`, else the content value plus padding and border.
fn explicit_border_box(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
    axis: Axis,
) -> Option<Subpixel> {
    let (val, p_lead, p_trail, b_lead, b_trail) = match axis {
        Axis::Horizontal => (
            css_val!(Width),
            css_prop!(PaddingLeft),
            css_prop!(PaddingRight),
            css_prop!(BorderLeftWidth),
            css_prop!(BorderRightWidth),
        ),
        Axis::Vertical => (
            css_val!(Height),
            css_prop!(PaddingTop),
            css_prop!(PaddingBottom),
            css_prop!(BorderTopWidth),
            css_prop!(BorderBottomWidth),
        ),
    };
    let size = resolve(val, node, styler)?;
    if super::size::is_border_box(styler) {
        return Some(size);
    }
    let pl = resolve(p_lead, node, styler).unwrap_or(Subpixel::ZERO);
    let pr = resolve(p_trail, node, styler).unwrap_or(Subpixel::ZERO);
    let bl = resolve(b_lead, node, styler).unwrap_or(Subpixel::ZERO);
    let br = resolve(b_trail, node, styler).unwrap_or(Subpixel::ZERO);
    Some(size + pl + pr + bl + br)
}

/// Auto (content) border-box height of a multicol container: the tallest column
/// (balanced content height) plus the container's vertical padding and border.
pub fn container_height() -> &'static Formula {
    compute!(multicol_container_height)
}

fn multicol_container_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let plan = build_plan(styler, resolve);
    let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(plan.content_height + pt + pb + bt + bb)
}
