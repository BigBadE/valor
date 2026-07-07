//! CSS Grid layout (CSS Grid Level 1).
//!
//! Scope: explicit grids declared with `grid-template-columns` /
//! `grid-template-rows`, plus row-major auto-placement of items into the
//! resulting cells. Track sizing supports fixed lengths, percentages, `fr`
//! flex factors, `auto` / `min-content` / `max-content` (content-based),
//! `minmax()`, and `repeat()` (integer counts and a basic `auto-fill` /
//! `auto-fit`). Item placement honors positive `grid-row`/`grid-column` line
//! numbers and `span N`; everything else auto-places. Gaps come from
//! `row-gap` / `column-gap` / `gap`.
//!
//! Architecture mirrors [`super::table`]: a [`GridPlan`] (placement only, no
//! sizing inputs — keeps the width and height axes from cycling) is built per
//! container and memoized through the resolver's batch mechanism; per-item box
//! sizes and offsets are produced by one batch over the container's children,
//! so each item reads its value in O(1).
//!
//! Not modeled: named lines/areas, negative line numbers, dense packing,
//! `justify-*`/`align-*` other than the default stretch, subgrid,
//! `fit-content()` (treated as `auto`), and baseline alignment.

use std::collections::HashMap;

use lightningcss::properties::Property;
use lightningcss::properties::PropertyId;
use lightningcss::properties::align::{
    AlignItems, AlignSelf, GapValue, JustifyItems, JustifySelf, SelfPosition,
};
use lightningcss::properties::grid::{
    GridLine, RepeatCount, TrackBreadth, TrackListItem, TrackSize, TrackSizing,
};
use lightningcss::values::length::LengthPercentage;
use rewrite_core::{
    Axis, Formula, MultiRelationship, NodeId, SingleRelationship, StylerAccess, Subpixel,
    record_children_read,
};

use super::DisplayType;

// ===========================================================================
// Item alignment (justify-self/items on the inline axis, align-self/items on
// the block axis). Default is `stretch`; `start`/`end`/`center` size the item
// to its content and position it within its grid area.
// ===========================================================================

/// Resolved alignment of an item within its grid area on one axis.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Stretch,
    Start,
    Center,
    End,
}

/// Map a `<self-position>` keyword to an [`Align`] (LTR; `self-*`/`flex-*` fold
/// to the physical start/end, baseline approximated as start by the caller).
fn self_position_align(p: SelfPosition) -> Align {
    match p {
        SelfPosition::Center => Align::Center,
        SelfPosition::End | SelfPosition::SelfEnd | SelfPosition::FlexEnd => Align::End,
        SelfPosition::Start | SelfPosition::SelfStart | SelfPosition::FlexStart => Align::Start,
    }
}

/// The item-level alignment (`justify-self` on the inline axis, `align-self` on
/// the block axis), or `None` for `auto`/`normal` (defer to the container).
fn self_align(item: &dyn StylerAccess, axis: Axis) -> Option<Align> {
    match axis {
        Axis::Horizontal => match item.get_css_property(&PropertyId::JustifySelf) {
            Some(Property::JustifySelf(JustifySelf::Stretch)) => Some(Align::Stretch),
            Some(Property::JustifySelf(JustifySelf::SelfPosition { value, .. })) => {
                Some(self_position_align(value))
            }
            Some(Property::JustifySelf(JustifySelf::Left { .. })) => Some(Align::Start),
            Some(Property::JustifySelf(JustifySelf::Right { .. })) => Some(Align::End),
            _ => None,
        },
        Axis::Vertical => match item.get_css_property(&PropertyId::AlignSelf(VendorPrefix::None)) {
            Some(Property::AlignSelf(AlignSelf::Stretch, _)) => Some(Align::Stretch),
            Some(Property::AlignSelf(AlignSelf::SelfPosition { value, .. }, _)) => {
                Some(self_position_align(value))
            }
            _ => None,
        },
    }
}

/// The container-level alignment (`justify-items` / `align-items`); defaults to
/// `stretch` (grid's initial behavior for `normal`).
fn items_align(container: &dyn StylerAccess, axis: Axis) -> Align {
    match axis {
        Axis::Horizontal => match container.get_css_property(&PropertyId::JustifyItems) {
            Some(Property::JustifyItems(JustifyItems::Stretch)) => Align::Stretch,
            Some(Property::JustifyItems(JustifyItems::SelfPosition { value, .. })) => {
                self_position_align(value)
            }
            Some(Property::JustifyItems(JustifyItems::Left { .. })) => Align::Start,
            Some(Property::JustifyItems(JustifyItems::Right { .. })) => Align::End,
            _ => Align::Stretch,
        },
        Axis::Vertical => {
            match container.get_css_property(&PropertyId::AlignItems(VendorPrefix::None)) {
                Some(Property::AlignItems(AlignItems::Stretch, _)) => Align::Stretch,
                Some(Property::AlignItems(AlignItems::SelfPosition { value, .. }, _)) => {
                    self_position_align(value)
                }
                _ => Align::Stretch,
            }
        }
    }
}

/// The effective alignment of an item on an axis: its own `*-self` if set,
/// otherwise the container's `*-items` (default `stretch`).
fn resolved_align(item: &dyn StylerAccess, container: &dyn StylerAccess, axis: Axis) -> Align {
    self_align(item, axis).unwrap_or_else(|| items_align(container, axis))
}

use lightningcss::vendor_prefix::VendorPrefix;

/// Resolve callback type matching `ComputeFn` / batch resolve.
type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;
/// A boxed styler for a node reached by navigation.
type Styler = Box<dyn StylerAccess>;

// ===========================================================================
// Track model
// ===========================================================================

/// A single resolved-later grid track definition.
#[derive(Clone)]
enum TrackDef {
    /// A fixed length or percentage of the container's content size.
    Length(LengthPercentage),
    /// A flex factor (`<n>fr`).
    Fr(f32),
    /// `auto` / `min-content` / `max-content`: sized to content.
    Auto,
    /// `minmax(min, max)`: floored at `min`, capped at `max`. A flexible `max`
    /// (`fr`) makes this a flex track with `min` as its floor.
    MinMax(Box<TrackDef>, Box<TrackDef>),
}

impl TrackDef {
    fn from_breadth(b: &TrackBreadth) -> TrackDef {
        match b {
            TrackBreadth::Length(lp) => TrackDef::Length(lp.clone()),
            TrackBreadth::Flex(f) => TrackDef::Fr(*f),
            TrackBreadth::Auto | TrackBreadth::MinContent | TrackBreadth::MaxContent => {
                TrackDef::Auto
            }
        }
    }

    fn from_size(ts: &TrackSize) -> TrackDef {
        match ts {
            TrackSize::TrackBreadth(b) => TrackDef::from_breadth(b),
            TrackSize::MinMax { min, max } => TrackDef::MinMax(
                Box::new(TrackDef::from_breadth(min)),
                Box::new(TrackDef::from_breadth(max)),
            ),
            // fit-content(x): approximate as auto (content-based).
            TrackSize::FitContent(_) => TrackDef::Auto,
        }
    }

    /// The track's flex factor, if it is (or maxes out as) a flex track.
    fn flex(&self) -> Option<f32> {
        match self {
            TrackDef::Fr(f) => Some(*f),
            TrackDef::MinMax(_, max) => max.flex(),
            _ => None,
        }
    }
}

/// Convert a `grid-template-{columns,rows}` value into a flat track list,
/// expanding `repeat()`. `axis_size` is the container's content extent on this
/// axis (used to expand `repeat(auto-fill/-fit, …)`).
fn parse_tracks(sizing: &TrackSizing, axis_size: f32, gap: f32) -> Vec<TrackDef> {
    let TrackSizing::TrackList(list) = sizing else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in &list.items {
        match item {
            TrackListItem::TrackSize(ts) => out.push(TrackDef::from_size(ts)),
            TrackListItem::TrackRepeat(rep) => {
                let unit: Vec<TrackDef> = rep.track_sizes.iter().map(TrackDef::from_size).collect();
                if unit.is_empty() {
                    continue;
                }
                let count = match rep.count {
                    RepeatCount::Number(n) => n.max(0) as usize,
                    // auto-fill / auto-fit: fit as many copies as the axis holds.
                    RepeatCount::AutoFill | RepeatCount::AutoFit => {
                        auto_repeat_count(&unit, axis_size, gap)
                    }
                };
                for _ in 0..count {
                    out.extend(unit.iter().cloned());
                }
            }
        }
    }
    out
}

/// How many copies of a `repeat(auto-fill, …)` unit fit in `axis_size`. Uses
/// each track's fixed/minmax-min breadth as its footprint (flex/auto count as
/// 0, matching the spec's "treat as its minimum" for the fill computation).
fn auto_repeat_count(unit: &[TrackDef], axis_size: f32, gap: f32) -> usize {
    let unit_fixed: f32 = unit.iter().map(|t| track_fixed_floor(t, axis_size)).sum();
    let per_copy = unit_fixed + gap * unit.len() as f32;
    if per_copy <= 0.0 || axis_size <= 0.0 {
        return 1;
    }
    // n copies need n*unit_fixed + (n*len - 1)*gap ≤ axis_size.
    let n = ((axis_size + gap) / (unit_fixed + gap * unit.len() as f32)).floor();
    (n as usize).max(1)
}

/// A track's fixed minimum footprint in px (for auto-fill sizing): a length/
/// percentage resolves against `base`; `minmax` uses its min; flex/auto are 0.
fn track_fixed_floor(t: &TrackDef, base: f32) -> f32 {
    match t {
        TrackDef::Length(lp) => lp_to_px(lp, base),
        TrackDef::MinMax(min, _) => track_fixed_floor(min, base),
        TrackDef::Fr(_) | TrackDef::Auto => 0.0,
    }
}

/// Resolve a `LengthPercentage` to px against a reference base. Handles px and
/// percentages (the overwhelming majority of grid tracks); other units / calc
/// fall back to 0, matching the existing offset helper.
fn lp_to_px(lp: &LengthPercentage, base: f32) -> f32 {
    use lightningcss::values::length::LengthValue;
    use lightningcss::values::percentage::DimensionPercentage;
    match lp {
        DimensionPercentage::Dimension(LengthValue::Px(px)) => *px,
        DimensionPercentage::Percentage(p) => base * p.0,
        DimensionPercentage::Dimension(_) | DimensionPercentage::Calc(_) => 0.0,
    }
}

// ===========================================================================
// Reading container CSS (tracks, gaps)
// ===========================================================================

/// Read a track-sizing property (columns or rows) off the container.
fn track_sizing(container: &dyn StylerAccess, axis: Axis) -> TrackSizing<'static> {
    let id = match axis {
        Axis::Horizontal => PropertyId::GridTemplateColumns,
        Axis::Vertical => PropertyId::GridTemplateRows,
    };
    match container.get_css_property(&id) {
        Some(Property::GridTemplateColumns(ts)) | Some(Property::GridTemplateRows(ts)) => ts,
        _ => TrackSizing::None,
    }
}

/// Resolve a `GapValue` to px against `base` (`normal` → 0 for grid).
fn gap_value_px(gap: &GapValue, base: f32) -> f32 {
    match gap {
        GapValue::Normal => 0.0,
        GapValue::LengthPercentage(lp) => lp_to_px(lp, base),
    }
}

/// The container's gap on `axis` in px. Reads `row-gap`/`column-gap`, falling
/// back to the `gap` shorthand. `base` is the container content extent on the
/// SAME axis (percentage gaps resolve against it).
fn axis_gap(container: &dyn StylerAccess, axis: Axis, base: f32) -> f32 {
    let longhand = match axis {
        Axis::Horizontal => PropertyId::ColumnGap,
        Axis::Vertical => PropertyId::RowGap,
    };
    match container.get_css_property(&longhand) {
        Some(Property::ColumnGap(g)) | Some(Property::RowGap(g)) => return gap_value_px(&g, base),
        _ => {}
    }
    if let Some(Property::Gap(g)) = container.get_css_property(&PropertyId::Gap) {
        let v = match axis {
            Axis::Horizontal => g.column,
            Axis::Vertical => g.row,
        };
        return gap_value_px(&v, base);
    }
    0.0
}

// ===========================================================================
// Placement
// ===========================================================================

/// A grid item placed in the cell grid (0-based top-left + spans).
struct Placed {
    node: NodeId,
    row: usize,
    col: usize,
    row_span: usize,
    col_span: usize,
}

/// The container's placement result: where each item sits, plus the column and
/// row track definitions and gaps. Carries no resolved track *sizes*, so
/// building it reads only display types and placement properties — never
/// width/height — keeping the two axes acyclic.
struct GridPlan {
    items: Vec<Placed>,
    col_defs: Vec<TrackDef>,
    row_defs: Vec<TrackDef>,
    /// Sizing for implicit tracks past the explicit defs (`grid-auto-columns` /
    /// `grid-auto-rows`); defaults to `auto`.
    auto_col: TrackDef,
    auto_row: TrackDef,
    n_cols: usize,
    n_rows: usize,
}

/// Whether the container's `grid-auto-flow` fills columns (vs the default rows).
fn auto_flow_column(container: &dyn StylerAccess) -> bool {
    use lightningcss::properties::grid::GridAutoFlow;
    matches!(
        container.get_css_property(&PropertyId::GridAutoFlow),
        Some(Property::GridAutoFlow(f)) if f.contains(GridAutoFlow::Column)
    )
}

/// The implicit-track sizing for an axis (`grid-auto-columns`/`grid-auto-rows`),
/// or `auto` when unset. Only the first size of the list is used (the list
/// repeats for successive implicit tracks; one entry covers the common case).
fn auto_track(container: &dyn StylerAccess, axis: Axis) -> TrackDef {
    let id = match axis {
        Axis::Horizontal => PropertyId::GridAutoColumns,
        Axis::Vertical => PropertyId::GridAutoRows,
    };
    match container.get_css_property(&id) {
        Some(Property::GridAutoColumns(list)) | Some(Property::GridAutoRows(list)) => list
            .0
            .first()
            .map(TrackDef::from_size)
            .unwrap_or(TrackDef::Auto),
        _ => TrackDef::Auto,
    }
}

/// Whether a node participates in grid layout (an in-flow element child).
fn is_grid_item(styler: &dyn StylerAccess) -> bool {
    // Text nodes between items are not grid items; only elements with a box.
    !styler.is_intrinsic() && DisplayType::of_element(styler).is_some()
}

/// Children of the container in DOM order (see [`super::table`] for why the
/// reverse is needed).
fn children_in_order(styler: &dyn StylerAccess) -> Vec<Styler> {
    let mut children = styler.related_iter(MultiRelationship::Children);
    children.reverse();
    children
}

/// Parse `grid-template-areas` into a `name → (row, col, row_span, col_span)`
/// map (each area is the bounding box of its same-named cells) plus the column
/// count the template declares. Empty when no named areas are set.
fn grid_areas(
    container: &dyn StylerAccess,
) -> (HashMap<String, (usize, usize, usize, usize)>, usize) {
    use lightningcss::properties::grid::GridTemplateAreas;
    let Some(Property::GridTemplateAreas(GridTemplateAreas::Areas { columns, areas })) =
        container.get_css_property(&PropertyId::GridTemplateAreas)
    else {
        return (HashMap::new(), 0);
    };
    let cols = (columns as usize).max(1);
    // Accumulate each name's min/max row & col.
    let mut bounds: HashMap<String, (usize, usize, usize, usize)> = HashMap::new();
    for (i, cell) in areas.iter().enumerate() {
        if let Some(name) = cell {
            let (r, c) = (i / cols, i % cols);
            bounds
                .entry(name.clone())
                .and_modify(|(r0, c0, r1, c1)| {
                    *r0 = (*r0).min(r);
                    *c0 = (*c0).min(c);
                    *r1 = (*r1).max(r);
                    *c1 = (*c1).max(c);
                })
                .or_insert((r, c, r, c));
        }
    }
    let map = bounds
        .into_iter()
        .map(|(name, (r0, c0, r1, c1))| (name, (r0, c0, r1 - r0 + 1, c1 - c0 + 1)))
        .collect();
    (map, cols)
}

/// The named grid area an item is assigned to via `grid-area: <name>` (which
/// sets its start lines to `GridLine::Area`), if any.
fn item_area_name(item: &dyn StylerAccess) -> Option<String> {
    match grid_line(item, PropertyId::GridRowStart) {
        GridLine::Area { name } => Some(name.0.as_ref().to_string()),
        _ => None,
    }
}

/// Read a `GridLine` placement longhand off an item.
fn grid_line(item: &dyn StylerAccess, id: PropertyId<'static>) -> GridLine<'static> {
    match item.get_css_property(&id) {
        Some(Property::GridColumnStart(l))
        | Some(Property::GridColumnEnd(l))
        | Some(Property::GridRowStart(l))
        | Some(Property::GridRowEnd(l)) => l,
        _ => GridLine::Auto,
    }
}

/// Resolve an item's `(start, span)` on one axis from its start/end grid lines.
/// `start` is a 0-based track index or `None` for auto-placement. Only positive
/// explicit line numbers and `span N` are honored.
fn placement(start_line: &GridLine, end_line: &GridLine) -> (Option<usize>, usize) {
    let start = match start_line {
        GridLine::Line { index, .. } if *index >= 1 => Some((*index - 1) as usize),
        _ => None,
    };
    let span = match (start_line, end_line) {
        // `span N` on either edge.
        (GridLine::Span { index, .. }, _) | (_, GridLine::Span { index, .. }) => {
            (*index).max(1) as usize
        }
        // explicit start line .. explicit end line.
        (GridLine::Line { index: s, .. }, GridLine::Line { index: e, .. }) if e > s => {
            (*e - *s) as usize
        }
        _ => 1,
    };
    (start, span)
}

/// Whether any cell of the `span`-sized block at `(row, col)` is occupied.
fn block_occupied(
    occ: &[Vec<bool>],
    row: usize,
    col: usize,
    row_span: usize,
    col_span: usize,
) -> bool {
    for r in row..row + row_span {
        for c in col..col + col_span {
            if occ
                .get(r)
                .and_then(|cols| cols.get(c))
                .copied()
                .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
}

/// Mark the `span`-sized block at `(row, col)` occupied, growing the grid.
fn mark_block(occ: &mut Vec<Vec<bool>>, row: usize, col: usize, row_span: usize, col_span: usize) {
    for r in row..row + row_span {
        if r >= occ.len() {
            occ.resize(r + 1, Vec::new());
        }
        let cols = &mut occ[r];
        if col + col_span > cols.len() {
            cols.resize(col + col_span, false);
        }
        for c in col..col + col_span {
            cols[c] = true;
        }
    }
}

/// Build the placement plan for a grid container. Records a child dependency on
/// the container so structural mutations invalidate the memoized plan.
fn build_plan(container: &dyn StylerAccess) -> GridPlan {
    record_children_read(container.node_id());

    // Track definitions. Tracks that need the container size to expand
    // (percentage / auto-fill repeats) are resolved against it later; placement
    // only needs the *count* of columns, so a 0 base for expansion is fine here
    // except for auto-fill, which we expand against the content width below.
    let content_w = 0.0; // placement is size-agnostic; auto-fill handled in sizing.
    let col_defs = parse_tracks(&track_sizing(container, Axis::Horizontal), content_w, 0.0);
    let row_defs = parse_tracks(&track_sizing(container, Axis::Vertical), content_w, 0.0);

    // Named grid areas (`grid-template-areas`) declare both a placement map and
    // a column count, which can exceed the explicit `grid-template-columns`.
    let (areas, areas_cols) = grid_areas(container);

    // `grid-auto-flow: column` fills down each column before moving to the next;
    // the default fills across each row. The bounded axis (the one the cursor
    // wraps on) is columns for row-flow and rows for column-flow; the other axis
    // grows with implicit tracks.
    let column_flow = auto_flow_column(container);
    let explicit_cols = col_defs.len().max(areas_cols);
    let explicit_rows = row_defs.len();
    let col_wrap = explicit_cols.max(1);
    let row_wrap = explicit_rows.max(1);

    let mut occ: Vec<Vec<bool>> = Vec::new();
    let mut items: Vec<Placed> = Vec::new();

    // Auto-placement cursor.
    let mut cur_row = 0usize;
    let mut cur_col = 0usize;

    for child in children_in_order(container) {
        if !is_grid_item(child.as_ref()) {
            continue;
        }
        // `grid-area: <name>` placing the item into a named template area is a
        // fully-explicit placement; otherwise fall back to line-based placement.
        let area = item_area_name(child.as_ref()).and_then(|n| areas.get(&n).copied());
        let (col_start, col_span_raw, row_start, row_span) = if let Some((r, c, rs, cs)) = area {
            (Some(c), cs, Some(r), rs)
        } else {
            let (cs, csp) = placement(
                &grid_line(child.as_ref(), PropertyId::GridColumnStart),
                &grid_line(child.as_ref(), PropertyId::GridColumnEnd),
            );
            let (rs, rsp) = placement(
                &grid_line(child.as_ref(), PropertyId::GridRowStart),
                &grid_line(child.as_ref(), PropertyId::GridRowEnd),
            );
            (cs, csp, rs, rsp)
        };
        // Columns are bounded only in row-flow; in column-flow they grow freely.
        let col_span = if column_flow {
            col_span_raw.max(1)
        } else {
            col_span_raw.min(col_wrap).max(1)
        };

        let (row, col) = match (row_start, col_start) {
            // Fully explicit: place exactly there.
            (Some(r), Some(c)) => {
                let c = if column_flow {
                    c
                } else {
                    c.min(col_wrap.saturating_sub(1))
                };
                (r, c)
            }
            // Explicit column only: scan rows downward at that column.
            (None, Some(c)) => {
                let c = if column_flow {
                    c
                } else {
                    c.min(col_wrap.saturating_sub(1))
                };
                let mut r = 0;
                while block_occupied(&occ, r, c, row_span, col_span) {
                    r += 1;
                }
                (r, c)
            }
            // Explicit row only: scan columns across that row band.
            (Some(r), None) => {
                let mut c = 0;
                while block_occupied(&occ, r, c, row_span, col_span)
                    && (column_flow || c + col_span <= col_wrap)
                {
                    c += 1;
                }
                (r, c)
            }
            // Auto: column-major sweep (fill each column) when column-flow, else
            // the row-major sweep (fill each row).
            (None, None) if column_flow => {
                let mut r = cur_row;
                let mut c = cur_col;
                loop {
                    if r + row_span > row_wrap {
                        c += 1;
                        r = 0;
                    }
                    if !block_occupied(&occ, r, c, row_span, col_span) {
                        break;
                    }
                    r += 1;
                }
                cur_row = r + row_span;
                cur_col = c;
                (r, c)
            }
            (None, None) => {
                let mut r = cur_row;
                let mut c = cur_col;
                loop {
                    if c + col_span > col_wrap {
                        r += 1;
                        c = 0;
                    }
                    if !block_occupied(&occ, r, c, row_span, col_span) {
                        break;
                    }
                    c += 1;
                }
                cur_row = r;
                cur_col = c + col_span;
                (r, c)
            }
        };

        mark_block(&mut occ, row, col, row_span, col_span);
        items.push(Placed {
            node: child.node_id(),
            row,
            col,
            row_span,
            col_span,
        });
    }

    // Final track counts grow to cover both the explicit templates and every
    // placed item (implicit tracks).
    let placed_cols = items
        .iter()
        .map(|it| it.col + it.col_span)
        .max()
        .unwrap_or(0);
    let placed_rows = items
        .iter()
        .map(|it| it.row + it.row_span)
        .max()
        .unwrap_or(0);
    let n_cols = placed_cols.max(explicit_cols).max(1);
    let n_rows = placed_rows.max(explicit_rows);

    GridPlan {
        items,
        col_defs,
        row_defs,
        auto_col: auto_track(container, Axis::Horizontal),
        auto_row: auto_track(container, Axis::Vertical),
        n_cols,
        n_rows,
    }
}

// ===========================================================================
// Track sizing
// ===========================================================================

/// Resolve every track on `axis` to a final px size. `content_size` is the
/// container's content extent on that axis (for percentages and free-space /
/// `fr` distribution). `content_of(track)` supplies the content-based size for
/// `auto` tracks (max over the items that live solely in that track).
fn size_tracks(
    defs: &[TrackDef],
    n_tracks: usize,
    content_size: Subpixel,
    gap: Subpixel,
    auto_def: &TrackDef,
    mut content_of: impl FnMut(usize) -> Subpixel,
) -> Vec<Subpixel> {
    // Pad an explicit-but-short def list with the implicit-track sizing
    // (`grid-auto-columns`/`grid-auto-rows`, default `auto`).
    let get = |i: usize| defs.get(i).cloned().unwrap_or_else(|| auto_def.clone());
    let base_f = content_size.to_f32();
    let total_gap = gap * Subpixel::raw((n_tracks as i32 - 1).max(0));
    let avail = (content_size - total_gap).max(Subpixel::ZERO);

    // Base sizes + per-track flex factor.
    let mut sizes = vec![Subpixel::ZERO; n_tracks];
    let mut flex = vec![0.0f32; n_tracks];
    for i in 0..n_tracks {
        let def = get(i);
        flex[i] = def.flex().unwrap_or(0.0);
        sizes[i] = base_size(&def, base_f, || content_of(i));
    }

    // Distribute leftover space to flex tracks (after fixed/auto bases).
    let total_flex: f32 = flex.iter().sum();
    if total_flex > 0.0 {
        let non_flex: Subpixel = sizes
            .iter()
            .zip(&flex)
            .filter(|(_, f)| **f == 0.0)
            .map(|(s, _)| *s)
            .fold(Subpixel::ZERO, |a, b| a + b);
        let flex_space = (avail - non_flex).max(Subpixel::ZERO).to_f32();
        if flex_space > 0.0 {
            let unit = flex_space / total_flex;
            for i in 0..n_tracks {
                if flex[i] > 0.0 {
                    let flexed = Subpixel::from_f32(unit * flex[i]);
                    sizes[i] = sizes[i].max(flexed);
                }
            }
        }
    }

    sizes
}

/// A track's base (pre-flex) size: a length/percentage resolves against `base`;
/// `auto` uses the content callback; `fr` floors at 0; `minmax` floors at its
/// min and (for a fixed max) caps there.
fn base_size(def: &TrackDef, base: f32, content: impl FnOnce() -> Subpixel) -> Subpixel {
    match def {
        TrackDef::Length(lp) => Subpixel::from_f32(lp_to_px(lp, base)),
        TrackDef::Fr(_) => Subpixel::ZERO,
        TrackDef::Auto => content(),
        TrackDef::MinMax(min, max) => {
            let lo = base_size(min, base, content);
            // A fixed max caps the base; a flex max leaves it to flex distribution.
            match max.as_ref() {
                TrackDef::Length(lp) => lo.min(Subpixel::from_f32(lp_to_px(lp, base))),
                _ => lo,
            }
        }
    }
}

/// Prefix offsets of each track: `start[i] = Σ_{k<i}(size[k] + gap)`.
fn track_starts(sizes: &[Subpixel], gap: Subpixel) -> Vec<Subpixel> {
    let mut starts = Vec::with_capacity(sizes.len() + 1);
    let mut running = Subpixel::ZERO;
    for s in sizes {
        starts.push(running);
        running += *s + gap;
    }
    starts.push(running);
    starts
}

// ===========================================================================
// Container content size + item content contributions
// ===========================================================================

/// The container's content width (border-box width minus padding and border).
fn container_content_width(container: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    super::size::content_size_query(container, Axis::Horizontal)
        .and_then(|f| resolve(f, container.node_id(), container))
        .unwrap_or(Subpixel::ZERO)
}

/// An item's preferred (max-content) border-box width — for `auto` columns.
fn item_pref_width(item: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    if item.get_css_property(&PropertyId::Width).is_some() {
        return resolve(css_val!(Width), item.node_id(), item).unwrap_or(Subpixel::ZERO);
    }
    let content = resolve(max_content_width!(), item.node_id(), item).unwrap_or(Subpixel::ZERO);
    content + horiz_extra(item, resolve)
}

/// Padding + border on the inline axis.
fn horiz_extra(item: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    let pl = resolve(css_prop!(PaddingLeft), item.node_id(), item).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), item.node_id(), item).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), item.node_id(), item).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), item.node_id(), item).unwrap_or(Subpixel::ZERO);
    pl + pr + bl + br
}

/// An item's content-based border-box height (laid out as a block) — for `auto`
/// rows. Reads the inline axis only indirectly (block height at the item's
/// resolved width), so it never depends on row sizing.
fn item_pref_height(item: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    if item.get_css_property(&PropertyId::Height).is_some() {
        return resolve(css_val!(Height), item.node_id(), item).unwrap_or(Subpixel::ZERO);
    }
    // A flex-container grid item must be measured via its flex content size, not
    // `block_size`: block-sizing a flex container reaches into its flex-item
    // children, whose main size cycles back into this item's grid-track height
    // and collapses the whole subtree to 0 (see `grid_item_content_size`).
    super::flex::grid_item_content_size(item.node_id(), item, Axis::Vertical, resolve)
        .unwrap_or(Subpixel::ZERO)
}

/// Whether any of the first `n` tracks is content-sized (`auto`) — either an
/// explicit `auto`/`min/max-content` def or an implicit track past the def list.
/// When false, the (potentially O(n²)) per-item content pass is skipped.
fn any_content_track(defs: &[TrackDef], n: usize) -> bool {
    if n > defs.len() {
        return true; // implicit tracks default to auto
    }
    defs.iter().take(n).any(|d| matches!(d, TrackDef::Auto))
}

/// Resolve the column track sizes for a plan.
fn column_sizes(
    plan: &GridPlan,
    container: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Vec<Subpixel> {
    let content_w = container_content_width(container, resolve);
    let gap = Subpixel::from_f32(axis_gap(container, Axis::Horizontal, content_w.to_f32()));
    // Content of an auto column = max preferred width of single-column items in it.
    let pref: HashMap<usize, Subpixel> = if any_content_track(&plan.col_defs, plan.n_cols) {
        single_track_content(plan, true, |node| {
            node_styler(container, node)
                .map(|i| item_pref_width(i.as_ref(), resolve))
                .unwrap_or(Subpixel::ZERO)
        })
    } else {
        HashMap::new()
    };
    size_tracks(
        &plan.col_defs,
        plan.n_cols,
        content_w,
        gap,
        &plan.auto_col,
        |i| pref.get(&i).copied().unwrap_or(Subpixel::ZERO),
    )
}

/// Resolve the row track sizes for a plan.
fn row_sizes(
    plan: &GridPlan,
    container: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Vec<Subpixel> {
    // Row percentages resolve against the container content *height*, which is
    // itself derived from rows; to stay acyclic, resolve row percentages
    // against 0 (rare) and size auto rows from content.
    let content_w = container_content_width(container, resolve);
    let gap = Subpixel::from_f32(axis_gap(container, Axis::Vertical, content_w.to_f32()));
    let pref: HashMap<usize, Subpixel> = if any_content_track(&plan.row_defs, plan.n_rows) {
        single_track_content(plan, false, |node| {
            node_styler(container, node)
                .map(|i| item_pref_height(i.as_ref(), resolve))
                .unwrap_or(Subpixel::ZERO)
        })
    } else {
        HashMap::new()
    };
    // Size rows from their defs (fixed/auto/percent) against any definite
    // container height (so percentage rows resolve and `fr` rows flex).
    let definite_h = definite_content_height(container, resolve);
    let mut sizes = size_tracks(
        &plan.row_defs,
        plan.n_rows,
        definite_h.unwrap_or(Subpixel::ZERO),
        gap,
        &plan.auto_row,
        |i| pref.get(&i).copied().unwrap_or(Subpixel::ZERO),
    );

    // align-content: stretch (the grid default for `normal`) grows the rows to
    // fill a definite container height, distributing the leftover equally. This
    // is what lets `align-items`/`align-self` center an item in the full height.
    if let Some(content_h) = definite_h
        && align_content_stretches(container)
        && plan.n_rows > 0
    {
        let total_gap = gap * Subpixel::raw((plan.n_rows as i32 - 1).max(0));
        let used = sizes.iter().fold(Subpixel::ZERO, |a, b| a + *b) + total_gap;
        let leftover = content_h - used;
        if leftover > Subpixel::ZERO {
            let per = leftover / Subpixel::raw(plan.n_rows as i32);
            let mut distributed = Subpixel::ZERO;
            for s in sizes.iter_mut() {
                *s += per;
                distributed += per;
            }
            // Hand any rounding remainder to the first row so rows fill exactly.
            if let Some(first) = sizes.first_mut() {
                *first += leftover - distributed;
            }
        }
    }
    sizes
}

/// The container's definite content height (border-box minus vertical padding
/// and border), or `None` when `height` is `auto`. Reading it requires an
/// explicit height — for `auto` the height derives from the rows, so consulting
/// it here would be circular.
fn definite_content_height(
    container: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let prop = container.get_css_property(&PropertyId::Height)?;
    if super::size::is_auto_size(&prop) {
        return None;
    }
    super::size::content_size_query(container, Axis::Vertical)
        .and_then(|f| resolve(f, container.node_id(), container))
}

/// Whether `align-content` stretches the rows: true for `normal` (grid's
/// default) and explicit `stretch`, false for any positional/distribution value.
fn align_content_stretches(container: &dyn StylerAccess) -> bool {
    use lightningcss::properties::align::{AlignContent, ContentDistribution};
    match container.get_css_property(&PropertyId::AlignContent(VendorPrefix::None)) {
        None => true,
        Some(Property::AlignContent(AlignContent::Normal, _)) => true,
        Some(Property::AlignContent(
            AlignContent::ContentDistribution(ContentDistribution::Stretch),
            _,
        )) => true,
        _ => false,
    }
}

/// For each track index, the max content contribution of items that occupy that
/// track alone (span 1). `columns` selects the axis.
fn single_track_content(
    plan: &GridPlan,
    columns: bool,
    mut content: impl FnMut(NodeId) -> Subpixel,
) -> HashMap<usize, Subpixel> {
    let mut map: HashMap<usize, Subpixel> = HashMap::new();
    for it in &plan.items {
        let (track, span) = if columns {
            (it.col, it.col_span)
        } else {
            (it.row, it.row_span)
        };
        if span == 1 {
            let c = content(it.node);
            let e = map.entry(track).or_insert(Subpixel::ZERO);
            *e = (*e).max(c);
        }
    }
    map
}

/// Find a child styler of `container` by node id.
fn node_styler(container: &dyn StylerAccess, node: NodeId) -> Option<Styler> {
    children_in_order(container)
        .into_iter()
        .find(|c| c.node_id() == node)
}

// ===========================================================================
// Memoized batches (one plan + track sizing per container)
// ===========================================================================

static GRID_ITEM_WIDTH: Formula = Formula::Imperative(grid_item_width_batch);
static GRID_ITEM_HEIGHT: Formula = Formula::Imperative(grid_item_height_batch);
static GRID_ITEM_X: Formula = Formula::Imperative(grid_item_x_batch);
static GRID_ITEM_Y: Formula = Formula::Imperative(grid_item_y_batch);

/// The container of an item (its DOM parent).
fn container_of(item: &dyn StylerAccess) -> Styler {
    item.related(SingleRelationship::Parent)
}

/// Width of an item's grid area = Σ spanned column widths + spanned gaps.
fn grid_item_width_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let container = container_of(styler);
    let plan = build_plan(container.as_ref());
    let sizes = column_sizes(&plan, container.as_ref(), resolve);
    let gap = Subpixel::from_f32(axis_gap(
        container.as_ref(),
        Axis::Horizontal,
        container_content_width(container.as_ref(), resolve).to_f32(),
    ));
    Some(area_extents(&plan, &sizes, gap, true))
}

/// Height of an item's grid area = Σ spanned row heights + spanned gaps.
fn grid_item_height_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let container = container_of(styler);
    let plan = build_plan(container.as_ref());
    let sizes = row_sizes(&plan, container.as_ref(), resolve);
    let content_w = container_content_width(container.as_ref(), resolve);
    let gap = Subpixel::from_f32(axis_gap(
        container.as_ref(),
        Axis::Vertical,
        content_w.to_f32(),
    ));
    Some(area_extents(&plan, &sizes, gap, false))
}

/// Local x of each item = its start column's offset plus the inline-axis
/// alignment offset (`justify-*`) of the item within its grid area.
fn grid_item_x_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let container = container_of(styler);
    let plan = build_plan(container.as_ref());
    let sizes = column_sizes(&plan, container.as_ref(), resolve);
    let gap = Subpixel::from_f32(axis_gap(
        container.as_ref(),
        Axis::Horizontal,
        container_content_width(container.as_ref(), resolve).to_f32(),
    ));
    let starts = track_starts(&sizes, gap);
    let areas = area_extents(&plan, &sizes, gap, true);
    Some(aligned_offsets(
        &plan,
        container.as_ref(),
        resolve,
        Axis::Horizontal,
        &starts,
        &areas,
        |it| it.col,
    ))
}

/// Local y of each item = its start row's offset plus the block-axis alignment
/// offset (`align-*`) of the item within its grid area.
fn grid_item_y_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let container = container_of(styler);
    let plan = build_plan(container.as_ref());
    let sizes = row_sizes(&plan, container.as_ref(), resolve);
    let content_w = container_content_width(container.as_ref(), resolve);
    let gap = Subpixel::from_f32(axis_gap(
        container.as_ref(),
        Axis::Vertical,
        content_w.to_f32(),
    ));
    let starts = track_starts(&sizes, gap);
    let areas = area_extents(&plan, &sizes, gap, false);
    Some(aligned_offsets(
        &plan,
        container.as_ref(),
        resolve,
        Axis::Vertical,
        &starts,
        &areas,
        |it| it.row,
    ))
}

/// Track-start offset of each item plus its in-area alignment shift. `areas` is
/// the per-item area extent on this axis (`(node, extent)` pairs); `track_of`
/// selects the item's start column or row. For `stretch` the item fills the
/// area (shift 0); otherwise it is sized to content and shifted to start / end /
/// center within the area's slack.
fn aligned_offsets(
    plan: &GridPlan,
    container: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
    axis: Axis,
    starts: &[Subpixel],
    areas: &[(NodeId, Subpixel)],
    track_of: impl Fn(&Placed) -> usize,
) -> Vec<(NodeId, Subpixel)> {
    plan.items
        .iter()
        .zip(areas)
        .map(|(it, (_, area))| {
            let track_start = starts.get(track_of(it)).copied().unwrap_or(Subpixel::ZERO);
            let align = node_styler(container, it.node)
                .map(|item| resolved_align(item.as_ref(), container, axis))
                .unwrap_or(Align::Stretch);
            if align == Align::Stretch {
                return (it.node, track_start);
            }
            let item_size = node_styler(container, it.node)
                .and_then(|item| {
                    super::size::size_query(item.as_ref(), axis)
                        .and_then(|f| resolve(f, it.node, item.as_ref()))
                })
                .unwrap_or(*area);
            let slack = (*area - item_size).max(Subpixel::ZERO);
            let shift = match align {
                Align::End => slack,
                Align::Center => slack / Subpixel::raw(2),
                _ => Subpixel::ZERO,
            };
            (it.node, track_start + shift)
        })
        .collect()
}

/// Per-item area extent (width or height) = Σ spanned track sizes + interior gaps.
fn area_extents(
    plan: &GridPlan,
    sizes: &[Subpixel],
    gap: Subpixel,
    columns: bool,
) -> Vec<(NodeId, Subpixel)> {
    plan.items
        .iter()
        .map(|it| {
            let (start, span) = if columns {
                (it.col, it.col_span)
            } else {
                (it.row, it.row_span)
            };
            let mut extent = gap * Subpixel::raw((span as i32 - 1).max(0));
            for t in start..start + span {
                extent += sizes.get(t).copied().unwrap_or(Subpixel::ZERO);
            }
            (it.node, extent)
        })
        .collect()
}

// ===========================================================================
// Public entry points (size / offset / item size)
// ===========================================================================

/// Size formula for a grid container. Width behaves like a block (fills the
/// containing block / honors explicit width — handled upstream); height is the
/// sum of row tracks plus row gaps plus the container's vertical padding/border.
pub fn grid_size(styler: &dyn StylerAccess, axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => super::block::block_size(styler, Axis::Horizontal),
        Axis::Vertical => compute!(grid_container_height),
    }
}

/// Auto (content) border-box height of a grid container.
fn grid_container_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let plan = build_plan(styler);
    let sizes = row_sizes(&plan, styler, resolve);
    let content_w = container_content_width(styler, resolve);
    let gap = Subpixel::from_f32(axis_gap(styler, Axis::Vertical, content_w.to_f32()));
    let mut content_h = Subpixel::ZERO;
    for (i, s) in sizes.iter().enumerate() {
        if i > 0 {
            content_h += gap;
        }
        content_h += *s;
    }
    let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(content_h + pt + pb + bt + bb)
}

/// Local offset of a grid item within its container's content box.
pub fn grid_offset(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => &GRID_ITEM_X,
        Axis::Vertical => &GRID_ITEM_Y,
    }
}

/// Size formula for a grid *item* (a child of a grid container). The item is
/// stretched to its grid area on both axes unless it has an explicit size.
pub fn grid_item_size(axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => compute!(grid_item_width_resolved),
        Axis::Vertical => compute!(grid_item_height_resolved),
    }
}

fn grid_item_width_resolved(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    if let Some(prop) = styler.get_css_property(&PropertyId::Width)
        && !super::size::is_auto_size(&prop)
    {
        return resolve(css_val!(Width), node, styler);
    }
    // `justify-self`/`justify-items` other than `stretch` size the item to its
    // content (shrink-to-fit) rather than filling its grid area.
    let container = container_of(styler);
    if resolved_align(styler, container.as_ref(), Axis::Horizontal) != Align::Stretch {
        return Some(item_pref_width(styler, resolve));
    }
    resolve(&GRID_ITEM_WIDTH, node, styler)
}

fn grid_item_height_resolved(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    if let Some(prop) = styler.get_css_property(&PropertyId::Height)
        && !super::size::is_auto_size(&prop)
    {
        return resolve(css_val!(Height), node, styler);
    }
    // `align-self`/`align-items` other than `stretch` size the item to its
    // content height rather than filling its grid area.
    let container = container_of(styler);
    if resolved_align(styler, container.as_ref(), Axis::Vertical) != Align::Stretch {
        return Some(item_pref_height(styler, resolve));
    }
    resolve(&GRID_ITEM_HEIGHT, node, styler)
}
