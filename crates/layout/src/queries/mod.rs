//! Layout query modules - compute size and offset formulas based on display mode.
//!
//! All layout query crates are consolidated here to eliminate circular
//! dependencies. Block can reference size, size can reference block, etc.

use lightningcss::properties::PropertyId;
use lightningcss::properties::display::{Display, DisplayInside, DisplayKeyword, DisplayOutside};
use lightningcss::properties::flex::FlexDirection;
use lightningcss::vendor_prefix::VendorPrefix;
use rewrite_core::{Axis, Formula, SingleRelationship, StylerAccess};

pub mod block;
pub mod flex;
pub mod float;
pub mod grid;
pub mod multicol;
pub mod offset;
pub mod property;
pub mod size;
pub mod table;

pub use offset::offset_query;
pub use property::property_query;
pub use size::{available_inline_width_formula, size_query};

/// True if this element is `display: inline-block` (outside `inline`, inside
/// `flow-root`). `DisplayType` folds it to `Block` (it sizes and formats its
/// contents like a block), but for *flow* it is inline-level — it lines up
/// horizontally with its siblings rather than stacking. Callers use this to
/// route its offset through inline flow.
pub(crate) fn is_inline_block(styler: &dyn StylerAccess) -> bool {
    matches!(
        styler.get_css_property(&PropertyId::Display),
        Some(lightningcss::properties::Property::Display(Display::Pair(pair)))
            if matches!(pair.outside, DisplayOutside::Inline)
                && matches!(pair.inside, DisplayInside::FlowRoot)
    )
}

/// True if this element participates in the inline flow as an *atomic inline*:
/// a box that sits on the line contributing its whole border/margin box (like an
/// image), rather than a text run whose line box is driven by font metrics.
///
/// Covers `display: inline-block` AND replaced elements that keep their default
/// inline-level `display` (an inline `<img>`/`<svg>` icon). Both size and format
/// their own box and align on the line by their margin box, so the block
/// container must take their box height/ascent — not a font line box — as their
/// inline-flow contribution. Without this, an inline `<svg width height>`
/// contributes only the parent's line-box height, collapsing tall icons (the
/// Stripe `a.hds-link` logo carousel gave no box).
pub(crate) fn is_atomic_inline(styler: &dyn StylerAccess) -> bool {
    if is_inline_block(styler) {
        return true;
    }
    styler.is_replaced()
        && matches!(
            DisplayType::of_element(styler),
            Some(DisplayType::Inline)
        )
}

/// True if an explicit (non-`normal`) `line-height` applies to this node.
///
/// Gates the inline-box / half-leading split: with `normal` line-height the
/// line box equals the glyph box (no leading to distribute), so a text run's
/// rect and offset are unchanged — only an explicit `line-height` makes the line
/// box taller than the glyphs. `line-height` inherits, so a text node carries
/// its block's value.
pub(crate) fn has_explicit_line_height(styler: &dyn StylerAccess) -> bool {
    matches!(
        styler.get_css_property(&PropertyId::LineHeight),
        Some(lightningcss::properties::Property::LineHeight(lh))
            if !matches!(lh, lightningcss::properties::font::LineHeight::Normal)
    )
}

/// True for `position: absolute` or `fixed` (an out-of-flow box).
pub(crate) fn is_out_of_flow(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::position::Position;
    matches!(
        styler.get_css_property(&PropertyId::Position),
        Some(lightningcss::properties::Property::Position(
            Position::Absolute | Position::Fixed
        ))
    )
}

/// True if this element is floated (`float: left` / `right`).
pub(crate) fn is_floated(styler: &dyn StylerAccess) -> bool {
    styler.float_side().is_some()
}

/// True if this element's own `display` is exactly `none`. Distinct from
/// `DisplayType::of_element` returning `None`, which also covers table-column
/// boxes and a not-yet-resolved `display` property.
pub(crate) fn is_display_none(styler: &dyn StylerAccess) -> bool {
    matches!(
        styler.get_css_property(&PropertyId::Display),
        Some(lightningcss::properties::Property::Display(
            Display::Keyword(DisplayKeyword::None)
        ))
    )
}

/// True if this node, or any of its ancestors, is `display: none`.
///
/// Per CSS Display §2.5, `display: none` removes the element *and its entire
/// subtree* from the box tree — none of its descendants generate boxes either.
/// The per-element queries each resolve a node in isolation, so without this
/// walk a descendant of a `display:none` element would still compute a box
/// (the element itself is suppressed, but its children are not). Walking up the
/// ancestor chain restores subtree pruning. The walk is `O(depth)` and the
/// per-ancestor `display` read is a cheap indexed lookup.
pub(crate) fn subtree_display_none(styler: &dyn StylerAccess) -> bool {
    if is_display_none(styler) {
        return true;
    }
    let mut current = styler.related(SingleRelationship::Parent);
    loop {
        // Stop at the document root or a self-parent sentinel (top of tree).
        if current.node_id() == rewrite_core::NodeId::ROOT {
            return false;
        }
        if is_display_none(current.as_ref()) {
            return true;
        }
        let parent = current.related(SingleRelationship::Parent);
        if parent.node_id() == current.node_id() {
            return false;
        }
        current = parent;
    }
}

/// Resolved layout mode for an element, used to dispatch size/offset queries.
pub enum DisplayType {
    Block,
    Inline,
    /// Flex container: (direction, is_inline).
    /// `is_inline` is true for `inline-flex`, false for `flex` (block-level).
    Flex(FlexDirection, bool),
    Grid,
    /// The `table` box (`display: table` / `inline-table`).
    Table,
    /// A `table-row-group` / `table-header-group` / `table-footer-group`.
    TableRowGroup,
    /// A `table-row`.
    TableRow,
    /// A `table-cell`.
    TableCell,
}

impl DisplayType {
    /// Determine the display type from a styler's Display property.
    ///
    /// For intrinsic nodes (text, replaced elements), checks the parent's
    /// display type instead, since intrinsic nodes don't own their layout mode.
    pub fn of(styler: &dyn StylerAccess) -> Option<Self> {
        if styler.is_intrinsic() {
            let parent = styler.related(SingleRelationship::Parent);
            return Self::of_element(parent.as_ref());
        }
        Self::of_element(styler)
    }

    /// Determine the display type from an element's own Display property,
    /// applying CSS Display §2.7 blockification.
    pub(crate) fn of_element(styler: &dyn StylerAccess) -> Option<Self> {
        let raw = Self::of_element_raw(styler)?;
        // CSS Display §2.7 (blockification): an out-of-flow box (`position:
        // absolute`/`fixed`) or a floated box takes on the block-level (block
        // outside) form of its computed `display`. The common consequence is an
        // `inline` element (e.g. a `<span class="sr-only">` sized `width:1px;
        // height:1px`, or any absolutely-positioned inline anchor/icon) whose
        // explicit width/height are silently dropped by the inline path, so it
        // gets no box — Chrome lays such elements out at their specified size.
        // `inline-flex` blockifies to (block-level) `flex`. Other inner display
        // types keep their inside; only the outside changes.
        //
        // A flex/grid ITEM is likewise blockified (CSS Display §2.7 / Flexbox
        // §4, Grid §6): an in-flow child of a flex or grid container takes the
        // block-level form of its display. Without this an inline (e.g. an
        // `inline-flex` `<a class="hds-link">` in a flex nav) stayed inline and
        // collapsed to width 0 with no box — Chrome lays it out as a `flex`
        // (resp. `block`) item at its content size.
        if is_out_of_flow(styler) || is_floated(styler) || Self::is_flex_or_grid_item(styler) {
            return Some(match raw {
                Self::Inline => Self::Block,
                Self::Flex(dir, true) => Self::Flex(dir, false),
                other => other,
            });
        }
        Some(raw)
    }

    /// True if this element is an in-flow child of a flex or grid container, and
    /// therefore a flex/grid item whose display is blockified. Determined from
    /// the parent's *raw* inner display (blockification of the parent never
    /// changes whether it establishes a flex/grid formatting context), so this
    /// does not recurse.
    fn is_flex_or_grid_item(styler: &dyn StylerAccess) -> bool {
        let parent = styler.related(SingleRelationship::Parent);
        // `related(Parent)` yields the node itself at the root; a node is never
        // its own item, and a root flex container blockifies to itself anyway.
        matches!(
            Self::of_element_raw(parent.as_ref()),
            Some(Self::Flex(..) | Self::Grid)
        )
    }

    /// Determine the display type from an element's own Display property.
    fn of_element_raw(styler: &dyn StylerAccess) -> Option<Self> {
        // The initial value of `display` is `inline` (CSS Display §2). An element
        // with no cascaded `display` — a custom/unknown element (web components
        // like `gu-island`, `mdn-search`) or any tag the UA sheet doesn't cover
        // (`time`, `data`, `ins`, `del`, `output`, `picture`, …) — must therefore
        // lay out as inline, NOT vanish. Returning `None` here (no box) was a bug
        // that dropped every such element and its inline text.
        let Some(prop) = styler.get_css_property(&PropertyId::Display) else {
            return Some(Self::Inline);
        };
        match prop {
            lightningcss::properties::Property::Display(display) => match display {
                Display::Keyword(DisplayKeyword::None) => None,
                // NOTE: `display: contents` should give the element no box while
                // its children lay out against the *grandparent*. Valor resolves a
                // child's containing block from its DOM parent, so suppressing the
                // box here strands the children (they lose their width source).
                // Until the box tree can hoist them, fall through to Block — one
                // spurious box, but the subtree still lays out correctly.
                Display::Keyword(DisplayKeyword::TableCell) => Some(Self::TableCell),
                Display::Keyword(DisplayKeyword::TableRow) => Some(Self::TableRow),
                Display::Keyword(
                    DisplayKeyword::TableRowGroup
                    | DisplayKeyword::TableHeaderGroup
                    | DisplayKeyword::TableFooterGroup,
                ) => Some(Self::TableRowGroup),
                // Column boxes generate no box of their own (their sizing is not
                // yet modeled); treat them as non-rendered for layout.
                Display::Keyword(
                    DisplayKeyword::TableColumn | DisplayKeyword::TableColumnGroup,
                ) => None,
                Display::Pair(pair) => match pair.inside {
                    DisplayInside::Flex(_) => {
                        let dir = match styler
                            .get_css_property(&PropertyId::FlexDirection(VendorPrefix::None))
                        {
                            Some(lightningcss::properties::Property::FlexDirection(dir, _)) => dir,
                            _ => FlexDirection::Row,
                        };
                        let is_inline = matches!(pair.outside, DisplayOutside::Inline);
                        Some(Self::Flex(dir, is_inline))
                    }
                    // Real grid track sizing isn't implemented; the former stub
                    // (`Sum(children sizes)`) was circular for auto-width block
                    // items (container width ← item width ← container width) and
                    // collapsed grid containers to 0. Until tracks land, lay grid
                    // out as block flow: items stack and fill width, so the
                    // content is visible with correct heights (just not columns) —
                    // strictly closer to Chrome than vanishing.
                    DisplayInside::Grid => Some(Self::Grid),
                    DisplayInside::Table => Some(Self::Table),
                    DisplayInside::Flow if matches!(pair.outside, DisplayOutside::Inline) => {
                        Some(Self::Inline)
                    }
                    _ => Some(Self::Block),
                },
                _ => Some(Self::Block),
            },
            _ => None,
        }
    }

    /// Return the size formula for an element with this display type.
    pub fn size(&self, styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
        match self {
            Self::Block => Some(block::block_size(styler, axis)),
            Self::Inline => Some(inline_size(axis)),
            Self::Flex(dir, is_inline) => {
                // Block-level flex containers (`display: flex`) fill parent width
                // like normal blocks. Only inline-flex uses content-based sizing.
                if !is_inline && axis == Axis::Horizontal {
                    Some(block::block_size(styler, axis))
                } else {
                    Some(flex::flex_size(*dir, axis, styler))
                }
            }
            Self::Grid => Some(grid::grid_size(styler, axis)),
            Self::Table | Self::TableRowGroup | Self::TableRow | Self::TableCell => {
                Some(table::table_size(self, axis))
            }
        }
    }

    /// Return the local offset formula for a child whose parent has this display type.
    pub fn offset(&self, styler: &dyn StylerAccess, axis: Axis) -> Option<&'static Formula> {
        match self {
            Self::Block => Some(block::block_offset(styler, axis)),
            Self::Inline => Some(inline_offset(axis)),
            Self::Flex(dir, _is_inline) => Some(flex::flex_offset(*dir, axis)),
            Self::Grid => Some(grid::grid_offset(axis)),
            // Table / row-group / row position their internal children.
            Self::Table | Self::TableRowGroup | Self::TableRow => {
                Some(table::table_offset(self, axis))
            }
            // A cell is a block container for its content, vertically centered.
            Self::TableCell => Some(table::cell_content_offset(styler, axis)),
        }
    }
}

// ============================================================================
// Inline layout formulas
// ============================================================================

/// Size formula for an inline element.
///
/// Returns InlineWidth/InlineHeight so the resolver's inline aggregation
/// handles line breaking and text measurement. The inline element's
/// dimensions are computed during aggregation by measuring its children.
fn inline_size(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => inline_width!(),
        Axis::Vertical => inline_height!(),
    }
}

/// Offset formula for children of an inline element.
///
/// Children of an inline element flow horizontally (same as inline flow).
fn inline_offset(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => {
            aggregate!(Sum, PrevSiblings, size::size_query, Axis::Horizontal)
        }
        Axis::Vertical => constant!(Subpixel::ZERO),
    }
}

use rewrite_core::Subpixel;

/// Check if a node is a block-level element whose parent is inline.
/// This is the "block-in-inline" case from CSS 2.2 §9.2.1.1 that
/// requires anonymous block box generation.
pub(crate) fn is_block_in_inline(styler: &dyn StylerAccess) -> bool {
    if styler.is_intrinsic() {
        return false;
    }
    let Some(DisplayType::Block) = DisplayType::of_element(styler) else {
        return false;
    };
    let parent = styler.related(SingleRelationship::Parent);
    // Parent must be an inline flow element (not the same node, i.e. exists).
    if parent.node_id() == styler.node_id() {
        return false;
    }
    matches!(
        DisplayType::of_element(parent.as_ref()),
        Some(DisplayType::Inline)
    )
}

/// Check if an inline element contains at least one block-level child.
/// When true, the inline must be treated as block-level for sizing
/// and positioning (CSS 2.2 §9.2.1.1).
pub(crate) fn inline_contains_block(styler: &dyn StylerAccess) -> bool {
    use rewrite_core::MultiRelationship;
    let children = styler.related_iter(MultiRelationship::Children);
    children.iter().any(|child| {
        !child.is_intrinsic()
            && matches!(
                DisplayType::of_element(child.as_ref()),
                Some(DisplayType::Block)
            )
    })
}
