//! Float intrusion into inline content — how far floats narrow and shift the
//! text of a following block, so it wraps beside the float instead of under it.
//!
//! The wrap WIDTH lives in `rewrite_core`'s inline measurement, which has no
//! float geometry; these formulas (resolved in the layout layer, which does)
//! are threaded into `InlineMeasure` as its inset operand and added to the text
//! x-offset. Gated by [`HAS_FLOATS`] so a float-free page pays nothing.
//!
//! Scope (matches what the Chrome childNodes-based harness can verify): the
//! inset is computed from the text's FIRST line band, so a run that fits beside
//! the float wraps correctly. A run taller than the float (lines that should
//! reclaim the full width below it) is over-narrowed — deferred. Floats are
//! pooled document-wide rather than per-BFC; nested BFC float scoping is
//! deferred.

use lightningcss::properties::PropertyId;
use lightningcss::properties::position::Position;
use rewrite_core::{
    Axis, FloatSide, Formula, MultiRelationship, NodeId, SingleRelationship, StylerAccess, Subpixel,
};

use super::offset::offset_query;
use super::size::{content_size_query, size_query};

type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;
type Styler = Box<dyn StylerAccess>;

/// Left-edge inset floats impose on a node's first inline line (the x-shift for
/// inline content). Added to a text node's local x-offset.
pub static FLOAT_INSET_LEFT: Formula = Formula::Compute(float_inset_left);
/// Total (left + right) inset floats impose — subtracted from the wrap width.
pub static FLOAT_INSET_TOTAL: Formula = Formula::Compute(float_inset_total);
/// How far the lowest contained float reaches below a BFC root's content top
/// (≥ 0). A block that establishes a BFC grows its content height to at least
/// this so it encloses its floats (CSS 2.2 §10.6.7 — the modern
/// `overflow:hidden` clearfix). Zero when the root contains no floats.
pub static FLOAT_CONTAIN_BOTTOM: Formula = Formula::Compute(float_contain_bottom);
/// Local x (within the containing block's content box) of a floated element,
/// accounting for earlier same-side floats that share its line: a `float: left`
/// sits after the margin boxes of preceding left floats on the same line; a
/// `float: right` sits before the preceding right floats, flush to the content
/// right edge. (Floats that should wrap to a new line are not modeled — they
/// share this float's line band, so a row that overflows the content width
/// overflows rather than wrapping; placement is still exact when the floats fit.)
pub static FLOAT_X: Formula = Formula::Compute(float_local_x);

fn float_local_x(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let side = styler.float_side()?;
    let parent = styler.related(SingleRelationship::Parent);
    let pcw = content_size_query(parent.as_ref(), Axis::Horizontal)
        .and_then(|f| resolve(f, parent.node_id(), parent.as_ref()))
        .unwrap_or(Subpixel::ZERO);

    // Total margin-box width of earlier same-side floats on this float's line.
    let own_y = offset_query(styler, Axis::Vertical)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let mut stacked = Subpixel::ZERO;
    for prev in collect_floats(styler, node) {
        if prev.float_side() != Some(side) {
            continue;
        }
        let pid = prev.node_id();
        let py = offset_query(prev.as_ref(), Axis::Vertical)
            .and_then(|f| resolve(f, pid, prev.as_ref()))
            .unwrap_or(Subpixel::ZERO);
        if py == own_y {
            stacked += margin_box_width(prev.as_ref(), pid, resolve);
        }
    }

    match side {
        FloatSide::Left => {
            let ml = styler
                .get_property(&PropertyId::MarginLeft)
                .unwrap_or(Subpixel::ZERO);
            Some(stacked + ml)
        }
        FloatSide::Right => {
            let bw = size_query(styler, Axis::Horizontal)
                .and_then(|f| resolve(f, node, styler))
                .unwrap_or(Subpixel::ZERO);
            let mr = styler
                .get_property(&PropertyId::MarginRight)
                .unwrap_or(Subpixel::ZERO);
            Some((pcw - bw - mr - stacked).max(Subpixel::ZERO))
        }
    }
}

/// Margin-box width of a float (border-box width plus horizontal margins).
fn margin_box_width(
    styler: &dyn StylerAccess,
    node: NodeId,
    resolve: &mut ResolveFn<'_>,
) -> Subpixel {
    let bw = size_query(styler, Axis::Horizontal)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let ml = styler
        .get_property(&PropertyId::MarginLeft)
        .unwrap_or(Subpixel::ZERO);
    let mr = styler
        .get_property(&PropertyId::MarginRight)
        .unwrap_or(Subpixel::ZERO);
    bw + ml + mr
}

fn float_inset_left(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    Some(float_inset(node, styler, resolve).0)
}

fn float_inset_total(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let (left, right) = float_inset(node, styler, resolve);
    Some(left + right)
}

/// The nearest block-level ancestor (the inline content's containing block).
fn nearest_block_ancestor(styler: &dyn StylerAccess) -> Styler {
    use lightningcss::properties::Property;
    use lightningcss::properties::display::{Display, DisplayInside, DisplayOutside};
    let mut current = styler.related(SingleRelationship::Parent);
    let mut guard = 256;
    loop {
        let is_inline = matches!(
            current.get_css_property(&PropertyId::Display),
            Some(Property::Display(Display::Pair(pair)))
                if matches!(pair.outside, DisplayOutside::Inline)
                    && matches!(pair.inside, DisplayInside::Flow)
        );
        if !is_inline {
            return current;
        }
        let parent = current.related(SingleRelationship::Parent);
        guard -= 1;
        if parent.node_id() == current.node_id() || guard == 0 {
            return parent;
        }
        current = parent;
    }
}

/// Whether `styler` establishes a new block formatting context — floats are
/// contained within it, so a float outside cannot affect content inside and
/// vice versa. Used to scope the float search (correctness + perf).
fn establishes_bfc(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::Property;
    use lightningcss::properties::display::{Display, DisplayInside, DisplayOutside};
    use lightningcss::properties::overflow::OverflowKeyword;
    if styler.float_side().is_some() {
        return true;
    }
    if let Some(Property::Position(Position::Absolute | Position::Fixed)) =
        styler.get_css_property(&PropertyId::Position)
    {
        return true;
    }
    if let Some(Property::OverflowY(kw)) = styler.get_css_property(&PropertyId::OverflowY) {
        if !matches!(kw, OverflowKeyword::Visible) {
            return true;
        }
    }
    matches!(
        styler.get_css_property(&PropertyId::Display),
        Some(Property::Display(Display::Pair(pair)))
            if !matches!(pair.inside, DisplayInside::Flow)
                || matches!(pair.outside, DisplayOutside::Inline)
    )
}

/// Collect the floated elements that can affect `text` (id `before`): those in
/// the same block formatting context that precede it in document order. The
/// search is scoped to the nearest BFC root and prunes subtrees that begin
/// after the text (node ids ≈ document order for parsed HTML), so it visits
/// only earlier same-context content rather than the whole document.
fn collect_floats(text: &dyn StylerAccess, before: NodeId) -> Vec<Styler> {
    // Nearest BFC root (or the document root).
    let mut root = text.related(SingleRelationship::Parent);
    let mut guard = 1024;
    loop {
        if establishes_bfc(root.as_ref()) {
            break;
        }
        let parent = root.related(SingleRelationship::Parent);
        guard -= 1;
        if parent.node_id() == root.node_id() || guard == 0 {
            break;
        }
        root = parent;
    }
    // DFS the BFC subtree, skipping any subtree that starts at/after the text
    // (it is entirely later in document order and cannot float behind it).
    let mut out = Vec::new();
    let mut stack = vec![root];
    let mut budget = 100_000usize;
    while let Some(node) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;
        for child in node.related_iter(MultiRelationship::Children) {
            if child.node_id().0 < before.0 {
                stack.push(child);
            }
        }
        if node.float_side().is_some() && node.node_id().0 < before.0 {
            out.push(node);
        }
    }
    out
}

/// `(left, right)` px insets that floats impose on `text`'s first line, in its
/// containing block's content coordinates.
fn float_inset(
    text_id: NodeId,
    text: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> (Subpixel, Subpixel) {
    let zero = (Subpixel::ZERO, Subpixel::ZERO);
    if !text.has_floats() {
        return zero;
    }

    // Containing block: absolute content-left + content width.
    let cb = nearest_block_ancestor(text);
    let cb_id = cb.node_id();
    let cb_box_left = offset_query(cb.as_ref(), Axis::Horizontal)
        .and_then(|f| resolve(f, cb_id, cb.as_ref()))
        .unwrap_or(Subpixel::ZERO);
    let cb_pl = cb
        .get_property(&PropertyId::PaddingLeft)
        .unwrap_or(Subpixel::ZERO);
    let cb_bl = cb
        .get_property(&PropertyId::BorderLeftWidth)
        .unwrap_or(Subpixel::ZERO);
    let cb_left = cb_box_left + cb_pl + cb_bl;
    let cb_content_w = content_size_query(cb.as_ref(), Axis::Horizontal)
        .and_then(|f| resolve(f, cb_id, cb.as_ref()))
        .unwrap_or(Subpixel::ZERO);
    let cb_right = cb_left + cb_content_w;

    // The text's first-line top (absolute y).
    let Some(ty) = offset_query(text, Axis::Vertical).and_then(|f| resolve(f, text_id, text))
    else {
        return zero;
    };

    let mut left = Subpixel::ZERO;
    let mut right = Subpixel::ZERO;
    for float in collect_floats(text, text_id) {
        let fid = float.node_id();
        let fy = offset_query(float.as_ref(), Axis::Vertical)
            .and_then(|f| resolve(f, fid, float.as_ref()))
            .unwrap_or(Subpixel::ZERO);
        let fh = size_query(float.as_ref(), Axis::Vertical)
            .and_then(|f| resolve(f, fid, float.as_ref()))
            .unwrap_or(Subpixel::ZERO);
        // The float must straddle the text's first line.
        if !(fy <= ty && ty < fy + fh) {
            continue;
        }
        let fx = offset_query(float.as_ref(), Axis::Horizontal)
            .and_then(|f| resolve(f, fid, float.as_ref()))
            .unwrap_or(Subpixel::ZERO);
        let fw = size_query(float.as_ref(), Axis::Horizontal)
            .and_then(|f| resolve(f, fid, float.as_ref()))
            .unwrap_or(Subpixel::ZERO);
        match float.float_side() {
            Some(FloatSide::Left) => {
                let intrude = (fx + fw - cb_left).max(Subpixel::ZERO).min(cb_content_w);
                left = left.max(intrude);
            }
            Some(FloatSide::Right) => {
                let intrude = (cb_right - fx).max(Subpixel::ZERO).min(cb_content_w);
                right = right.max(intrude);
            }
            None => {}
        }
    }
    (left, right)
}

/// Distance from a BFC root's content top to the bottom margin edge of the
/// lowest float it contains (≥ 0; zero if it contains none). Walks the root's
/// subtree, scoped to its own BFC: a float is counted but not descended into,
/// and a nested BFC (its own root) is skipped entirely since it contains its
/// own floats. Used to grow the root's content height so floats don't spill out.
fn float_contain_bottom(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    if !styler.has_floats() {
        return Some(Subpixel::ZERO);
    }

    // Absolute content-top of this root (border-box top + border + padding).
    let root_top = offset_query(styler, Axis::Vertical)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let pt = styler
        .get_property(&PropertyId::PaddingTop)
        .unwrap_or(Subpixel::ZERO);
    let bt = styler
        .get_property(&PropertyId::BorderTopWidth)
        .unwrap_or(Subpixel::ZERO);
    let content_top = root_top + pt + bt;

    let mut max_bottom = content_top;
    let mut stack: Vec<Styler> = styler.related_iter(MultiRelationship::Children);
    let mut budget = 100_000usize;
    while let Some(n) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;

        if n.float_side().is_some() {
            // The float's margin-box bottom (absolute).
            let fid = n.node_id();
            let fy = offset_query(n.as_ref(), Axis::Vertical)
                .and_then(|f| resolve(f, fid, n.as_ref()))
                .unwrap_or(Subpixel::ZERO);
            let fh = size_query(n.as_ref(), Axis::Vertical)
                .and_then(|f| resolve(f, fid, n.as_ref()))
                .unwrap_or(Subpixel::ZERO);
            let mb = n
                .get_property(&PropertyId::MarginBottom)
                .unwrap_or(Subpixel::ZERO);
            max_bottom = max_bottom.max(fy + fh + mb);
            // Don't descend into the float (it contains its own floats).
            continue;
        }
        // A nested BFC root contains its own floats — don't descend.
        if establishes_bfc(n.as_ref()) {
            continue;
        }
        for child in n.related_iter(MultiRelationship::Children) {
            stack.push(child);
        }
    }

    Some(max_bottom - content_top)
}
