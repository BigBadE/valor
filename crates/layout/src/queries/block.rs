//! Block layout formulas.
//!
//! Block elements fill their parent's content box horizontally and stack
//! vertically. Positions account for margins, and sizes account for
//! padding and border.
//!
//! Auto margins (CSS 2.2 §10.3.3): when a block has an explicit width and
//! one or both horizontal margins are `auto`, the remaining space is
//! distributed to the auto margin(s).

use lightningcss::properties::PropertyId;
use lightningcss::values::length::LengthPercentageOrAuto;
use rewrite_core::{
    Axis, Formula, MultiRelationship, NodeId, SingleRelationship, StylerAccess, Subpixel,
};

/// Resolve callback type matching `ComputeFn`.
type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;

use super::size::{content_size_query, margin_box_size_query, size_query};

// ============================================================================
// Margin auto detection helpers
// ============================================================================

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

fn has_explicit_width(styler: &dyn StylerAccess) -> bool {
    styler.get_css_property(&PropertyId::Width).is_some()
}

// ============================================================================
// Size formulas
// ============================================================================

/// Compute block size formula for the given axis.
pub fn block_size(_styler: &dyn StylerAccess, axis: Axis) -> &'static Formula {
    // Fused into one `Compute` per axis: the width/height arithmetic runs inline
    // (only the children line-aggregate and cross-node reads stay memoized),
    // collapsing the former add!/sub! trees into a handful of entries.
    match axis {
        Axis::Horizontal => compute!(fused_block_width),
        Axis::Vertical => compute!(fused_block_height),
    }
}

/// Block border-box width = containing block's content width − used margins.
fn fused_block_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    // Block-in-inline sizes against the nearest block container (CSS 2.2
    // §9.2.1.1); otherwise the parent.
    let target = if super::is_block_in_inline(styler) {
        styler.related(SingleRelationship::BlockContainer)
    } else {
        styler.related(SingleRelationship::Parent)
    };
    let avail = content_size_query(target.as_ref(), Axis::Horizontal)
        .and_then(|formula| resolve(formula, target.node_id(), target.as_ref()))
        .unwrap_or(Subpixel::ZERO);
    let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
    Some(avail - ml - mr)
}

/// Per-child main-axis size query for inline line-breaking.
///
/// Returns `InlineWidth` for inline-level children (for line-breaking
/// decisions), `None` for block-level children (forces a line break
/// in the `LineAggregate` resolver).
fn inline_main_size_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if styler.is_intrinsic() {
        return Some(inline_width!());
    }
    if matches!(
        super::DisplayType::of_element(styler),
        Some(super::DisplayType::Inline)
    ) {
        return Some(inline_width!());
    }
    // Block-level child: return None to force line break.
    None
}

/// Per-child height query for block containers.
///
/// Returns `InlineHeight` for inline-level children so their height
/// is measured via text measurement. Returns collapsed-margin-aware
/// height for block-level children so they stack vertically with
/// proper margin collapsing between adjacent siblings.
fn block_child_height_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    // Intrinsic nodes (text, replaced elements) are always inline content.
    if styler.is_intrinsic() {
        return Some(inline_height!());
    }
    // `display:none` children contribute no height. Returning `None` here (rather
    // than letting the height resolve to None via the child's separately-cached
    // size entry) makes a `display` toggle reflow the container: the
    // `DisplayType::of_element` read records the aggregate's dependency on this
    // child's display, and skipping avoids reading the child's stale height entry.
    match super::DisplayType::of_element(styler) {
        None => None,
        // Inline elements are inline content.
        Some(super::DisplayType::Inline) => Some(inline_height!()),
        // Block-level children use height with sibling margin collapse.
        Some(_) => collapsed_margin_box_height(styler),
    }
}

/// Height contribution of a block child, accounting for sibling margin collapse.
///
/// For the first child: margin-box height (mt + height + mb)
/// For subsequent children: height + collapsed(prev.mb, this.mt) + mb
///   where collapsed margin replaces the raw mt to avoid double-counting.
///
/// The collapsed margin formula handles positive/negative margins per CSS spec:
///   collapsed(a, b) = max(max(a, b), 0) + min(min(a, b), 0)
fn collapsed_margin_box_height(_styler: &dyn StylerAccess) -> Option<&'static Formula> {
    // Fused into a single `Compute`: the former declarative tree was ~8 `BinOp`
    // entries plus 2 `Related` entries (the prev-sibling margin reads) *per block
    // child* — by far the largest `BinOp` source in block layout. The collapse
    // arithmetic now runs inline; the only remaining reads are the (memoized)
    // self vertical size and the (now entry-free) leaf CSS margin reads on this
    // node and the previous sibling. Same value as the former formula.
    Some(compute!(fused_collapsed_margin_box_height))
}

/// Height contribution of a block child with sibling margin collapse — the
/// fused body of [`collapsed_margin_box_height`].
fn fused_collapsed_margin_box_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    let mb = resolve(css_prop!(MarginBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);

    let prev = styler.related(SingleRelationship::PrevSibling);
    if prev.node_id() == node {
        // First child: full margin-box = size + mt + mb.
        return Some(size + mt + mb);
    }

    // Non-first child: contribution = size + mb + (collapsed(prev.mb, mt) − prev.mb),
    // where collapsed(a, b) = max(max(a, b), 0) + min(min(a, b), 0).
    let prev_mb =
        resolve(css_prop!(MarginBottom), prev.node_id(), prev.as_ref()).unwrap_or(Subpixel::ZERO);
    let collapsed = prev_mb.max(mt).max(Subpixel::ZERO) + prev_mb.min(mt).min(Subpixel::ZERO);
    Some(size + mb + (collapsed - prev_mb))
}

/// Available content width formula for the container (used for inline
/// line-breaking). Fused into a single `Compute` — the former 4-deep `BinOp`
/// chain (`width − padding − border`) materialized ~4 entries per container;
/// running the subtraction inline collapses them to one.
static CONTENT_WIDTH: Formula = Formula::Compute(fused_content_width);

fn fused_content_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = super::size::size_query(styler, Axis::Horizontal)
        .and_then(|formula| resolve(formula, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let pl = resolve(css_prop!(PaddingLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), node, styler).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size - pl - pr - bl - br)
}

/// Zero gap formula (inline has no gap between items).
static ZERO_GAP: Formula = Formula::Constant(Subpixel::ZERO);

/// Children height using line-breaking aggregation.
///
/// Groups inline children into line boxes (breaking when width exceeds
/// available), takes max height per line, sums across lines. Block
/// children force line breaks and contribute their margin-box height.
macro_rules! children_height_formula {
    () => {
        line_aggregate!(
            line_agg: Sum,
            within_line_agg: Max,
            item_main_size: inline_main_size_query,
            item_value: block_child_height_query,
            available_main: &CONTENT_WIDTH,
            gap: &ZERO_GAP,
            line_gap: &ZERO_GAP,
        )
    };
}

/// Block border-box height = children line-aggregate height − collapsed
/// first/last child margins (where they collapse through this box) + vertical
/// padding and border.
fn fused_block_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let mut height = resolve(children_height_formula!(), node, styler).unwrap_or(Subpixel::ZERO);
    if has_collapsing_first_child(styler) {
        height -= resolve(
            aggregate!(Max, Children, first_child_margin_top_query, Axis::Vertical),
            node,
            styler,
        )
        .unwrap_or(Subpixel::ZERO);
    }
    if has_collapsing_last_child(styler) {
        height -= resolve(
            aggregate!(
                Max,
                Children,
                last_child_margin_bottom_query,
                Axis::Vertical
            ),
            node,
            styler,
        )
        .unwrap_or(Subpixel::ZERO);
    }
    let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(height + pt + pb + bt + bb)
}

// ============================================================================
// Offset formulas
// ============================================================================

/// Compute block offset formula.
pub fn block_offset(_styler: &dyn StylerAccess, axis: Axis) -> &'static Formula {
    // Fused into a single `Compute` per axis: the margin-collapse arithmetic
    // (add/sub/max/min) runs inline rather than as a tree of `BinOp` entries;
    // only the genuinely cross-node / aggregate reads remain memoized entries.
    // Same values as the former declarative formulas, far fewer cache entries.
    match axis {
        Axis::Horizontal => compute!(fused_block_offset_x),
        Axis::Vertical => compute!(fused_block_offset_y),
    }
}

/// Check if a node is a real element (has a Display property).
/// Whitespace-only text nodes are neither intrinsic (no visible text)
/// nor elements (no Display), so we need this explicit check for
/// margin collapsing where only elements participate.
fn is_element_node(styler: &dyn StylerAccess) -> bool {
    styler.get_css_property(&PropertyId::Display).is_some()
}

/// Check if overflow establishes a BFC (anything other than visible).
fn has_bfc_overflow(styler: &dyn StylerAccess) -> bool {
    if let Some(overflow) = styler.get_css_property(&PropertyId::OverflowY) {
        use lightningcss::properties::overflow::OverflowKeyword;
        if matches!(
            &overflow,
            lightningcss::properties::Property::OverflowY(kw)
                if !matches!(kw, OverflowKeyword::Visible)
        ) {
            return true;
        }
    }
    false
}

/// Check if display type establishes a new formatting context (flex, grid).
/// Flex and grid containers establish a new BFC for their contents,
/// preventing margin collapsing with ancestors.
fn establishes_formatting_context(styler: &dyn StylerAccess) -> bool {
    matches!(
        super::DisplayType::of_element(styler),
        Some(
            super::DisplayType::Flex(_, _)
                | super::DisplayType::Grid
                | super::DisplayType::Table
                | super::DisplayType::TableCell
        )
    )
}

/// Check if a block element prevents top margin collapsing with its first child.
/// Per CSS 2.2 §8.3.1: no collapsing if parent has padding-top, border-top,
/// or establishes a new BFC (overflow != visible, flex, grid).
fn prevents_top_margin_collapse(styler: &dyn StylerAccess) -> bool {
    let has_padding = styler
        .get_property(&PropertyId::PaddingTop)
        .is_some_and(|v| v != Subpixel::ZERO);
    let has_border = styler
        .get_property(&PropertyId::BorderTopWidth)
        .is_some_and(|v| v != Subpixel::ZERO);
    has_padding || has_border || has_bfc_overflow(styler) || establishes_formatting_context(styler)
}

/// Check if a block element should have parent-child margin collapsing
/// with its first child: no padding-top, no border-top, no BFC establishment,
/// and has element children.
///
/// Per CSS 2.2 §8.3.1: margins do not collapse if the parent establishes
/// a new block formatting context (e.g. overflow != visible).
fn has_collapsing_first_child(styler: &dyn StylerAccess) -> bool {
    if prevents_top_margin_collapse(styler) {
        return false;
    }

    // Check if there are any element children at all.
    // We always collapse the first child's top margin when structural
    // conditions are met, since the formula will resolve to zero
    // subtraction if the margin is actually zero.
    use rewrite_core::MultiRelationship;
    let children = styler.related_iter(MultiRelationship::Children);
    children.iter().any(|child| is_element_node(child.as_ref()))
}

/// Check if a block element prevents bottom margin collapsing with its last child.
/// Per CSS 2.2 §8.3.1: no collapsing if parent has padding-bottom, border-bottom,
/// or establishes a new BFC. Additionally requires 'auto' computed height
/// (i.e., no explicit height set).
fn prevents_bottom_margin_collapse(styler: &dyn StylerAccess) -> bool {
    // Explicit height prevents bottom collapse per CSS 2.2 §8.3.1
    if styler.get_css_property(&PropertyId::Height).is_some() {
        return true;
    }
    let has_padding = styler
        .get_property(&PropertyId::PaddingBottom)
        .is_some_and(|v| v != Subpixel::ZERO);
    let has_border = styler
        .get_property(&PropertyId::BorderBottomWidth)
        .is_some_and(|v| v != Subpixel::ZERO);
    has_padding || has_border || has_bfc_overflow(styler)
}

/// Check if a block element should have parent-child margin collapsing
/// with its last child: no padding-bottom, no border-bottom, no BFC,
/// auto height, and has element children.
fn has_collapsing_last_child(styler: &dyn StylerAccess) -> bool {
    if prevents_bottom_margin_collapse(styler) {
        return false;
    }
    use rewrite_core::MultiRelationship;
    let children = styler.related_iter(MultiRelationship::Children);
    children.iter().any(|child| is_element_node(child.as_ref()))
}

/// Query that returns the last element child's margin-bottom for
/// parent-child bottom collapse. Returns None for non-last or non-element children.
fn last_child_margin_bottom_query(
    styler: &dyn StylerAccess,
    _axis: Axis,
) -> Option<&'static Formula> {
    // Only real elements participate in margin collapse.
    if !is_element_node(styler) {
        return None;
    }
    // Only the last element child participates in parent-child bottom collapse
    // (O(1) via the prepend-to-head sibling chain — a per-child O(n) scan here
    // made a flat container O(n²)).
    if !styler.is_last_element_child() {
        return None;
    }
    Some(css_prop!(MarginBottom))
}

/// Query that returns this element's effective margin-top,
/// accounting for parent-child margin collapse. If this element
/// has a first child whose margin collapses through, the effective
/// margin is max(self.mt, first_child.mt).
fn effective_margin_top_query(styler: &dyn StylerAccess, _axis: Axis) -> Option<&'static Formula> {
    if has_collapsing_first_child(styler) {
        Some(max!(
            css_prop!(MarginTop),
            aggregate!(Max, Children, first_child_margin_top_query, Axis::Vertical),
        ))
    } else {
        Some(css_prop!(MarginTop))
    }
}

/// Query that returns the first element child's effective margin-top for
/// parent-child collapse. Returns None for non-first or non-element children.
/// Uses effective_margin_top_query to handle recursive collapse chains
/// (e.g., grandchild margin collapsing through child and parent).
fn first_child_margin_top_query(
    styler: &dyn StylerAccess,
    _axis: Axis,
) -> Option<&'static Formula> {
    // Only real elements participate in margin collapse.
    if !is_element_node(styler) {
        return None;
    }
    // Only the first element child participates in parent-child collapse.
    let prev = styler.related(SingleRelationship::PrevSibling);
    if prev.node_id() != styler.node_id() {
        return None; // Not the first child
    }
    // Return the effective margin (which may include this child's own
    // first child's margin, recursively).
    effective_margin_top_query(styler, Axis::Vertical)
}

/// Block horizontal offset with auto margin support.
fn fused_block_offset_x(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let ml_auto = is_margin_auto(styler, &PropertyId::MarginLeft);
    let mr_auto = is_margin_auto(styler, &PropertyId::MarginRight);

    if has_explicit_width(styler) && (ml_auto || mr_auto) {
        let parent = styler.related(SingleRelationship::Parent);
        let avail = content_size_query(parent.as_ref(), Axis::Horizontal)
            .and_then(|formula| resolve(formula, parent.node_id(), parent.as_ref()))
            .unwrap_or(Subpixel::ZERO);
        let width = resolve(css_val!(Width), node, styler).unwrap_or(Subpixel::ZERO);
        match (ml_auto, mr_auto) {
            (true, true) => return Some((avail - width) / Subpixel::raw(2)),
            (true, false) => {
                let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
                return Some(avail - width - mr);
            }
            // Only margin-left auto with explicit width is *not* special-cased
            // for x-offset in the original (right-auto consumed the slack); left
            // offset stays at the resolved margin-left below.
            _ => {}
        }
    }

    resolve(css_prop!(MarginLeft), node, styler).or(Some(Subpixel::ZERO))
}

/// Batch: each child's prefix sum of preceding siblings' vertical margin-box
/// sizes — the value of `aggregate!(Sum, PrevSiblings, margin_box_size_query)`
/// for every child, computed in one O(n) forward pass over the container's
/// children instead of O(n) per child (O(n²) for a flat container of n blocks).
static MARGIN_BOX_PREFIX_V: Formula = Formula::Imperative(margin_box_prefix_v);

fn margin_box_prefix_v(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    // `related_iter(Children)` yields reverse-DOM order; reverse to DOM order so
    // the forward prefix sum matches `Sum(PrevSiblings)` (preceding siblings).
    let mut children = parent.related_iter(MultiRelationship::Children);
    children.reverse();
    let mut out = Vec::with_capacity(children.len());
    let mut running = Subpixel::ZERO;
    for child in &children {
        out.push((child.node_id(), running));
        // A `display:none` child contributes no margin box. Check display here,
        // in the batch, rather than relying on the child's (separately cached)
        // size entry to return None: that read records THIS batch's dependency on
        // the child's display, so toggling `display:none` reflows the siblings
        // below — and `DisplayType::of` (intrinsic-aware) keeps text nodes in.
        if super::DisplayType::of(child.as_ref()).is_none() {
            continue;
        }
        if let Some(formula) = margin_box_size_query(child.as_ref(), Axis::Vertical)
            && let Some(size) = resolve(formula, child.node_id(), child.as_ref())
        {
            running += size;
        }
    }
    Some(out)
}

/// Batch: each child's running max of preceding siblings'
/// `first_child_margin_top_query` — the value of
/// `aggregate!(Max, PrevSiblings, first_child_margin_top_query)` for every
/// child, in one O(n) pass. Tracks the max as an `Option` and emits `ZERO` when
/// no preceding sibling contributed a value, matching the aggregate's
/// `unwrap_or(ZERO)` at the call site (so negative margins are not clamped).
static FIRST_CHILD_MT_PREFIX_MAX_V: Formula = Formula::Imperative(first_child_mt_prefix_max_v);

fn first_child_mt_prefix_max_v(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    // Reverse-DOM → DOM order (see `margin_box_prefix_v`).
    let mut children = parent.related_iter(MultiRelationship::Children);
    children.reverse();
    let mut out = Vec::with_capacity(children.len());
    let mut running: Option<Subpixel> = None;
    for child in &children {
        out.push((child.node_id(), running.unwrap_or(Subpixel::ZERO)));
        // Skip `display:none` children (no box) — and record the batch's
        // dependency on display so a toggle revalidates (see `margin_box_prefix_v`).
        if super::DisplayType::of(child.as_ref()).is_none() {
            continue;
        }
        if let Some(formula) = first_child_margin_top_query(child.as_ref(), Axis::Vertical)
            && let Some(value) = resolve(formula, child.node_id(), child.as_ref())
        {
            running = Some(running.map_or(value, |prev| prev.max(value)));
        }
    }
    Some(out)
}

fn fused_block_offset_y(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    // Prefix sum of previous siblings' margin boxes, memoized once per container
    // (O(n) total) rather than re-summed per child.
    let prefix = resolve(&MARGIN_BOX_PREFIX_V, node, styler).unwrap_or(Subpixel::ZERO);

    let prev = styler.related(SingleRelationship::PrevSibling);
    if prev.node_id() == node {
        // No previous element sibling.
        let parent = styler.related(SingleRelationship::Parent);
        if prevents_top_margin_collapse(parent.as_ref()) {
            let effective_mt = effective_margin_top_query(styler, Axis::Vertical)
                .and_then(|formula| resolve(formula, node, styler))
                .unwrap_or(Subpixel::ZERO);
            return Some(effective_mt + prefix);
        }
        return Some(prefix);
    }

    // Has a previous sibling: collapse adjacent margins.
    // collapsed(a, b) = max(max(a, b), 0) + min(min(a, b), 0)
    let prev_mb =
        resolve(css_prop!(MarginBottom), prev.node_id(), prev.as_ref()).unwrap_or(Subpixel::ZERO);
    let self_mt = effective_margin_top_query(styler, Axis::Vertical)
        .and_then(|formula| resolve(formula, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let collapsed =
        prev_mb.max(self_mt).max(Subpixel::ZERO) + prev_mb.min(self_mt).min(Subpixel::ZERO);

    let parent = styler.related(SingleRelationship::Parent);
    if prevents_top_margin_collapse(parent.as_ref()) {
        Some(prefix - prev_mb + collapsed)
    } else {
        // Parent collapses with its first child: subtract the absorbed
        // first-child margin-top so subsequent siblings don't double-count it.
        let fc_max =
            resolve(&FIRST_CHILD_MT_PREFIX_MAX_V, node, styler).unwrap_or(Subpixel::ZERO);
        Some(prefix - prev_mb - fc_max + collapsed)
    }
}

/// Block vertical offset with sibling margin collapsing.
///
/// When there is no previous element sibling:
///   y = margin_top + sum(prev_siblings.margin_box_size)
///
/// When there is a previous element sibling, adjacent margins collapse:
///   y = sum(prev_siblings.margin_box_size) - prev.mb + collapsed(prev.mb, this.mt)
///
/// The collapsed margin follows the CSS spec:
///   - Both positive: max(a, b)
///   - Both negative: min(a, b) (most negative)
///   - Mixed: a + b
///   = max(max(a, b), 0) + min(min(a, b), 0)
fn block_offset_y(styler: &dyn StylerAccess) -> &'static Formula {
    let prev = styler.related(SingleRelationship::PrevSibling);
    if prev.node_id() == styler.node_id() {
        // No previous element sibling — check for parent-child margin collapse.
        let parent = styler.related(SingleRelationship::Parent);
        if prevents_top_margin_collapse(parent.as_ref()) {
            // Parent prevents collapse — use effective margin normally.
            return add!(
                related!(Self_, effective_margin_top_query, Axis::Vertical),
                aggregate!(Sum, PrevSiblings, margin_box_size_query, Axis::Vertical),
            );
        }

        // Parent-child collapse: child's margin collapses through the parent.
        // The child contributes 0 local offset (its margin is applied at parent).
        return aggregate!(Sum, PrevSiblings, margin_box_size_query, Axis::Vertical);
    }

    // Has a previous sibling — apply margin collapsing.
    // Start with sum of prev siblings' margin boxes (includes prev.mb),
    // subtract prev.mb, then add the collapsed margin.
    //
    // Use effective margin-top (which accounts for parent-child collapse
    // with this element's first child, if applicable).
    //
    // collapsed(a, b) = max(max(a, b), 0) + min(min(a, b), 0)
    //
    // When the parent allows parent-child margin collapse with its first
    // child, the first child's margin-top is absorbed by the parent's
    // position. We must subtract it from the sum of previous siblings'
    // margin boxes so subsequent siblings don't double-count that space.
    let parent = styler.related(SingleRelationship::Parent);
    let parent_collapses = !prevents_top_margin_collapse(parent.as_ref());

    if parent_collapses {
        add!(
            sub!(
                aggregate!(Sum, PrevSiblings, margin_box_size_query, Axis::Vertical),
                related_val!(PrevSibling, css_prop!(MarginBottom)),
                aggregate!(
                    Max,
                    PrevSiblings,
                    first_child_margin_top_query,
                    Axis::Vertical
                ),
            ),
            max!(
                max!(
                    related_val!(PrevSibling, css_prop!(MarginBottom)),
                    related!(Self_, effective_margin_top_query, Axis::Vertical),
                ),
                constant!(Subpixel::ZERO),
            ),
            min!(
                min!(
                    related_val!(PrevSibling, css_prop!(MarginBottom)),
                    related!(Self_, effective_margin_top_query, Axis::Vertical),
                ),
                constant!(Subpixel::ZERO),
            ),
        )
    } else {
        add!(
            sub!(
                aggregate!(Sum, PrevSiblings, margin_box_size_query, Axis::Vertical),
                related_val!(PrevSibling, css_prop!(MarginBottom)),
            ),
            max!(
                max!(
                    related_val!(PrevSibling, css_prop!(MarginBottom)),
                    related!(Self_, effective_margin_top_query, Axis::Vertical),
                ),
                constant!(Subpixel::ZERO),
            ),
            min!(
                min!(
                    related_val!(PrevSibling, css_prop!(MarginBottom)),
                    related!(Self_, effective_margin_top_query, Axis::Vertical),
                ),
                constant!(Subpixel::ZERO),
            ),
        )
    }
}
