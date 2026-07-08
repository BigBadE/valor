//! Size query - returns formulas for computing size along an axis.
//!
//! Dispatches to block/flex/grid modules based on the element's display mode.

use lightningcss::properties::PropertyId;
use rewrite_core::{
    Axis, Formula, MeasureAxis, MeasureMode, MultiRelationship, NodeId, SingleRelationship,
    StylerAccess, Subpixel,
};

use super::DisplayType;

/// Resolve callback type matching `ComputeFn` (see [`compute!`]).
type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;

/// Query function that returns a size formula based on the display property.
/// Returns `None` if the display property isn't available yet.
/// Used size along `axis`: the base (display/explicit/content) size clamped to
/// `min-width`/`max-width` (or height). Per CSS 2.2 §10.4/§10.7, `max` applies
/// first, then `min` (min wins on conflict). Returns the base size directly when
/// neither constraint is present (the common case — no extra cache entry).
pub fn size_query(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    let (min_id, max_id) = match axis {
        Axis::Horizontal => (PropertyId::MinWidth, PropertyId::MaxWidth),
        Axis::Vertical => (PropertyId::MinHeight, PropertyId::MaxHeight),
    };
    let has_min = styler.get_css_property(&min_id).is_some();
    let has_max = styler.get_css_property(&max_id).is_some();
    if !has_min && !has_max {
        return size_query_unclamped(styler, axis);
    }
    // A constraint exists — wrap the base size in a clamp.
    Some(match axis {
        Axis::Horizontal => compute!(clamped_size_h),
        Axis::Vertical => compute!(clamped_size_v),
    })
}

fn clamped_size_h(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    clamp_size(node, styler, resolve, Axis::Horizontal)
}

fn clamped_size_v(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    clamp_size(node, styler, resolve, Axis::Vertical)
}

fn clamp_size(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
    axis: Axis,
) -> Option<Subpixel> {
    let mut size = size_query_unclamped(styler, axis).and_then(|f| resolve(f, node, styler))?;
    let (min_f, max_f) = match axis {
        Axis::Horizontal => (css_val!(MinWidth), css_val!(MaxWidth)),
        Axis::Vertical => (css_val!(MinHeight), css_val!(MaxHeight)),
    };
    // `max-width: none` / `min-width: auto` resolve to None → no clamp.
    if let Some(max) = resolve(max_f, node, styler) {
        size = size.min(max);
    }
    if let Some(min) = resolve(min_f, node, styler) {
        size = size.max(min);
    }
    Some(size)
}

/// The base size before min/max clamping (see [`size_query`]).
fn size_query_unclamped(styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    // CSS Display §2.5: `display: none` removes the element AND its entire
    // subtree from the box tree. The per-element queries resolve each node in
    // isolation, so a descendant of a `display:none` element would otherwise
    // still compute a box (only the element directly carrying `display:none`
    // gets suppressed). Gate every node — element or text — on an ancestor
    // walk so the whole subtree generates no box, matching Chrome.
    if super::subtree_display_none(styler) {
        return None;
    }

    // `<br>` is a zero-width forced break that occupies its line box vertically
    // (Chrome reports its height as the line-height).
    if styler.forces_line_break_after() {
        return match axis {
            Axis::Horizontal => Some(inline_width!()),
            Axis::Vertical => Some(super::block::br_height()),
        };
    }

    // `<select>` is a replaced-ish form control: its intrinsic width is the
    // widest option's text (ceiled) plus a fixed dropdown-arrow region, and its
    // height is one line box — neither derivable from its (display:none) option
    // children by the normal flow path.
    if styler.tag_name().as_deref() == Some("select") {
        return Some(match axis {
            Axis::Horizontal => compute!(select_width),
            Axis::Vertical => compute!(select_height),
        });
    }

    // Intrinsic nodes (text nodes): return InlineWidth/InlineHeight so the
    // resolver's inline aggregation handles text measurement and line breaking.
    if styler.is_intrinsic() {
        DisplayType::of(styler)?;
        // When floats exist, route text measurement through the float-aware inset
        // variant so the run wraps beside a float. Float-free pages (the common
        // case) keep the plain measure with zero extra work.
        let floats = styler.has_floats();
        return match axis {
            Axis::Horizontal => Some(if floats {
                inline_measure_inset!(
                    MeasureAxis::Width,
                    MeasureMode::FitAvailable,
                    &super::float::FLOAT_INSET_TOTAL
                )
            } else {
                inline_width!()
            }),
            // The text run's OWN rect is the glyph box; the surrounding line box
            // (which sizes the block via `block_child_height_query`) keeps the
            // full `line-height`. With `normal` line-height the two coincide, so
            // only split when an explicit line-height applies.
            Axis::Vertical if super::has_explicit_line_height(styler) => Some(if floats {
                inline_measure_inset!(
                    MeasureAxis::Height,
                    MeasureMode::InlineBoxHeight,
                    &super::float::FLOAT_INSET_TOTAL
                )
            } else {
                inline_box_height!()
            }),
            Axis::Vertical => Some(if floats {
                inline_measure_inset!(
                    MeasureAxis::Height,
                    MeasureMode::FitAvailable,
                    &super::float::FLOAT_INSET_TOTAL
                )
            } else {
                inline_height!()
            }),
        };
    }

    // Resolve display type for elements.
    let display_type = DisplayType::of(styler);

    // CSS 2.2 §10.2 / §10.5: width and height do not apply to
    // non-replaced inline elements. Skip the explicit CSS check
    // so inline elements size from their content.
    //
    // Replaced elements (`<img>`, inline `<svg>` icons, …) are the exception:
    // they keep their default inline-level `display` yet DO honor explicit
    // `width`/`height` (and an intrinsic aspect ratio), generating an
    // inline-block-like box. Treat them as non-inline here so the explicit-size
    // and aspect-ratio paths below apply — otherwise a `<svg width height>`
    // collapses to the parent's line-box height (the Stripe logo carousel:
    // `a.hds-link` gave no box).
    let is_inline = matches!(display_type, Some(DisplayType::Inline)) && !styler.is_replaced();

    // Root element check: use viewport dimensions if this node is at the top
    // of the layout tree. The root is detected by checking if the parent is
    // NodeId(0) (the DOM root) or if the node is its own parent.
    let parent = styler.related(SingleRelationship::Parent);
    let parent_is_document_root = parent.node_id() == rewrite_core::NodeId::ROOT;
    let node_is_own_parent = parent.node_id() == styler.node_id();
    if parent_is_document_root || node_is_own_parent {
        return match axis {
            Axis::Horizontal => Some(viewport_width!()),
            Axis::Vertical => Some(viewport_height!()),
        };
    }

    // Flex item detection: if the parent is a flex container, this
    // element is a flex item and should be sized by the flex algorithm.
    // The flex algorithm handles explicit CSS size via flex-basis.
    // Per CSS Flexbox §4.1, absolutely/fixed positioned children are
    // out-of-flow and do not participate in flex layout sizing.
    let parent_display = DisplayType::of_element(parent.as_ref());
    if let Some(DisplayType::Flex(dir, _)) = parent_display {
        let is_out_of_flow = matches!(
            styler.get_css_property(&PropertyId::Position),
            Some(lightningcss::properties::Property::Position(
                lightningcss::properties::position::Position::Absolute
                    | lightningcss::properties::position::Position::Fixed
            ))
        );
        if !is_out_of_flow {
            return Some(super::flex::flex_item_size(dir, axis));
        }
    }

    // Grid item detection: a child of a grid container is sized to its grid
    // area (the grid algorithm honors an explicit `width`/`height` internally).
    // Out-of-flow children do not participate in grid sizing.
    if matches!(parent_display, Some(DisplayType::Grid)) {
        let is_out_of_flow = matches!(
            styler.get_css_property(&PropertyId::Position),
            Some(lightningcss::properties::Property::Position(
                lightningcss::properties::position::Position::Absolute
                    | lightningcss::properties::position::Position::Fixed
            ))
        );
        if !is_out_of_flow {
            return Some(super::grid::grid_item_size(axis));
        }
    }

    // Multi-column item detection: an in-flow child of a multicol container is
    // sized to the column width (the algorithm honors an explicit `width`
    // internally) and its natural block height. Gated on the per-document
    // `has_columns` flag so multicol-free pages skip the container probe.
    if styler.has_columns()
        && !super::multicol::is_out_of_flow(styler)
        && super::multicol::is_multicol_container(parent.as_ref())
    {
        return Some(super::multicol::item_size(axis));
    }

    // Table-internal boxes (cells, rows, row groups) ignore their own explicit
    // `width`/`height` for the resolved box size — the table algorithm derives a
    // cell's size from its column/row, which may exceed the cell's own request.
    let is_table_internal = matches!(
        display_type,
        Some(DisplayType::TableCell | DisplayType::TableRow | DisplayType::TableRowGroup)
    );

    // Check for explicit size (CSS width/height).
    if !is_inline && !is_table_internal {
        let explicit_prop = match axis {
            Axis::Horizontal => PropertyId::Width,
            Axis::Vertical => PropertyId::Height,
        };
        if let Some(prop) = styler.get_css_property(&explicit_prop)
            && !is_auto_size(&prop)
            && !is_indefinite_pct_height(&prop, axis, styler)
        {
            // A percentage width resolves against the containing block's USED
            // content width — computed here by the layout resolver — NOT its raw
            // CSS `width`. A content-sized containing block (flex item,
            // inline-block, float, shrink-to-fit, or any auto-width nested block)
            // has CSS `width:auto`, so the css-layer percentage path had no width
            // to read and fell back to the viewport. That over-sized every
            // `width:100%` child of a content-sized box (the GitHub hero, and the
            // whole class). Routing through `content_size_query(cb)` gives the
            // box's actual laid-out width. Height percentages keep the css path
            // (they correctly yield to `auto` when the cb height is indefinite).
            if axis == Axis::Horizontal && percentage_size_fraction(&prop).is_some() {
                return Some(compute!(pct_used_width));
            }
            // A percentage HEIGHT resolves against the containing block's USED
            // content height — but only when that height is DEFINITE (explicit,
            // aspect-ratio-derived, or an abs box stretched between top+bottom).
            // Per CSS 2.1 §10.5 a percentage height whose containing block has an
            // indefinite (content-derived) height computes to `auto`; routing it
            // through the resolver there would cycle (the CB height depends on
            // this child). The definite case is the ubiquitous responsive card:
            // parent `aspect-ratio:16/9`, media `height:100%` — which previously
            // collapsed to 0 (no box) because the css layer saw the parent's CSS
            // `height:auto` and yielded `auto`.
            if axis == Axis::Vertical && percentage_size_fraction(&prop).is_some() {
                let cb = styler.related(SingleRelationship::BlockContainer);
                // Definite CB height, OR this box is abs-positioned (its CB — the
                // positioned ancestor's padding box — is definite by the time it
                // is sized; see `is_indefinite_pct_height`).
                if height_is_definite(cb.as_ref()) || is_absolutely_positioned(styler) {
                    return Some(compute!(pct_used_height));
                }
            }
            // Handle keyword sizes (min-content, max-content) which cannot
            // be resolved to a numeric value by css_val!.
            if let Some(keyword_formula) = keyword_size_formula(prop, styler, axis) {
                return Some(keyword_formula);
            }
            // The used (border-box) size. With `box-sizing: border-box` the
            // specified `width`/`height` IS the border box. With the default
            // `content-box`, it is the CONTENT box, so padding + border are
            // added to get the border box (CSS Box §4.1).
            return Some(if is_border_box(styler) {
                match axis {
                    Axis::Horizontal => css_val!(Width),
                    Axis::Vertical => css_val!(Height),
                }
            } else {
                match axis {
                    Axis::Horizontal => add!(
                        css_val!(Width),
                        css_prop!(PaddingLeft),
                        css_prop!(PaddingRight),
                        css_prop!(BorderLeftWidth),
                        css_prop!(BorderRightWidth),
                    ),
                    Axis::Vertical => add!(
                        css_val!(Height),
                        css_prop!(PaddingTop),
                        css_prop!(PaddingBottom),
                        css_prop!(BorderTopWidth),
                        css_prop!(BorderBottomWidth),
                    ),
                }
            });
        }
    }

    // Multi-column container with auto height: the height is the balanced
    // column height (tallest column) plus vertical padding/border, not the
    // normal block stack of its children. Width stays the block fill (handled by
    // the default Block path below). An explicit height was already returned
    // above. Gated on `has_columns` so non-multicol pages skip the probe.
    if axis == Axis::Vertical
        && styler.has_columns()
        && super::multicol::is_multicol_container(styler)
    {
        return Some(super::multicol::container_height());
    }

    // aspect-ratio (CSS Sizing 4 §4.1): with no explicit height but a definite
    // width and an `aspect-ratio`, the height is derived (height = width /
    // ratio). Without this, the common responsive-image pattern
    // (`width: 100%; aspect-ratio: …`, no height attr) collapses to 0 height and
    // produces no box.
    if axis == Axis::Vertical && !is_inline && !is_table_internal {
        if let Some(formula) = aspect_ratio_height(styler) {
            return Some(formula);
        }
    }

    // The symmetric case: auto width + a DEFINITE height + an `aspect-ratio`
    // derives the width (`width = height × ratio.w / ratio.h`) — e.g. an icon
    // `<svg viewBox="0 0 16 16">` sized by CSS `height:16px` is 16px wide. Gated
    // on a definite height so it never cycles with height-from-width above (only
    // the definite axis drives the auto one).
    if axis == Axis::Horizontal && !is_inline && !is_table_internal {
        if let Some(formula) = aspect_ratio_width(styler) {
            return Some(formula);
        }
    }

    // Inline-block with no explicit width is shrink-to-fit: it sizes to its
    // content's max-content width (plus padding+border), NOT the container fill
    // a block uses. (`DisplayType` folds inline-block to Block, which would
    // otherwise make every auto-width inline-block fill its line.)
    if axis == Axis::Horizontal && super::is_inline_block(styler) {
        return Some(add!(
            max_content_width!(),
            css_prop!(PaddingLeft),
            css_prop!(PaddingRight),
            css_prop!(BorderLeftWidth),
            css_prop!(BorderRightWidth),
        ));
    }

    // Absolutely-positioned box with auto width but BOTH `left` and `right`
    // definite: its width stretches to fill the gap (CSS 2.2 §10.3.7) —
    // `width = containing-block(padding-box) width − left − right`. The common
    // full-bleed overlay (`left:0; right:0`). Containing block taken as the
    // parent (the positioned-parent case).
    if axis == Axis::Horizontal
        && is_absolutely_positioned(styler)
        && inset_definite(styler, &PropertyId::Left)
        && inset_definite(styler, &PropertyId::Right)
    {
        return Some(compute!(abs_stretch_width));
    }

    // Absolutely-positioned box with auto width and NOT both `left`+`right`
    // definite: shrink-to-fit (CSS 2.2 §10.3.7) = min(max-content, available)
    // floored by min-content — it sizes to its content, NOT filling the
    // containing block like a normal in-flow block would. Without this an
    // absolutely-positioned label/card sized to the full CB width (the Stripe
    // bento-card overlay text, and the whole class).
    if axis == Axis::Horizontal && is_absolutely_positioned(styler) {
        return Some(compute!(fit_content_width));
    }

    // Inline element containing a block child: per CSS 2.2 §9.2.1.1,
    // the inline is broken around the block and treated as block-level
    // for sizing purposes (fills parent content width).
    if matches!(display_type, Some(DisplayType::Inline)) && super::inline_contains_block(styler) {
        return Some(super::block::block_size(styler, axis));
    }

    display_type?.size(styler, axis)
}

/// True if `box-sizing: border-box` (the specified width/height is the border
/// box). Default is `content-box`, so absence returns false.
pub(crate) fn is_border_box(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::size::BoxSizing;
    matches!(
        styler.get_css_property(&PropertyId::BoxSizing(
            lightningcss::vendor_prefix::VendorPrefix::None
        )),
        Some(lightningcss::properties::Property::BoxSizing(
            BoxSizing::BorderBox,
            _
        ))
    )
}

/// True for `position: absolute` or `fixed`.
fn is_absolutely_positioned(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::position::Position;
    matches!(
        styler.get_css_property(&PropertyId::Position),
        Some(lightningcss::properties::Property::Position(
            Position::Absolute | Position::Fixed
        ))
    )
}

/// True if an inset is a definite length/percentage (not `auto`/absent).
fn inset_definite(styler: &dyn StylerAccess, prop_id: &PropertyId<'static>) -> bool {
    use lightningcss::properties::Property::{Bottom, Left, Right, Top};
    use lightningcss::values::length::LengthPercentageOrAuto::LengthPercentage as LP;
    matches!(
        styler.get_css_property(prop_id),
        Some(Left(LP(_)) | Right(LP(_)) | Top(LP(_)) | Bottom(LP(_)))
    )
}

/// Width of an absolute box stretched between definite `left` and `right`:
/// parent padding-box width − left − right.
fn abs_stretch_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let parent = styler.related(SingleRelationship::Parent);
    let p = parent.as_ref();
    let pid = parent.node_id();
    let pw = size_query(p, Axis::Horizontal)
        .and_then(|f| resolve(f, pid, p))
        .unwrap_or(Subpixel::ZERO);
    let pbl = resolve(css_prop!(BorderLeftWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let pbr = resolve(css_prop!(BorderRightWidth), pid, p).unwrap_or(Subpixel::ZERO);
    let left = resolve(css_prop!(Left), node, styler).unwrap_or(Subpixel::ZERO);
    let right = resolve(css_prop!(Right), node, styler).unwrap_or(Subpixel::ZERO);
    Some((pw - pbl - pbr - left - right).max(Subpixel::ZERO))
}

/// Content-area size = border-box size minus padding and border.
///
/// Fused into one `Compute` per axis: the subtraction runs inline, so a content
/// size is a single cache entry instead of a 4-deep `sub!` `BinOp` chain (plus,
/// with leaf CSS reads no longer memoized, the padding/border reads cost no
/// entries at all). Same value as the former declarative formula.
pub fn content_size_query(_styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    Some(match axis {
        Axis::Horizontal => compute!(fused_content_width),
        Axis::Vertical => compute!(fused_content_height),
    })
}

fn fused_content_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
    let pl = resolve(css_prop!(PaddingLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), node, styler).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size - pl - pr - bl - br)
}

fn fused_content_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size - pt - pb - bt - bb)
}

/// Resolve keyword size values (`min-content`, `max-content`) to intrinsic
/// sizing formulas based on the element's display type.
///
/// Returns `None` if the property is not a keyword size (e.g. a length),
/// in which case the caller should fall back to `css_val!`.
pub(crate) fn keyword_size_formula(
    prop: lightningcss::properties::Property<'static>,
    styler: &dyn StylerAccess,
    axis: Axis,
) -> Option<&'static Formula> {
    use lightningcss::properties::Property::{Height, Width};
    use lightningcss::properties::size::Size;

    let size = match prop {
        Width(s) | Height(s) => s,
        _ => return None,
    };

    match size {
        Size::MinContent(_) => {
            if let Some(DisplayType::Flex(dir, _)) = DisplayType::of_element(styler) {
                Some(super::flex::flex_min_content_size(dir, axis, styler))
            } else {
                // For non-flex containers, use the inline min-content measurement.
                Some(match axis {
                    Axis::Horizontal => add!(
                        min_content_width!(),
                        css_prop!(PaddingLeft),
                        css_prop!(PaddingRight),
                        css_prop!(BorderLeftWidth),
                        css_prop!(BorderRightWidth),
                    ),
                    // Vertical min-content = auto height (content height).
                    Axis::Vertical => {
                        return DisplayType::of_element(styler)
                            .and_then(|dt| dt.size(styler, axis));
                    }
                })
            }
        }
        Size::MaxContent(_) => {
            if let Some(DisplayType::Flex(dir, _)) = DisplayType::of_element(styler) {
                Some(super::flex::flex_size(dir, axis, styler))
            } else {
                Some(match axis {
                    Axis::Horizontal => add!(
                        max_content_width!(),
                        css_prop!(PaddingLeft),
                        css_prop!(PaddingRight),
                        css_prop!(BorderLeftWidth),
                        css_prop!(BorderRightWidth),
                    ),
                    // Vertical max-content = auto height (content height).
                    Axis::Vertical => {
                        return DisplayType::of_element(styler)
                            .and_then(|dt| dt.size(styler, axis));
                    }
                })
            }
        }
        // `fit-content` = max(min-content, min(max-content, available)). Sizes to
        // content but never overflows the containing block — the common idiom for
        // Stripe's `a.hds-link` footer items (inline-flex, `width: fit-content`).
        // The clamp is a runtime combination of resolved values, so it lives in a
        // `compute!` function rather than composed formula macros.
        Size::FitContent(_) => match axis {
            Axis::Horizontal => Some(compute!(fit_content_width)),
            // `fit-content` on the block axis resolves to the auto (content) height.
            Axis::Vertical => {
                return DisplayType::of_element(styler).and_then(|dt| dt.size(styler, axis));
            }
        },
        _ => None,
    }
}

/// Horizontal `width: fit-content` = `max(min-content, min(max-content,
/// available))`. Border-box, matching the other explicit-size paths. For a flex
/// container the min/max-content come from the flex intrinsic sizes (which never
/// read this node's used size, so this stays acyclic); for a block they are the
/// inline content measurements plus the horizontal padding + border.
fn fit_content_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let (max_c, min_c) = if let Some(DisplayType::Flex(dir, _)) = DisplayType::of_element(styler) {
        (
            resolve(super::flex::flex_size(dir, Axis::Horizontal, styler), node, styler)?,
            resolve(
                super::flex::flex_min_content_size(dir, Axis::Horizontal, styler),
                node,
                styler,
            )
            .unwrap_or(Subpixel::ZERO),
        )
    } else {
        let pb = resolve(css_prop!(PaddingLeft), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(PaddingRight), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(BorderLeftWidth), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(BorderRightWidth), node, styler).unwrap_or(Subpixel::ZERO);
        (
            resolve(max_content_width!(), node, styler)? + pb,
            resolve(min_content_width!(), node, styler).unwrap_or(Subpixel::ZERO) + pb,
        )
    };
    // min(max-content, available) floored by min-content. No containing block →
    // unclamped max-content (still >= min-content).
    let clamped = match resolve(available_inline_width_formula(), node, styler) {
        Some(available) => max_c.min(available).max(min_c),
        None => max_c,
    };
    Some(clamped)
}

/// If the size is a percentage (`width: 50%`), return the fraction (`0.5`).
/// `None` for lengths, keywords, and `auto`.
fn percentage_size_fraction(prop: &lightningcss::properties::Property<'static>) -> Option<f32> {
    use lightningcss::properties::Property::{Height, Width};
    use lightningcss::properties::size::Size;
    use lightningcss::values::percentage::DimensionPercentage;
    let size = match prop {
        Width(s) | Height(s) => s,
        _ => return None,
    };
    match size {
        Size::LengthPercentage(DimensionPercentage::Percentage(p)) => Some(p.0),
        _ => None,
    }
}

/// Formula that resolves a node's available inline (content) width: its
/// containing block's USED content width from the layout algorithm. Resolved
/// via `SingleRelationship::BlockContainer` (the nearest non-inline ancestor)
/// + `content_size_query`, exactly like [`pct_used_width`] routes a percentage
/// width through its containing block's used content width. Unlike the CSS-only
/// `ResolveContext::containing_block_width` walk, this reflects flex/grid track
/// sizing and shrink/grow (a flex item's CSS width is `auto` but its used width
/// is algorithm-assigned), so text inside a shrunk item wraps to the item width.
///
/// Acyclicity: a box's used inline size derives only from intrinsic
/// min/max-content (measured unwrapped — never reads containing-block width) +
/// external constraints (container size, flex factors, track sizes), never a
/// descendant's wrapped size. So resolving this from a text node cannot cycle
/// back through that text node's own wrapped measurement.
pub fn available_inline_width_formula() -> &'static Formula {
    related!(BlockContainer, content_size_query, Axis::Horizontal)
}

/// Used border-box width for a `width: <pct>%` element, resolving the percentage
/// against the containing block's USED content width (from the layout resolver),
/// not its raw CSS width. With the default `content-box` sizing the percentage is
/// the content-box width, so padding + border are added; with `border-box` the
/// percentage IS the border box. See the call site for why the viewport fallback
/// the css layer used was wrong for content-sized containing blocks.
fn pct_used_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let pct = styler
        .get_css_property(&PropertyId::Width)
        .as_ref()
        .and_then(percentage_size_fraction)?;
    let cb = styler.related(SingleRelationship::BlockContainer);
    let cb_width = content_size_query(cb.as_ref(), Axis::Horizontal)
        .and_then(|f| resolve(f, cb.node_id(), cb.as_ref()))
        .unwrap_or(Subpixel::ZERO);
    let mut w = Subpixel::from_f32(cb_width.to_f32() * pct);
    if !is_border_box(styler) {
        w = w
            + resolve(css_prop!(PaddingLeft), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(PaddingRight), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(BorderLeftWidth), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(BorderRightWidth), node, styler).unwrap_or(Subpixel::ZERO);
    }
    Some(w)
}

/// Used border-box height for a `height: <pct>%` element, resolving the
/// percentage against the containing block's USED content height (from the
/// layout resolver), not its raw CSS `height`. Mirrors [`pct_used_width`].
/// Only called when [`height_is_definite`] holds for the containing block, so
/// the resolve below is acyclic (the CB height does not depend on this child).
fn pct_used_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let pct = styler
        .get_css_property(&PropertyId::Height)
        .as_ref()
        .and_then(percentage_size_fraction)?;
    let cb = styler.related(SingleRelationship::BlockContainer);
    let cb_height = content_size_query(cb.as_ref(), Axis::Vertical)
        .and_then(|f| resolve(f, cb.node_id(), cb.as_ref()))
        .unwrap_or(Subpixel::ZERO);
    let mut h = Subpixel::from_f32(cb_height.to_f32() * pct);
    if !is_border_box(styler) {
        h = h
            + resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO)
            + resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    }
    Some(h)
}

/// A percentage `height` whose containing block's height is INDEFINITE computes
/// to `auto` (CSS 2.1 §10.5) — the box is sized by its content, not the
/// percentage. Such a height must skip the explicit-size path (which would yield
/// the css-layer `None`/0 and collapse the box) and fall through to the
/// aspect-ratio / flex / block-content auto sizing below. Only the block axis;
/// a percentage width always resolves (containing-block widths are definite
/// top-down). This is the flip side of [`pct_used_height`]'s definite case: the
/// two together make `height:100%` mean "fill a definite parent, else shrink to
/// content" — e.g. a `display:flex` card inside an auto-height carousel track.
fn is_indefinite_pct_height(
    prop: &lightningcss::properties::Property<'static>,
    axis: Axis,
    styler: &dyn StylerAccess,
) -> bool {
    axis == Axis::Vertical
        && percentage_size_fraction(prop).is_some()
        // An absolutely-positioned box's containing block is the padding box of
        // its nearest positioned ancestor, whose used height is already
        // determined (independently of this out-of-flow child) by the time this
        // box is sized — so its percentage height is always definite and
        // resolves against that height. The §10.5 "indefinite CB → auto" rule is
        // for in-flow children only. (Acyclic: the CB's content height sums its
        // *in-flow* children, which excludes this abs box.)
        && !is_absolutely_positioned(styler)
        && !height_is_definite(
            styler
                .related(SingleRelationship::BlockContainer)
                .as_ref(),
        )
}

/// Whether a box has a DEFINITE height — one independent of its content, so a
/// percentage-height child may resolve against it without cycling. Definite
/// when: an explicit non-auto length height; a percentage height whose own
/// containing block is definite (recursing toward the root); an `aspect-ratio`
/// (its used width is definite by construction, deriving the height); or an
/// absolutely-positioned box stretched between definite `top` and `bottom`.
fn height_is_definite(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::Property;
    if let Some(prop) = styler.get_css_property(&PropertyId::Height)
        && !is_auto_size(&prop)
    {
        // A length height is definite outright; a percentage height is definite
        // only if its own containing block's height is.
        if percentage_size_fraction(&prop).is_some() {
            let cb = styler.related(SingleRelationship::BlockContainer);
            return height_is_definite(cb.as_ref());
        }
        return true;
    }
    if matches!(
        styler.get_css_property(&PropertyId::AspectRatio),
        Some(Property::AspectRatio(ar)) if ar.ratio.is_some()
    ) {
        return true;
    }
    is_absolutely_positioned(styler)
        && inset_definite(styler, &PropertyId::Top)
        && inset_definite(styler, &PropertyId::Bottom)
}

/// Whether an explicit `width`/`height` value is `auto` — not a definite size,
/// so it must NOT short-circuit aspect-ratio / content sizing (e.g. `height:
/// auto` on an image with an implicit aspect-ratio derives the height instead).
///
/// An `Unparsed` width/height also counts as `auto`: it reaches layout only when
/// a `var()` in the value could not be substituted (an UNDEFINED custom
/// property — often one a site's JS sets at runtime, e.g. Stripe's
/// `--graphic-source-width`). Per CSS Variables §3, such a declaration is
/// invalid at computed-value time and computes to the property's initial value,
/// which for `width`/`height` is `auto`. Treating it as a definite value instead
/// resolved it to `None` and collapsed the box (and its subtree) to zero.
pub(crate) fn is_auto_size(prop: &lightningcss::properties::Property<'static>) -> bool {
    use lightningcss::properties::Property::{Height, Unparsed, Width};
    use lightningcss::properties::size::Size;
    matches!(prop, Width(Size::Auto) | Height(Size::Auto))
        || matches!(prop, Unparsed(u) if matches!(u.property_id, PropertyId::Width | PropertyId::Height))
}

/// If `aspect-ratio` specifies a ratio, return a formula deriving the box's
/// height from its resolved width (`height = width × ratio.h / ratio.w`).
/// Returns `None` for `aspect-ratio: auto` (no ratio) or when the property is
/// absent, so the caller falls back to content height.
fn aspect_ratio_height(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    match styler.get_css_property(&PropertyId::AspectRatio) {
        Some(lightningcss::properties::Property::AspectRatio(ar)) if ar.ratio.is_some() => {
            Some(compute!(fused_aspect_ratio_height))
        }
        _ => None,
    }
}

fn fused_aspect_ratio_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let ratio = match styler.get_css_property(&PropertyId::AspectRatio) {
        Some(lightningcss::properties::Property::AspectRatio(ar)) => ar.ratio?,
        _ => return None,
    };
    // Ratio(width, height); guard against degenerate/zero ratios.
    if ratio.0 <= 0.0 || ratio.1 <= 0.0 {
        return None;
    }
    let width = size_query(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
    // Transfer through the ratio in the fixed-point (1/64) domain and TRUNCATE,
    // matching Chrome's `LayoutUnit` arithmetic: e.g. width 192 with ratio
    // 200/120 gives 192×120/200 = 115.2 → 7372/64 = 115.1875, not a rounded
    // 7373/64. Rounding here left aspect-ratio-derived heights 1/64 too large.
    Some(Subpixel::from_f32_trunc(width.to_f32() * ratio.1 / ratio.0))
}

/// If `aspect-ratio` specifies a ratio AND the element has a definite (explicit
/// length/percentage) height, return a formula deriving the width from the
/// height (`width = height × ratio.w / ratio.h`). The definite-height gate keeps
/// this acyclic with [`aspect_ratio_height`]: only a definite axis drives the
/// auto one, so a both-auto box never makes width depend on height-depend-on-width.
fn aspect_ratio_width(styler: &dyn StylerAccess) -> Option<&'static Formula> {
    use lightningcss::properties::Property;
    use lightningcss::properties::size::Size;
    let has_ratio = matches!(
        styler.get_css_property(&PropertyId::AspectRatio),
        Some(Property::AspectRatio(ar)) if ar.ratio.is_some()
    );
    let height_definite = matches!(
        styler.get_css_property(&PropertyId::Height),
        Some(Property::Height(Size::LengthPercentage(_)))
    );
    if has_ratio && height_definite {
        Some(compute!(fused_aspect_ratio_width))
    } else {
        None
    }
}

fn fused_aspect_ratio_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let ratio = match styler.get_css_property(&PropertyId::AspectRatio) {
        Some(lightningcss::properties::Property::AspectRatio(ar)) => ar.ratio?,
        _ => return None,
    };
    if ratio.0 <= 0.0 || ratio.1 <= 0.0 {
        return None;
    }
    let height = size_query(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    Some(Subpixel::from_f32(height.to_f32() * ratio.0 / ratio.1))
}

/// Margin-box size = border-box size + margins.
///
/// Fused into one `Compute` per axis (same rationale as [`content_size_query`]).
pub fn margin_box_size_query(_styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
    Some(match axis {
        Axis::Horizontal => compute!(fused_margin_box_width),
        Axis::Vertical => compute!(fused_margin_box_height),
    })
}

fn fused_margin_box_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Horizontal).and_then(|f| resolve(f, node, styler))?;
    let ml = resolve(css_prop!(MarginLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let mr = resolve(css_prop!(MarginRight), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size + ml + mr)
}

fn fused_margin_box_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let size = size_query(styler, Axis::Vertical).and_then(|f| resolve(f, node, styler))?;
    let mt = resolve(css_prop!(MarginTop), node, styler).unwrap_or(Subpixel::ZERO);
    let mb = resolve(css_prop!(MarginBottom), node, styler).unwrap_or(Subpixel::ZERO);
    Some(size + mt + mb)
}

/// Width of the dropdown-arrow region added to a `<select>`'s widest-option
/// content width. A fixed pixel constant in Chrome's default menulist appearance
/// (the option text is ceiled to an integer px first, then this is added).
const SELECT_ARROW_PX: f32 = 20.0;

/// Vertical control inset added to a `<select>`'s line box (Chrome's default
/// menulist adds 1px above + 1px below the text).
const SELECT_VPAD_PX: f32 = 2.0;

/// `<select>` border-box width: `ceil(widest option text) + arrow + padding +
/// border`. Options are `display:none` so their text is measured directly here
/// rather than via flow layout.
fn select_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let mut widest = 0.0f32;
    for option in styler.related_iter(MultiRelationship::Children) {
        // An option's label is its text content; measure it with the option's
        // (inherited) font.
        for text_child in option.related_iter(MultiRelationship::Children) {
            if let Some(text) = text_child.text_content()
                && let Some(m) = option.measure_text(&text, None)
            {
                widest = widest.max(m.width);
            }
        }
    }
    let content = widest.ceil() + SELECT_ARROW_PX;
    let pl = resolve(css_prop!(PaddingLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), node, styler).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(Subpixel::from_f32(content) + pl + pr + bl + br)
}

/// `<select>` border-box height: one line box (font line-height) + padding +
/// border.
fn select_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let line_height = styler
        .measure_text("x", None)
        .map_or(0.0, |m| m.line_height);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(Subpixel::from_f32(line_height + SELECT_VPAD_PX) + bt + bb)
}
