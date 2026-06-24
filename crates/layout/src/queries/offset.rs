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
use rewrite_core::{Axis, Formula, NodeId, SingleRelationship, StylerAccess, Subpixel};

use super::DisplayType;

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
    let base =
        positioned_offset(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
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
    // Stop at the tree root: either this node is the root (self-parented) or its
    // parent is the document root (which is self-parented). Previously this also
    // bailed whenever the parent had no cascaded `display` — but that wrongly
    // fired for custom/unknown elements (e.g. `<react-partial>`), which default
    // to `display:inline` and DO establish a position for their children. That
    // bug pinned every such element's subtree to offset 0.
    let parent_is_root = {
        let grandparent = parent.as_ref().related(SingleRelationship::Parent);
        grandparent.node_id() == parent.node_id()
    };
    if parent.node_id() == node || parent_is_root {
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
    let mut local = local_offset_query(styler, axis)
        .and_then(|formula| resolve(formula, node, styler))
        .unwrap_or(Subpixel::ZERO);
    // A float to the left shifts the inline start of an adjacent text run. The
    // matching width narrowing happens in inline measurement (the float inset is
    // threaded into `InlineMeasure`); here we move the run's x to the float edge.
    if axis == Axis::Horizontal && styler.is_intrinsic() && styler.has_floats() {
        local += resolve(&super::float::FLOAT_INSET_LEFT, node, styler).unwrap_or(Subpixel::ZERO);
    }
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

/// Sticky positioning (CSS Position §3.6): the element keeps its normal-flow
/// position until the scroll-port edge (offset by the relevant `top`/`bottom`/
/// `left`/`right` inset) would cross it, then sticks to that edge — but never
/// leaves its containing block. At scroll 0 with no inset crossing this is
/// exactly the static flow position, so a static render is unaffected. Only the
/// block (vertical) axis is scroll-driven (the common case).
fn sticky_offset(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    let (start_id, end_id) = sticky_inset_ids(axis);
    if styler.get_css_property(start_id).is_none() && styler.get_css_property(end_id).is_none() {
        return static_offset(styler, axis);
    }
    Some(match axis {
        Axis::Horizontal => compute!(fused_sticky_offset_h),
        Axis::Vertical => compute!(fused_sticky_offset_v),
    })
}

/// The leading/trailing inset property ids for a sticky element on `axis`.
fn sticky_inset_ids(axis: Axis) -> (&'static PropertyId<'static>, &'static PropertyId<'static>) {
    match axis {
        Axis::Horizontal => (&PropertyId::Left, &PropertyId::Right),
        Axis::Vertical => (&PropertyId::Top, &PropertyId::Bottom),
    }
}

/// CSS sticky clamp along one axis, all values in document coordinates.
///
/// `flow` is the element's normal-flow start; `size` its border-box size;
/// `scroll` the scroll-port's leading edge (how far the document has scrolled);
/// `vp` the scroll-port size; `cb_start`/`cb_end` the containing block's content
/// edges; `start`/`end` the leading/trailing insets if set.
fn sticky_clamp(
    flow: f32,
    size: f32,
    scroll: f32,
    vp: f32,
    cb_start: f32,
    cb_end: f32,
    start: Option<f32>,
    end: Option<f32>,
) -> f32 {
    let mut pos = flow;
    if let Some(s) = start {
        // Stick to `scroll + s` once the element would scroll past it, but never
        // past the containing block's trailing edge.
        pos = pos.max(scroll + s).min((cb_end - size).max(cb_start));
    }
    if let Some(e) = end {
        // Stick to the scroll-port's trailing edge minus the inset, but not
        // before the containing block's leading edge.
        pos = pos.min(scroll + vp - e - size).max(cb_start);
    }
    pos
}

fn fused_sticky_offset_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    fused_sticky_offset(Axis::Horizontal, node, styler, resolve)
}

fn fused_sticky_offset_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    fused_sticky_offset(Axis::Vertical, node, styler, resolve)
}

fn fused_sticky_offset(
    axis: Axis,
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    // Normal-flow position (document coords) — the base the clamp pins around.
    let flow = static_offset(styler, axis).and_then(|f| resolve(f, node, styler))?;

    let (start_id, end_id) = sticky_inset_ids(axis);
    let start = styler.get_property(start_id).map(|s| s.to_f32());
    let end = styler.get_property(end_id).map(|s| s.to_f32());
    if start.is_none() && end.is_none() {
        return Some(flow);
    }

    let size = super::size::size_query(styler, axis)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO)
        .to_f32();
    // Only the block (vertical) axis tracks document scroll. Record the scroll
    // dependency so `set_scroll` invalidates this sticky offset.
    let (scroll, vp) = match axis {
        Axis::Vertical => {
            rewrite_core::record_scroll_read();
            (
                styler.viewport_scroll().to_f32(),
                styler.viewport_height() as f32,
            )
        }
        Axis::Horizontal => (0.0, styler.viewport_width() as f32),
    };

    // Containing block = the parent's content box, in document coordinates.
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    let p_off = offset_query(p, axis)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let (lead_pad, lead_border) = match axis {
        Axis::Horizontal => (css_prop!(PaddingLeft), css_prop!(BorderLeftWidth)),
        Axis::Vertical => (css_prop!(PaddingTop), css_prop!(BorderTopWidth)),
    };
    let pad = resolve(lead_pad, pid, p).unwrap_or(Subpixel::ZERO);
    let border = resolve(lead_border, pid, p).unwrap_or(Subpixel::ZERO);
    let cb_start = (p_off + pad + border).to_f32();
    let p_content = super::size::content_size_query(p, axis)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO)
        .to_f32();
    let cb_end = cb_start + p_content;

    Some(Subpixel::from_f32(sticky_clamp(
        flow.to_f32(),
        size,
        scroll,
        vp,
        cb_start,
        cb_end,
        start,
        end,
    )))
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
        // The block axis is scroll-aware: a fixed element's document-space y is
        // `scroll + (top | viewport_height − bottom − size | 0)`, so it stays
        // pinned to the viewport as the page scrolls. At scroll 0 this is the
        // plain inset (a static render is unchanged).
        Axis::Vertical => compute!(fixed_offset_v),
    }
}

fn fixed_offset_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel> {
    let base = if styler.get_css_property(&PropertyId::Top).is_some() {
        resolve(css_prop!(Top), node, styler).unwrap_or(Subpixel::ZERO)
    } else if styler.get_css_property(&PropertyId::Bottom).is_some() {
        let vh = Subpixel::from_px(styler.viewport_height() as i32);
        let bottom = resolve(css_prop!(Bottom), node, styler).unwrap_or(Subpixel::ZERO);
        let size = super::size::size_query(styler, Axis::Vertical)
            .and_then(|f| resolve(f, node, styler))
            .unwrap_or(Subpixel::ZERO);
        vh - bottom - size
    } else {
        Subpixel::ZERO
    };
    // Record the scroll dependency so `set_scroll` invalidates this fixed offset.
    rewrite_core::record_scroll_read();
    Some(styler.viewport_scroll() + base)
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
    // A floated element's x accounts for earlier same-side floats on its line
    // (left floats stack rightward, right floats stack leftward from the content
    // edge). Its vertical position stays the normal block flow.
    if axis == Axis::Horizontal && styler.float_side().is_some() {
        return Some(&super::float::FLOAT_X);
    }

    // Block-in-inline: position as a block child of the block container.
    if super::is_block_in_inline(styler) {
        return Some(super::block::block_offset(styler, axis));
    }

    let parent = styler.related(SingleRelationship::Parent);
    let parent_display = DisplayType::of(parent.as_ref())?;

    // Multi-column item: an in-flow child of a multicol container is positioned
    // by the balancing pass (its column's x, its within-column y), not by normal
    // block stacking. Gated on `has_columns` so non-multicol pages skip the probe.
    if styler.has_columns()
        && !super::multicol::is_out_of_flow(styler)
        && super::multicol::is_multicol_container(parent.as_ref())
    {
        return Some(super::multicol::item_offset(axis));
    }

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
    if axis == Axis::Vertical && styler.is_intrinsic() && super::has_explicit_line_height(styler) {
        return Some(compute!(text_offset_v_half_leading));
    }

    parent_display.offset(styler, axis)
}

#[cfg(test)]
mod sticky_tests {
    use super::sticky_clamp;

    // A top-stuck element: flow at 100, 50 tall, top:10, containing block 0..1000,
    // viewport 800.
    #[test]
    fn top_sticky_unscrolled_keeps_flow() {
        // Not scrolled past the stick point → stays at its flow position.
        let pos = sticky_clamp(100.0, 50.0, 0.0, 800.0, 0.0, 1000.0, Some(10.0), None);
        assert_eq!(pos, 100.0);
    }

    #[test]
    fn top_sticky_sticks_when_scrolled() {
        // Scrolled 200px: the element pins at scroll + top = 210.
        let pos = sticky_clamp(100.0, 50.0, 200.0, 800.0, 0.0, 1000.0, Some(10.0), None);
        assert_eq!(pos, 210.0);
    }

    #[test]
    fn top_sticky_clamped_to_containing_block_bottom() {
        // Scrolled far enough that scroll+top (990) would leave the containing
        // block; clamp to cb_end − size = 950.
        let pos = sticky_clamp(100.0, 50.0, 980.0, 800.0, 0.0, 1000.0, Some(10.0), None);
        assert_eq!(pos, 950.0);
    }

    #[test]
    fn bottom_sticky_sticks_to_viewport_bottom() {
        // bottom:10, viewport 800 → pins at scroll + 800 − 10 − 50 = scroll + 740.
        // Flow 100 is above that at scroll 0, so it stays at flow.
        let unscrolled = sticky_clamp(100.0, 50.0, 0.0, 800.0, 0.0, 2000.0, None, Some(10.0));
        assert_eq!(unscrolled, 100.0);
        // Flow far below the viewport bottom → pinned up to scroll+740.
        let pinned = sticky_clamp(2000.0, 50.0, 0.0, 800.0, 0.0, 5000.0, None, Some(10.0));
        assert_eq!(pinned, 740.0);
    }

    #[test]
    fn no_insets_is_flow() {
        let pos = sticky_clamp(123.0, 50.0, 400.0, 800.0, 0.0, 1000.0, None, None);
        assert_eq!(pos, 123.0);
    }
}
