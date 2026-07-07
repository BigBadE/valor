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

/// Whether `width` resolves to a definite value (a length or percentage), as
/// required for auto-margin centering (CSS 2.2 §10.3.3). A specified but
/// indefinite width — `auto`, `min/max/fit-content`, `stretch` — does NOT count:
/// such boxes fill (or shrink-to-fit against) their container, so auto margins
/// resolve to 0 rather than centering. Treating `width:auto` as "explicit" was
/// the bug that centered full-width blocks at half the container width.
fn has_explicit_width(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::Property;
    use lightningcss::properties::size::Size;
    matches!(
        styler.get_css_property(&PropertyId::Width),
        Some(Property::Width(
            Size::LengthPercentage(_) | Size::FitContentFunction(_)
        ))
    )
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
    // Used widths are never negative: when margins exceed the available space the
    // border-box collapses to 0, not a negative width (CSS 2.2 §10.3.3).
    Some((avail - ml - mr).max(Subpixel::ZERO))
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
    // Out-of-flow children (`position: absolute`/`fixed`, or floats) are not part
    // of the inline flow: they must NOT force a line break the way an in-flow
    // block child does (returning `None` would). Contribute zero advance so the
    // following in-flow content stays on the same line — otherwise a blockified
    // out-of-flow inline (e.g. a `.sr-only` span, now block-level per Display
    // §2.7) would open an empty line whose strut floor adds a phantom line's
    // height to the container. Their own box is still laid out and positioned.
    if super::is_out_of_flow(styler) || styler.float_side().is_some() {
        return Some(constant!(Subpixel::ZERO));
    }
    // An atomic inline (inline-block OR an inline replaced element such as an
    // `<svg>`/`<img>` icon) sits *on* the line contributing its own border-box
    // width to the line advance, rather than being measured as a text run. Check
    // this before the plain-`Inline` branch so a replaced inline svg takes its
    // box width, not a font-metric measurement.
    if super::is_atomic_inline(styler) {
        return super::size::size_query(styler, Axis::Horizontal);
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
    // A float is out of normal flow: it does not contribute to its container's
    // content height (the container does not expand to enclose floats — that is
    // why `clear`/clearfix exist). Its own box is still laid out and positioned.
    if styler.float_side().is_some() {
        return Some(constant!(Subpixel::ZERO));
    }
    // Absolutely-positioned and fixed children are out of flow too: they don't
    // contribute to their containing block's content height (CSS 2.2 §10.6.3).
    // Their own box is still laid out against the containing block.
    if super::multicol::is_out_of_flow(styler) {
        return Some(constant!(Subpixel::ZERO));
    }
    // `display:none` children contribute no height. Returning `None` here (rather
    // than letting the height resolve to None via the child's separately-cached
    // size entry) makes a `display` toggle reflow the container: the
    // `DisplayType::of_element` read records the aggregate's dependency on this
    // child's display, and skipping avoids reading the child's stale height entry.
    // An atomic inline (inline-block or an inline replaced `<svg>`/`<img>`)
    // contributes its own margin-box height to the line, not a font line box.
    if super::is_atomic_inline(styler) {
        return margin_box_size_query(styler, Axis::Vertical);
    }
    // An inline element that itself CONTAINS a block child (`<a><div>…`) is broken
    // around that block and sized like a block (CSS 2.2 §9.2.1.1) — its size query
    // already routes to `block_size`. Its height contribution to the container is
    // therefore its own (block-derived) box height, not a font line box, so a
    // flex item / block wrapping such an anchor grows to the block's height (the
    // Stripe `a.hds-link` wraps a `<div>` around its logo `<svg>`).
    if matches!(
        super::DisplayType::of_element(styler),
        Some(super::DisplayType::Inline)
    ) && super::inline_contains_block(styler)
    {
        return collapsed_margin_box_height(styler);
    }
    match super::DisplayType::of_element(styler) {
        None => None,
        // Inline elements are inline content.
        Some(super::DisplayType::Inline) => Some(inline_height!()),
        // Block-level children use height with sibling margin collapse.
        Some(_) => collapsed_margin_box_height(styler),
    }
}

/// Per-child ascent (height above the line's baseline) for the baseline-aware
/// line-box model. Text/inline → font ascent; an inline-block (default
/// `vertical-align: baseline`) sits with its bottom margin edge on the baseline,
/// so its whole margin-box height is ascent; a block child (forces its own line)
/// contributes its full margin-collapsed height as ascent, 0 descent.
fn block_child_ascent_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if styler.is_intrinsic() {
        return Some(inline_baseline!());
    }
    // Out-of-flow children contribute nothing to the line box (see
    // `inline_main_size_query`): zero ascent so they neither raise the line nor
    // trip the per-line strut floor.
    if super::is_out_of_flow(styler) || styler.float_side().is_some() {
        return Some(constant!(Subpixel::ZERO));
    }
    // `<br>` carries the line's font metrics so it spans the full line box and
    // its baseline matches the strut (sits at the line top, y = 0).
    if styler.forces_line_break_after() {
        return Some(&STRUT_ASCENT);
    }
    match super::DisplayType::of_element(styler) {
        None => None,
        Some(super::DisplayType::Inline) => Some(compute!(inline_item_va_ascent)),
        Some(_) => {
            if super::is_atomic_inline(styler) {
                Some(compute!(inline_item_va_ascent))
            } else {
                collapsed_margin_box_height(styler)
            }
        }
    }
}

/// Ascent of an inline-block for baseline alignment. Per CSS, its baseline is the
/// baseline of its last in-flow line box (its inline content), offset by the top
/// margin/border/padding; if it has no in-flow line box (empty or replaced), the
/// baseline is the bottom margin edge, i.e. the full margin-box height.
fn inline_block_ascent(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    // `<select>` shows its selected option's text; its baseline is that text's
    // baseline (border-top + control inset + font ascent), even though the
    // option elements are `display:none`.
    if styler.tag_name().as_deref() == Some("select") {
        let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
        let ascent = styler
            .measure_text("x", None)
            .map_or(Subpixel::ZERO, |m| Subpixel::from_f32(m.ascent));
        // Half the vertical control inset sits above the text.
        return Some(bt + Subpixel::from_f32(1.0) + ascent);
    }
    // A replaced element (an inline `<svg>`/`<img>`) has no in-flow line box of
    // its own, so its baseline is its bottom margin edge — the whole margin-box
    // height is ascent. Skip the inner-baseline path, which would otherwise read
    // a spurious font baseline and place the box too high (Stripe `a.hds-link`:
    // the svg sat on the text baseline, over-tall div + mispositioned icon).
    if !styler.is_replaced()
        && let Some(inner) = resolve(inline_baseline!(), node, styler)
    {
        let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
        let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
        let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
        return Some(inner + mt + bt + pt);
    }
    margin_box_size_query(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))
}

/// Descent of an inline-block below its baseline = margin-box height − ascent
/// (clamped ≥ 0), so a box whose baseline sits above its bottom contributes the
/// remainder below the line's baseline.
fn inline_block_descent(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let margin_box = margin_box_size_query(styler, Axis::Vertical)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    let ascent = inline_block_ascent(node, styler, resolve).unwrap_or(Subpixel::ZERO);
    Some((margin_box - ascent).max(Subpixel::ZERO))
}

/// The element's `vertical-align` keyword (default `baseline`). `Length`/`%`
/// values are treated as baseline for now.
fn vertical_align_kw(
    styler: &dyn StylerAccess,
) -> lightningcss::properties::font::VerticalAlignKeyword {
    use lightningcss::properties::font::{VerticalAlign, VerticalAlignKeyword};
    match styler.get_css_property(&PropertyId::VerticalAlign) {
        Some(lightningcss::properties::Property::VerticalAlign(VerticalAlign::Keyword(k))) => k,
        _ => VerticalAlignKeyword::Baseline,
    }
}

/// The item's baseline-relative ascent/descent (before `vertical-align`): an
/// inline-block uses its internal baseline / margin box; an inline element uses
/// its inline content's baseline.
fn item_base_a_d(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> (Subpixel, Subpixel) {
    if super::is_atomic_inline(styler) {
        (
            inline_block_ascent(node, styler, resolve).unwrap_or(Subpixel::ZERO),
            inline_block_descent(node, styler, resolve).unwrap_or(Subpixel::ZERO),
        )
    } else {
        (
            resolve(inline_baseline!(), node, styler).unwrap_or(Subpixel::ZERO),
            resolve(inline_descent!(), node, styler).unwrap_or(Subpixel::ZERO),
        )
    }
}

/// Parent line's font metrics (ascent, descent, x-height) in px — the reference
/// box `vertical-align` aligns against. Measured on the parent ("x").
fn parent_font_metrics(styler: &dyn StylerAccess) -> (Subpixel, Subpixel, Subpixel) {
    let parent = styler.related(SingleRelationship::Parent);
    parent
        .measure_text("x", None)
        .map_or((Subpixel::ZERO, Subpixel::ZERO, Subpixel::ZERO), |m| {
            (
                Subpixel::from_f32(m.ascent),
                Subpixel::from_f32(m.descent),
                Subpixel::from_f32(m.x_height),
            )
        })
}

/// `vertical-align`-adjusted ascent (distance the item rises above the line's
/// baseline). `middle`/`text-top`/`text-bottom` are exact; `baseline` and the
/// not-yet-modeled `top`/`bottom`/`sub`/`super` fall back to the box's own
/// baseline ascent.
fn inline_item_va_ascent(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    use lightningcss::properties::font::VerticalAlignKeyword as K;
    let (ba, bd) = item_base_a_d(node, styler, resolve);
    let height = ba + bd;
    let two = Subpixel::raw(2);
    Some(match vertical_align_kw(styler) {
        K::Middle => {
            let (.., px) = parent_font_metrics(styler);
            height / two + px / two
        }
        K::TextTop => parent_font_metrics(styler).0,
        K::TextBottom => (height - parent_font_metrics(styler).1).max(Subpixel::ZERO),
        _ => ba,
    })
}

/// `vertical-align`-adjusted descent (distance the item drops below the baseline).
fn inline_item_va_descent(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    use lightningcss::properties::font::VerticalAlignKeyword as K;
    let (ba, bd) = item_base_a_d(node, styler, resolve);
    let height = ba + bd;
    let two = Subpixel::raw(2);
    Some(match vertical_align_kw(styler) {
        K::Middle => {
            let (.., px) = parent_font_metrics(styler);
            (height / two - px / two).max(Subpixel::ZERO)
        }
        K::TextTop => (height - parent_font_metrics(styler).0).max(Subpixel::ZERO),
        K::TextBottom => parent_font_metrics(styler).1,
        _ => bd,
    })
}

/// Per-child descent (depth below the line's baseline) for the baseline-aware
/// line-box model. Text/inline → font descent; inline-block and block children
/// have their baseline at the bottom margin edge, so descent is 0.
fn block_child_descent_query(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    if styler.is_intrinsic() {
        return Some(inline_descent!());
    }
    if styler.forces_line_break_after() {
        return Some(&STRUT_DESCENT);
    }
    match super::DisplayType::of_element(styler) {
        None => None,
        Some(super::DisplayType::Inline) => Some(compute!(inline_item_va_descent)),
        Some(_) => {
            if super::is_inline_block(styler) {
                Some(compute!(inline_item_va_descent))
            } else {
                Some(&ZERO_GAP)
            }
        }
    }
}

/// The gate for the baseline-aware line-box (IFC) model: *every* child is
/// inline-level (text, inline, or inline-block) AND at least one child is a real
/// inline *element* (an inline element or an inline-block) — i.e. the block holds
/// mixed inline content that must share line boxes, not just a single text run.
///
/// A block-level child would need an anonymous block box around the inline run
/// (not modeled) and would wrongly pick up the per-line strut, so mixed
/// block/inline blocks keep the prior model. A block whose only content is a lone
/// text run also keeps the prior model (block offset already places it correctly)
/// — so the overwhelmingly common single-text-run block is byte-identical.
pub(crate) fn block_has_atomic_inline(styler: &dyn StylerAccess) -> bool {
    let mut has_inline_element = false;
    for child in styler.related_iter(MultiRelationship::Children) {
        let child = child.as_ref();
        if child.is_intrinsic() {
            continue; // text run
        }
        if super::is_inline_block(child) {
            has_inline_element = true;
            continue;
        }
        // Out-of-flow children (abspos/fixed/float) are not in the inline flow and
        // never occupy a line box, so they don't force the container out of the
        // baseline (IFC) model — even though blockification (Display §2.7) makes
        // their computed display block-level. Skip them here.
        if super::is_out_of_flow(child) || child.float_side().is_some() {
            continue;
        }
        // An inline element wrapping a block child (`<a><div>…`) is block-broken
        // (CSS 2.2 §9.2.1.1) and sizes like a block — it does not share a line
        // box, so it disqualifies the container from the IFC model exactly like a
        // block-level child (the container then takes the child's block height,
        // letting a flex item / block grow to the wrapped block: Stripe
        // `a.hds-link`).
        if super::inline_contains_block(child) {
            return false;
        }
        match super::DisplayType::of_element(child) {
            None => continue, // display:none
            Some(super::DisplayType::Inline) => has_inline_element = true,
            Some(_) => return false, // block-level child
        }
    }
    has_inline_element
}

/// Whether the block's inline content is exactly one-or-more `display:inline`
/// **replaced** elements (an `<svg>`/`<img>` icon) and nothing else — no text
/// run, no `inline-block`. In that case a tall replaced box defines the line box
/// exactly (its bottom edge is the baseline and Chrome does not extend the line
/// below it with the font strut's descent). An `inline-block` atom, by contrast,
/// keeps the strut descent as a genuine floor (Chrome measures `img{display:
/// inline-block}` 48px tall as a 51px line), so those blocks are excluded.
fn block_inline_content_is_only_replaced(styler: &dyn StylerAccess) -> bool {
    let mut saw_replaced = false;
    for child in styler.related_iter(MultiRelationship::Children).iter() {
        let child = child.as_ref();
        if child.is_intrinsic() {
            // Any non-empty text run keeps the normal strut floor.
            if child.text_content().is_some_and(|t| !t.trim().is_empty()) {
                return false;
            }
            continue;
        }
        if super::is_out_of_flow(child) || child.float_side().is_some() {
            continue; // not in the inline flow
        }
        if child.is_replaced()
            && matches!(
                super::DisplayType::of_element(child),
                Some(super::DisplayType::Inline)
            )
        {
            saw_replaced = true;
            continue;
        }
        // inline-block, or anything else on the line → keep the strut floor.
        return false;
    }
    saw_replaced
}

/// The inline formatting context *strut*: a phantom inline box on every line box
/// carrying the block's own font metrics. Its ascent/descent (with `line-height`
/// leading split half above / half below, Chrome floors the top) keep every line
/// at least `line-height` tall — including text-less lines of bare inline-blocks,
/// and lines whose `line-height` exceeds the glyph box.
fn strut_metrics(styler: &dyn StylerAccess) -> Option<(Subpixel, Subpixel)> {
    let m = styler.measure_text("x", None)?;
    let leading = (m.line_height - m.ascent - m.descent).max(0.0);
    let top = (leading / 2.0).floor();
    let bottom = leading - top;
    Some((
        Subpixel::from_f32(m.ascent + top),
        Subpixel::from_f32(m.descent + bottom),
    ))
}

fn strut_ascent(
    _node: NodeId,
    styler: &dyn StylerAccess,
    _r: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    strut_metrics(styler).map(|(a, _)| a)
}

fn strut_descent(
    _node: NodeId,
    styler: &dyn StylerAccess,
    _r: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    strut_metrics(styler).map(|(_, d)| d)
}

static STRUT_ASCENT: Formula = Formula::Compute(strut_ascent);
static STRUT_DESCENT: Formula = Formula::Compute(strut_descent);

fn br_height_fn(
    _node: NodeId,
    styler: &dyn StylerAccess,
    _r: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    strut_metrics(styler).map(|(a, d)| a + d)
}

/// A `<br>`'s own box height = the font's line box (ascent + descent + leading),
/// matching Chrome (which gives the break element the line-height it sits on).
pub(crate) fn br_height() -> &'static Formula {
    compute!(br_height_fn)
}

/// The line's max ascent over the inline-level items sharing the current item's
/// line (same line assignment as the height aggregation).
macro_rules! line_max_ascent_formula {
    () => {
        line_item_aggregate!(
            agg: Max,
            rel: OrderedChildren,
            query: block_child_ascent_query,
            item_main_size: inline_main_size_query,
            available_main: &CONTENT_WIDTH,
            gap: &ZERO_GAP,
        )
    };
}

/// Σ over the previous lines of the line's max ascent (strut-floored) — the upper
/// half of the height of everything above the current item's line.
macro_rules! prev_lines_ascent_formula {
    () => {
        prev_lines_aggregate!(
            line_agg: Sum,
            within_line_agg: Max,
            item_main_size: inline_main_size_query,
            item_value: block_child_ascent_query,
            available_main: &CONTENT_WIDTH,
            gap: &ZERO_GAP,
            line_gap: &ZERO_GAP,
            per_line_floor: Some(&STRUT_ASCENT),
        )
    };
}

/// Σ over the previous lines of the line's max descent (strut-floored).
macro_rules! prev_lines_descent_formula {
    () => {
        prev_lines_aggregate!(
            line_agg: Sum,
            within_line_agg: Max,
            item_main_size: inline_main_size_query,
            item_value: block_child_descent_query,
            available_main: &CONTENT_WIDTH,
            gap: &ZERO_GAP,
            line_gap: &ZERO_GAP,
            per_line_floor: Some(&STRUT_DESCENT),
        )
    };
}

/// Vertical offset of an inline-level item within a baseline-aligned line box:
/// `Σ previous-lines height  +  (lineBaseline − ownAscent)`, where the line
/// baseline is `max(items' ascents, strut ascent)`, so every item on the line
/// shares one baseline (a tall inline-block pushes shorter text down to it) and
/// wrapped lines stack below the lines above (each at least the strut height).
fn inline_item_baseline_y(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let prev_ascent = resolve(prev_lines_ascent_formula!(), node, styler).unwrap_or(Subpixel::ZERO);
    let prev_descent =
        resolve(prev_lines_descent_formula!(), node, styler).unwrap_or(Subpixel::ZERO);

    // The current line's baseline = max ascent over its items AND the strut
    // (the block's font, which carries any `line-height` leading). So with a
    // large `line-height` the baseline drops by the half-leading, and items align
    // to it.
    let items_ascent = resolve(line_max_ascent_formula!(), node, styler).unwrap_or(Subpixel::ZERO);
    let parent = styler.related(SingleRelationship::Parent);
    let strut_ascent =
        resolve(&STRUT_ASCENT, parent.node_id(), parent.as_ref()).unwrap_or(Subpixel::ZERO);
    let line_baseline = items_ascent.max(strut_ascent);

    let own_ascent = block_child_ascent_query(styler)
        .and_then(|f| resolve(f, node, styler))
        .unwrap_or(Subpixel::ZERO);
    Some(prev_ascent + prev_descent + line_baseline - own_ascent)
}

/// Baseline-aligned vertical offset formula for an inline-level item on a line
/// box that contains an atomic inline (see [`inline_item_baseline_y`]).
pub(crate) fn inline_baseline_offset_v() -> &'static Formula {
    compute!(inline_item_baseline_y)
}

/// Border-box width of an inline-level item, for summing line advance.
fn size_query_h(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    size_query(styler, Axis::Horizontal)
}

/// Sum of the widths of the item's previous siblings *on the same line* (the same
/// line assignment as the height/baseline), so a wrapped item restarts at x = 0
/// on its line rather than carrying the full prefix sum across all siblings.
macro_rules! line_prev_width_formula {
    () => {
        line_item_aggregate!(
            agg: Sum,
            rel: PrevSiblings,
            query: size_query_h,
            item_main_size: inline_main_size_query,
            available_main: &CONTENT_WIDTH,
            gap: &ZERO_GAP,
        )
    };
}

/// `text-indent` contribution to an inline-level item's x, composed additively
/// with its normal offset. Non-zero only for the block's *first* inline-level
/// child (text / inline / inline-block), which starts the first line; nested
/// inline content and block-level children get 0.
pub(crate) fn first_line_indent_px(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Subpixel {
    let prev = styler.related(SingleRelationship::PrevSibling);
    if prev.node_id() != node {
        return Subpixel::ZERO;
    }
    let inline_level = styler.is_intrinsic()
        || super::is_inline_block(styler)
        || matches!(
            super::DisplayType::of_element(styler),
            Some(super::DisplayType::Inline)
        );
    if !inline_level {
        return Subpixel::ZERO;
    }
    let parent = styler.related(SingleRelationship::Parent);
    if !matches!(
        super::DisplayType::of(parent.as_ref()),
        Some(super::DisplayType::Block)
    ) {
        return Subpixel::ZERO;
    }
    // `text-indent` is a property of the block container (it indents the block's
    // first line). Read it from the parent block, not the inline child.
    resolve(css_prop!(TextIndent), parent.node_id(), parent.as_ref()).unwrap_or(Subpixel::ZERO)
}

fn inline_item_x(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let prefix = resolve(line_prev_width_formula!(), node, styler).unwrap_or(Subpixel::ZERO);
    Some(prefix + first_line_indent_px(node, styler, resolve))
}

/// Wrap-aware horizontal offset for an inline-level item in a line box with an
/// atomic inline: the prefix sum of same-line previous siblings' widths.
pub(crate) fn inline_item_x_offset() -> &'static Formula {
    compute!(inline_item_x)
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
pub(crate) static CONTENT_WIDTH: Formula = Formula::Compute(fused_content_width);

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

/// Σ over lines of the line's max ascent — the upper half of the baseline-aware
/// line-box height (paired with [`children_descent_formula`]).
macro_rules! children_ascent_formula {
    () => {
        line_aggregate!(
            line_agg: Sum,
            within_line_agg: Max,
            item_main_size: inline_main_size_query,
            item_value: block_child_ascent_query,
            available_main: &CONTENT_WIDTH,
            gap: &ZERO_GAP,
            line_gap: &ZERO_GAP,
            per_line_floor: Some(&STRUT_ASCENT),
        )
    };
}

/// Σ over lines of the line's max descent — the lower half of the baseline-aware
/// line-box height. `line-box height = Σ maxAscent + Σ maxDescent` (sum
/// distributes over the per-line `maxAscent + maxDescent`).
macro_rules! children_descent_formula {
    () => {
        line_aggregate!(
            line_agg: Sum,
            within_line_agg: Max,
            item_main_size: inline_main_size_query,
            item_value: block_child_descent_query,
            available_main: &CONTENT_WIDTH,
            gap: &ZERO_GAP,
            line_gap: &ZERO_GAP,
            per_line_floor: Some(&STRUT_DESCENT),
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
    // Baseline-aware line box when the block contains an atomic inline
    // (inline-block): line-box height = Σ maxAscent + Σ maxDescent, so a text
    // run's descent below a taller inline-block's baseline extends the line.
    // Margin collapsing doesn't apply to inline content, so skip those
    // adjustments on this path.
    let mut height = if block_has_atomic_inline(styler) {
        let ascent = resolve(children_ascent_formula!(), node, styler).unwrap_or(Subpixel::ZERO);
        let descent = resolve(children_descent_formula!(), node, styler).unwrap_or(Subpixel::ZERO);
        // The strut floors the *total* line height, not the ascent and descent
        // independently. Chrome places the baseline so a block whose only inline
        // content is a tall baseline-aligned replaced box (an inline `<svg>`/`<img>`
        // icon, no text) is exactly the box's height — the strut's descent does
        // not poke below the box's bottom edge. `children_descent_formula` floors
        // each line's descent to the strut descent in isolation, which would add
        // that descent below a replaced box already taller than the whole strut.
        // Only when the block holds NO text run (so the strut descent is the sole
        // source of `descent` below the atom's baseline) subtract it back off,
        // clamped so the total never drops below the strut's own height. Blocks
        // that mix text keep the genuine text descent untouched.
        let mut descent = descent;
        if block_inline_content_is_only_replaced(styler) {
            let (strut_a, strut_d) =
                strut_metrics(styler).unwrap_or((Subpixel::ZERO, Subpixel::ZERO));
            let strut_total = strut_a + strut_d;
            let slack = (ascent + descent - strut_total).max(Subpixel::ZERO);
            descent -= slack.min(strut_d);
        }
        return Some(
            ascent
                + descent
                + resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO)
                + resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO),
        );
    } else {
        resolve(children_height_formula!(), node, styler).unwrap_or(Subpixel::ZERO)
    };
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
    // A block that establishes a BFC grows to enclose its floated descendants
    // (CSS 2.2 §10.6.7 — the `overflow:hidden` clearfix). Floats are out of flow
    // so they don't contribute to `children_height`; take the lower of the
    // in-flow content height and the deepest contained float as the floor.
    if styler.has_floats() && establishes_float_containing_bfc(styler) {
        let contain =
            resolve(&super::float::FLOAT_CONTAIN_BOTTOM, node, styler).unwrap_or(Subpixel::ZERO);
        height = height.max(contain);
    }

    // Content height is never negative (margin-collapse subtraction can drive
    // the running total below zero on degenerate content).
    height = height.max(Subpixel::ZERO);
    let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(height + pt + pb + bt + bb)
}

/// Whether a block establishes a block formatting context that *contains* its
/// floats: `overflow` ≠ visible, `display: flow-root`, a float itself, or an
/// absolutely/fixed-positioned box. (Flex/grid/table use their own layout and
/// don't reach this block-height path.)
fn establishes_float_containing_bfc(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::Property;
    use lightningcss::properties::display::{Display, DisplayInside};
    use lightningcss::properties::position::Position;
    if has_bfc_overflow(styler) || styler.float_side().is_some() {
        return true;
    }
    if matches!(
        styler.get_css_property(&PropertyId::Position),
        Some(Property::Position(Position::Absolute | Position::Fixed))
    ) {
        return true;
    }
    matches!(
        styler.get_css_property(&PropertyId::Display),
        Some(Property::Display(Display::Pair(pair)))
            if matches!(pair.inside, DisplayInside::FlowRoot)
    )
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

    let margin_left = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
    Some(margin_left + first_line_indent_px(node, styler, resolve))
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
        // A float is out of normal flow: it takes the current flow position (so it
        // and the following in-flow sibling share this `running` y) but does not
        // advance the cursor.
        if child.float_side().is_some() {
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
        let fc_max = resolve(&FIRST_CHILD_MT_PREFIX_MAX_V, node, styler).unwrap_or(Subpixel::ZERO);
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
