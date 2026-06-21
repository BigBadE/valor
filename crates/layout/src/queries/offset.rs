//! Offset query - returns formulas for computing absolute position along an axis.
//!
//! Each node's absolute offset = parent's absolute offset + parent's padding
//! + parent's border + local offset within the parent's content area.
//!
//! The local offset is determined by the parent's layout mode (block/flex/grid).
//!
//! Positioned elements override this:
//! - `relative`: normal flow offset + top/left
//! - `absolute`: containing block offset + top/left (containing block = nearest positioned ancestor)
//! - `fixed`: viewport origin + top/left (or right→x for right-anchored)

use lightningcss::properties::position::Position;
use lightningcss::properties::{Property, PropertyId};
use rewrite_core::{
    Axis, Formula, MultiRelationship, NodeId, SingleRelationship, StylerAccess, Subpixel,
};

use super::DisplayType;

/// Imperative batch: assign every child of a container its prefix-sum offset
/// along `axis` — `offset(child_i) = Σ size(child_k)` for `k < i`. A single
/// O(n) left-to-right pass over the container's children replaces the per-item
/// `aggregate!(Sum, PrevSiblings, size_query)` (which re-summed all preceding
/// siblings, making a container O(n²)). Each item reads its value from the
/// shared batch cache in O(1); the batch depends on the container's child set
/// and on each child's size, so a size change recomputes the batch once and the
/// equality cutoff stops unaffected offsets from propagating further.
fn prefix_size_offset(
    axis: Axis,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    let children = parent.related_iter(MultiRelationship::Children);
    let mut out = Vec::with_capacity(children.len());
    let mut running = Subpixel::ZERO;
    for child in &children {
        out.push((child.node_id(), running));
        if let Some(formula) = super::size::size_query(child.as_ref(), axis)
            && let Some(size) = resolve(formula, child.node_id(), child.as_ref())
        {
            running += size;
        }
    }
    Some(out)
}

/// Horizontal prefix-sum offset batch (see [`prefix_size_offset`]).
pub(crate) fn prefix_size_offset_h(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    prefix_size_offset(Axis::Horizontal, styler, resolve)
}

/// Vertical prefix-sum offset batch (see [`prefix_size_offset`]).
pub(crate) fn prefix_size_offset_v(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    prefix_size_offset(Axis::Vertical, styler, resolve)
}

/// Determine the CSS `position` value for a node.
fn position_of(styler: &dyn StylerAccess) -> Position {
    match styler.get_css_property(&PropertyId::Position) {
        Some(Property::Position(pos)) => pos,
        _ => Position::Static,
    }
}

/// Check if a node is a positioned ancestor (position != static).
fn is_positioned(styler: &dyn StylerAccess) -> bool {
    !matches!(position_of(styler), Position::Static)
}

/// Query function that returns a formula for the node's absolute position.
///
/// For `position: static` (default):
///   absolute_offset = parent.absolute_offset + parent.padding + parent.border + local_offset
///
/// For `position: relative`:
///   same as static, plus top/left offset
///
/// For `position: absolute`:
///   containing_block.offset + containing_block.padding + containing_block.border + top/left
///
/// For `position: fixed`:
///   top/left from viewport origin (or right→x computed from viewport width)
///
/// For root-level nodes (no parent display), returns constant 0.
pub fn offset_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    // A `transform: translate(...)` shifts the element (and its whole subtree,
    // since descendants resolve relative to this offset) without affecting flow.
    // Add it on top of the positioned/flow offset. Other transform functions
    // (scale/rotate/matrix) aren't reflected in the box rect here.
    if has_transform_translate(styler) {
        return Some(match axis {
            Axis::Horizontal => compute!(offset_with_translate_h),
            Axis::Vertical => compute!(offset_with_translate_v),
        });
    }
    positioned_offset(styler, axis)
}

/// The element's offset from its position scheme (static/relative/abs/fixed/
/// sticky), before any `transform`.
fn positioned_offset(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    let pos = position_of(styler);

    match pos {
        Position::Fixed => Some(fixed_offset(styler, axis)),
        Position::Absolute => Some(absolute_offset(styler, axis)),
        Position::Relative => Some(relative_offset(styler, axis)),
        Position::Sticky(_) => sticky_offset(styler, axis),
        _ => static_offset(styler, axis),
    }
}

fn offset_with_translate_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    let base = positioned_offset(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
    Some(base + transform_translate(node, styler, resolve, Axis::Horizontal))
}

fn offset_with_translate_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    let base = positioned_offset(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    Some(base + transform_translate(node, styler, resolve, Axis::Vertical))
}

/// True if `transform` contains a translate component.
fn has_transform_translate(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::transform::Transform;
    matches!(
        styler.get_css_property(&PropertyId::Transform(lightningcss::vendor_prefix::VendorPrefix::None)),
        Some(Property::Transform(list, _))
            if list.0.iter().any(|t| matches!(t,
                Transform::Translate(..) | Transform::TranslateX(_) | Transform::TranslateY(_)))
    )
}

/// Total `translate` offset along `axis` in px. Percentages resolve against the
/// element's own border-box size along that axis (CSS Transforms §2).
fn transform_translate(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
    axis: Axis,
) -> Subpixel {
    use lightningcss::properties::transform::Transform;
    let Some(Property::Transform(list, _)) = styler.get_css_property(&PropertyId::Transform(
        lightningcss::vendor_prefix::VendorPrefix::None,
    )) else {
        return Subpixel::ZERO;
    };
    let own = super::size::size_query(styler, axis)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO)
        .to_f32();
    let mut total = 0.0f32;
    for t in &list.0 {
        let comp = match (axis, t) {
            (Axis::Horizontal, Transform::Translate(x, _) | Transform::TranslateX(x)) => Some(x),
            (Axis::Vertical, Transform::Translate(_, y) | Transform::TranslateY(y)) => Some(y),
            _ => None,
        };
        if let Some(lp) = comp {
            total += length_percentage_px(lp, own);
        }
    }
    Subpixel::from_f32(total)
}

/// Resolve a `LengthPercentage` to px given the reference length (for `%`).
fn length_percentage_px(
    lp: &lightningcss::values::length::LengthPercentage,
    reference: f32,
) -> f32 {
    use lightningcss::values::length::{Length, LengthValue};
    use lightningcss::values::percentage::DimensionPercentage;
    match lp {
        DimensionPercentage::Dimension(LengthValue::Px(px)) => *px,
        DimensionPercentage::Percentage(p) => reference * p.0,
        // Non-px units / calc on transforms are uncommon; treat as 0.
        DimensionPercentage::Dimension(_) | DimensionPercentage::Calc(_) => {
            let _ = Length::Value(LengthValue::Px(0.0));
            0.0
        }
    }
}

/// Normal flow offset (position: static).
fn static_offset(_styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    // Fused: a node's static offset = parent offset + parent leading padding +
    // parent leading border + local in-flow offset. Computing it as one
    // `Compute` entry (rather than a 5-node `add!`/`related!` tree) keeps the
    // per-node entry count low while still recording every input as a dep.
    match axis {
        Axis::Horizontal => Some(compute!(fused_static_offset_h)),
        Axis::Vertical => Some(compute!(fused_static_offset_v)),
    }
}

/// Resolve helper alias matching `ComputeFn`'s callback.
type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;

/// Shared body for the fused static offset (see [`static_offset`]).
fn fused_static_offset(
    axis: Axis,
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    if parent.node_id() == node || parent.get_css_property(&PropertyId::Display).is_none() {
        return Some(Subpixel::ZERO);
    }
    let (pad, border) = match axis {
        Axis::Horizontal => (css_prop!(PaddingLeft), css_prop!(BorderLeftWidth)),
        Axis::Vertical => (css_prop!(PaddingTop), css_prop!(BorderTopWidth)),
    };
    let parent_offset = offset_query(parent.as_ref(), axis)
        .and_then(|formula| resolve(formula, parent.node_id(), parent.as_ref()))
        .unwrap_or(Subpixel::ZERO);
    let parent_pad = resolve(pad, parent.node_id(), parent.as_ref()).unwrap_or(Subpixel::ZERO);
    let parent_border =
        resolve(border, parent.node_id(), parent.as_ref()).unwrap_or(Subpixel::ZERO);
    let local = local_offset_query(styler, axis)
        .and_then(|formula| resolve(formula, node, styler))
        .unwrap_or(Subpixel::ZERO);
    Some(parent_offset + parent_pad + parent_border + local)
}

fn fused_static_offset_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    fused_static_offset(Axis::Horizontal, node, styler, resolve)
}

fn fused_static_offset_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    fused_static_offset(Axis::Vertical, node, styler, resolve)
}

/// Relative positioning: normal flow + top/left offset.
///
/// Uses a self-referential query: resolves `static_offset_query` for the
/// current node (which computes the normal flow position), then adds top/left.
fn relative_offset(_styler: &dyn StylerAccess, axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => add!(
            related!(Self_, static_offset_query, Axis::Horizontal),
            css_prop!(Left),
        ),
        Axis::Vertical => add!(
            related!(Self_, static_offset_query, Axis::Vertical),
            css_prop!(Top),
        ),
    }
}

/// Query function that always computes the static (normal flow) offset,
/// ignoring the element's own `position` property. Used by `relative_offset`
/// to get the base position before adding top/left.
fn static_offset_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    static_offset(styler, axis)
}

/// Sticky positioning: normal flow position (CSS Position §2.3).
///
/// A sticky element occupies its normal flow position. The inset values
/// (top/left/right/bottom) define scroll-triggered constraints that only
/// take effect when the element's scroll container is actively scrolled.
/// Without scroll state, sticky is identical to static positioning.
///
/// Full scroll-aware clamping will be added when the scroll infrastructure
/// feeds scroll offsets into the formula resolver.
fn sticky_offset(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    static_offset(styler, axis)
}

/// Fixed positioning: offset from viewport origin.
fn fixed_offset(styler: &dyn StylerAccess, axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => {
            // If `left` is set, use it. If `right` is set, compute from viewport width.
            if styler.get_css_property(&PropertyId::Left).is_some() {
                css_prop!(Left)
            } else if styler.get_css_property(&PropertyId::Right).is_some() {
                sub!(
                    viewport_width!(),
                    css_prop!(Right),
                    related!(Self_, super::size::size_query, Axis::Horizontal),
                )
            } else {
                constant!(Subpixel::ZERO)
            }
        }
        Axis::Vertical => {
            if styler.get_css_property(&PropertyId::Top).is_some() {
                css_prop!(Top)
            } else if styler.get_css_property(&PropertyId::Bottom).is_some() {
                sub!(
                    viewport_height!(),
                    css_prop!(Bottom),
                    related!(Self_, super::size::size_query, Axis::Vertical),
                )
            } else {
                constant!(Subpixel::ZERO)
            }
        }
    }
}

/// Absolute positioning: offset from the nearest positioned ancestor.
///
/// Walks up the parent chain to find the containing block (nearest ancestor
/// with position != static). Falls back to the viewport if none found.
fn absolute_offset(styler: &dyn StylerAccess, axis: Axis) -> &'static Formula {
    // Check if the parent is the containing block (positioned).
    let parent = styler.related(SingleRelationship::Parent);
    let parent_is_root = parent.node_id() == styler.node_id()
        || parent.get_css_property(&PropertyId::Display).is_none();

    if parent_is_root {
        // No positioned ancestor → position from viewport origin
        return match axis {
            Axis::Horizontal => css_prop!(Left),
            Axis::Vertical => css_prop!(Top),
        };
    }

    if is_positioned(parent.as_ref()) {
        // Parent is the containing block. Anchor by the leading inset
        // (left/top) when it's definite; otherwise, if the trailing inset
        // (right/bottom) is definite, anchor from that edge.
        return match axis {
            Axis::Horizontal => {
                if !inset_is_definite(styler, &PropertyId::Left)
                    && inset_is_definite(styler, &PropertyId::Right)
                {
                    compute!(abs_offset_trailing_h)
                } else {
                    add!(
                        related!(Parent, offset_query, Axis::Horizontal),
                        related_val!(Parent, css_prop!(PaddingLeft)),
                        related_val!(Parent, css_prop!(BorderLeftWidth)),
                        css_prop!(Left),
                    )
                }
            }
            Axis::Vertical => {
                if !inset_is_definite(styler, &PropertyId::Top)
                    && inset_is_definite(styler, &PropertyId::Bottom)
                {
                    compute!(abs_offset_trailing_v)
                } else {
                    add!(
                        related!(Parent, offset_query, Axis::Vertical),
                        related_val!(Parent, css_prop!(PaddingTop)),
                        related_val!(Parent, css_prop!(BorderTopWidth)),
                        css_prop!(Top),
                    )
                }
            }
        };
    }

    // Parent is not positioned — the containing block is further up.
    // Use the parent's offset query to "pass through" the parent's
    // contribution, then add the absolute position offsets.
    // Since we can't walk arbitrary ancestors in a static formula tree,
    // we propagate through the parent's offset and add top/left.
    match axis {
        Axis::Horizontal => add!(
            related!(Parent, offset_query, Axis::Horizontal),
            related_val!(Parent, css_prop!(PaddingLeft)),
            related_val!(Parent, css_prop!(BorderLeftWidth)),
            css_prop!(Left),
        ),
        Axis::Vertical => add!(
            related!(Parent, offset_query, Axis::Vertical),
            related_val!(Parent, css_prop!(PaddingTop)),
            related_val!(Parent, css_prop!(BorderTopWidth)),
            css_prop!(Top),
        ),
    }
}

/// True if an inset (`top`/`right`/`bottom`/`left`) is a definite length or
/// percentage (not `auto`/absent) — i.e. it actually anchors that edge.
fn inset_is_definite(styler: &dyn StylerAccess, prop_id: &PropertyId<'static>) -> bool {
    use lightningcss::values::length::LengthPercentageOrAuto::LengthPercentage as LP;
    matches!(
        styler.get_css_property(prop_id),
        Some(
            Property::Left(LP(_))
                | Property::Right(LP(_))
                | Property::Top(LP(_))
                | Property::Bottom(LP(_))
        )
    )
}

/// Horizontal offset of a `right`-anchored absolutely-positioned box (no
/// definite `left`): x = parent content-right edge − `right` − own border-box
/// width.
fn abs_offset_trailing_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    let parent_x = offset_query(p, Axis::Horizontal)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let parent_w = super::size::size_query(p, Axis::Horizontal)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let ppr = resolve(css_prop!(PaddingRight), pid, p).unwrap_or(Subpixel::ZERO);
    let pbr = resolve(css_prop!(BorderRightWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let elem_w = super::size::size_query(styler, Axis::Horizontal)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let right = resolve(css_prop!(Right), node, styler).unwrap_or(Subpixel::ZERO);
    Some(parent_x + parent_w - ppr - pbr - elem_w - right)
}

/// Vertical offset of a `bottom`-anchored absolutely-positioned box (no definite
/// `top`): y = parent content-bottom edge − `bottom` − own border-box height.
fn abs_offset_trailing_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    let parent_y = offset_query(p, Axis::Vertical)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let parent_h = super::size::size_query(p, Axis::Vertical)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let ppb = resolve(css_prop!(PaddingBottom), pid, p).unwrap_or(Subpixel::ZERO);
    let pbb = resolve(css_prop!(BorderBottomWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let elem_h = super::size::size_query(styler, Axis::Vertical)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let bottom = resolve(css_prop!(Bottom), node, styler).unwrap_or(Subpixel::ZERO);
    Some(parent_y + parent_h - ppb - pbb - elem_h - bottom)
}

/// Local offset for an inline child within a block parent.
///
/// Inline children flow horizontally: x = `text-align` shift + sum of previous
/// siblings' widths; y = 0 (single-line simplification).
fn inline_child_offset(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => compute!(inline_child_offset_h),
        Axis::Vertical => constant!(Subpixel::ZERO),
    }
}

/// `text-align` shift factor for inline content: 0 (start/left/justify), 0.5
/// (center), 1.0 (end/right). `text-align` inherits, so a node carries its
/// block's value. Returns `0.0` when absent (the default is start = left).
fn text_align_factor(styler: &dyn StylerAccess) -> f32 {
    use lightningcss::properties::text::TextAlign;
    match styler.get_css_property(&PropertyId::TextAlign) {
        Some(Property::TextAlign(TextAlign::Center)) => 0.5,
        Some(Property::TextAlign(TextAlign::Right | TextAlign::End)) => 1.0,
        _ => 0.0,
    }
}

/// Whether `styler`'s immediately-preceding sibling is inline-level (a plain
/// inline element or an inline-block), meaning this node shares its line and
/// must advance past it. Returns `false` for a first child (no prev sibling).
fn follows_inline_level_sibling(styler: &dyn StylerAccess) -> bool {
    let prev = styler.related(SingleRelationship::PrevSibling);
    if prev.node_id() == styler.node_id() {
        return false;
    }
    super::is_inline_block(prev.as_ref())
        || matches!(
            super::DisplayType::of_element(prev.as_ref()),
            Some(DisplayType::Inline)
        )
}

/// Horizontal local offset of an inline-level child = `text-align` shift + sum
/// of previous siblings' inline widths. The shift is `factor × free space`,
/// where free space is the parent content width minus the line's total inline
/// width (single-line approximation). Left/start (`factor == 0`) keeps the plain
/// prefix sum, so default-aligned content is unchanged.
fn inline_child_offset_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    let prev = resolve(
        aggregate!(Sum, PrevSiblings, super::size::size_query, Axis::Horizontal),
        node,
        styler,
    )
    .unwrap_or(Subpixel::ZERO);

    let indent = super::block::first_line_indent_px(node, styler, resolve);

    let factor = text_align_factor(styler);
    if factor == 0.0 {
        return Some(prev + indent);
    }

    // Line width = prev + self + following siblings (the inline content total).
    let self_w = super::size::size_query(styler, Axis::Horizontal)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let next = resolve(
        aggregate!(Sum, NextSiblings, super::size::size_query, Axis::Horizontal),
        node,
        styler,
    )
    .unwrap_or(Subpixel::ZERO);
    let line = prev + self_w + next;

    // Parent content width.
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    let pw = super::size::size_query(p, Axis::Horizontal)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let pl = resolve(css_prop!(PaddingLeft), pid, p).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), pid, p).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let content_w = pw - pl - pr - bl - br;

    let free = (content_w - line).max(Subpixel::ZERO);
    let shift = Subpixel::from_f32(free.to_f32() * factor);
    Some(shift + prev + indent)
}

/// Vertical offset of a text run whose `line-height` exceeds its glyph box: the
/// run's normal-flow position plus the half-leading that centers it in the line
/// box. (`size_query` returns the glyph height for such a run, so this offset
/// keeps it vertically centered within the taller line.)
fn text_offset_v_half_leading(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    let base = resolve(
        super::block::block_offset(styler, Axis::Vertical),
        node,
        styler,
    )?;
    let lead = resolve(half_leading!(), node, styler).unwrap_or(Subpixel::ZERO);
    Some(base + lead)
}

/// Local offset within parent's content area, based on parent's layout mode.
///
/// If the child is an inline element inside a block parent, use inline
/// flow positioning (horizontal stacking) instead of the parent's
/// default block stacking.
///
/// If the child is a block element inside an inline parent (block-in-inline,
/// CSS 2.2 §9.2.1.1), use block stacking relative to the nearest block
/// container ancestor.
fn local_offset_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    // Block-in-inline: position as a block child of the block container.
    if super::is_block_in_inline(styler) {
        return Some(super::block::block_offset(styler, axis));
    }

    let parent = styler.related(SingleRelationship::Parent);
    let parent_display = DisplayType::of(parent.as_ref())?;

    // Inline formatting context with an atomic inline on the line (checked before
    // the inline-block routing below, which would otherwise claim both axes): an
    // inline-level item — text, inline, or inline-block — is laid out by the
    // baseline line-box model. Vertically it sits at `Σ prev-lines + lineBaseline
    // − ownAscent` (baseline-aligned, wrapped lines stacked); horizontally it is
    // the prefix sum of *same-line* previous siblings' widths (so wrapped items
    // restart at x = 0 on their line).
    if matches!(parent_display, DisplayType::Block)
        && (styler.is_intrinsic()
            || super::is_inline_block(styler)
            || matches!(DisplayType::of_element(styler), Some(DisplayType::Inline)))
        && super::block::block_has_atomic_inline(parent.as_ref())
    {
        match axis {
            Axis::Vertical => return Some(super::block::inline_baseline_offset_v()),
            // Default (left/start) alignment uses the wrap-aware same-line prefix
            // sum. A non-default `text-align` falls through to the alignment path
            // below (which shifts by the free space).
            Axis::Horizontal if text_align_factor(styler) == 0.0 => {
                return Some(super::block::inline_item_x_offset());
            }
            Axis::Horizontal => {}
        }
    }

    // Inline parent containing block children: the inline acts as a block
    // container, so children use block stacking (CSS 2.2 §9.2.1.1).
    if matches!(parent_display, DisplayType::Inline)
        && super::inline_contains_block(parent.as_ref())
    {
        return Some(super::block::block_offset(styler, axis));
    }

    // Check if this child is inline within a block parent.
    // If the inline contains block children, it's treated as block-level
    // and uses block offset instead of inline flow (CSS 2.2 §9.2.1.1).
    if matches!(parent_display, DisplayType::Block) && !styler.is_intrinsic() {
        // Inline-level children of a block flow horizontally: a plain inline that
        // doesn't wrap a block, OR an inline-block (which `DisplayType` folds to
        // Block but is inline-level for flow — it lines up with its siblings).
        let inline_flow = matches!(DisplayType::of_element(styler), Some(DisplayType::Inline))
            && !super::inline_contains_block(styler);
        if inline_flow || super::is_inline_block(styler) {
            return Some(inline_child_offset(axis));
        }
    }

    // Intrinsic text in a block, routed through inline flow (prefix-sum of
    // previous siblings' widths) when either:
    //   * `text-align` is non-default (centered/right text shifts), or
    //   * the text follows an inline-level sibling (e.g. an inline-block), so it
    //     must advance past it on the same line rather than sitting at x=0.
    // A lone / first text run has no previous siblings, so the prefix sum is 0 —
    // identical to `block_offset` — keeping the common case unchanged.
    if axis == Axis::Horizontal
        && styler.is_intrinsic()
        && matches!(parent_display, DisplayType::Block)
        && (text_align_factor(styler) != 0.0 || follows_inline_level_sibling(styler))
    {
        return Some(inline_child_offset(Axis::Horizontal));
    }

    // A text run whose `line-height` exceeds its glyph box sits half-leading
    // below the line-box top (so the text is vertically centered in the line).
    // `size_query` returns the glyph height for such a run; offset it to match.
    if axis == Axis::Vertical
        && styler.is_intrinsic()
        && super::has_explicit_line_height(styler)
    {
        return Some(compute!(text_offset_v_half_leading));
    }

    parent_display.offset(styler, axis)
}
