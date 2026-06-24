//! Table layout (CSS 2.2 §17), auto-layout, separated-borders model.
//!
//! Scope: the common `table > [row-group] > row > cell` structure that
//! html5ever produces (it auto-inserts `<tbody>`). A [`Slots`] grid is built per
//! table: rows and cells are assigned grid slots honoring `colspan`/`rowspan`
//! (HTML attributes, read via [`StylerAccess::get_attribute`]). Column widths
//! are resolved by the auto algorithm — each column is as wide as its widest
//! non-spanning cell's preferred width; cells spanning columns widen the spanned
//! columns only when their content doesn't already fit. Row heights are the
//! tallest cell in the row, with row-spanning cells distributed across the rows
//! they cover.
//!
//! Performance: the per-table slot grid, column widths, and row heights are
//! memoized through the resolver's batch mechanism. Cell metrics (width, x,
//! height) are produced by one batch per row (cells are direct children of a
//! row); row heights by one batch per row-group (rows are direct children of a
//! group). So each row/group rebuilds the grid once instead of once per cell
//! query, and every individual cell/row reads its value in O(1).
//!
//! `border-collapse: collapse` is modeled for the common uniform-border case:
//! border-spacing is dropped, cells tile flush, and each edge's collapsed border
//! (the wider of the table's and the edge cells' borders) contributes half its
//! width outside the grid — so the grid is inset by half the outer border and
//! cell content by half its own border. Per-edge border *conflict resolution*
//! for non-uniform borders (style/color priority) is approximated by the
//! representative-cell border.
//!
//! Not yet modeled (cells/tables that use these fall back to approximate
//! behaviour): `<col>`/`<colgroup>` sizing, `<caption>`, percentage column
//! widths, and `table-layout: fixed`. Column/row distribution of over-wide
//! spanning cells is an equal split, which matches Chromium when the spanned
//! tracks are empty or equal but can differ from its proportional
//! redistribution otherwise.

use std::collections::HashMap;

use lightningcss::properties::PropertyId;
use rewrite_core::{
    Axis, Formula, MultiRelationship, NodeId, SingleRelationship, StylerAccess, Subpixel,
    record_children_read,
};

use super::DisplayType;

/// Resolve callback type matching `ComputeFn`.
type ResolveFn<'a> =
    dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel> + 'a;

/// A boxed styler for a node reached by navigation.
type Styler = Box<dyn StylerAccess>;

// ===========================================================================
// Structural helpers
// ===========================================================================

/// A node's children in DOM order. `related_iter(Children)` yields *reverse* DOM
/// order (only `OrderedChildren` is reversed back), so table layout — which is
/// order-sensitive for columns and row stacking — reverses it here.
fn children_in_order(styler: &dyn StylerAccess) -> Vec<Styler> {
    let mut children = styler.related_iter(MultiRelationship::Children);
    children.reverse();
    children
}

/// Whether a styler is a `table-cell`.
fn is_cell(styler: &dyn StylerAccess) -> bool {
    matches!(
        DisplayType::of_element(styler),
        Some(DisplayType::TableCell)
    )
}

/// Whether a styler is a `table-row`.
fn is_row(styler: &dyn StylerAccess) -> bool {
    matches!(DisplayType::of_element(styler), Some(DisplayType::TableRow))
}

/// Whether a styler is a `table-*-group` (row/header/footer group).
fn is_row_group(styler: &dyn StylerAccess) -> bool {
    matches!(
        DisplayType::of_element(styler),
        Some(DisplayType::TableRowGroup)
    )
}

/// Whether a styler is the `table` box itself.
fn is_table(styler: &dyn StylerAccess) -> bool {
    matches!(DisplayType::of_element(styler), Some(DisplayType::Table))
}

/// Walk up from a row or cell to the enclosing `table` box.
fn table_of(styler: &dyn StylerAccess) -> Option<Styler> {
    let mut current = styler.related(SingleRelationship::Parent);
    // Bound the walk; tables nest at most table>group>row>cell plus anonymous
    // boxes, so a handful of hops always suffices.
    for _ in 0..8 {
        if is_table(current.as_ref()) {
            return Some(current);
        }
        let parent = current.related(SingleRelationship::Parent);
        if parent.node_id() == current.node_id() {
            return None;
        }
        current = parent;
    }
    None
}

/// Parse an HTML span attribute (`colspan`/`rowspan`) as a positive integer,
/// defaulting to 1 when absent or invalid (matching the HTML parsing rules
/// closely enough for layout: non-numeric or zero/negative → 1).
fn parse_span(cell: &dyn StylerAccess, attr: &str) -> usize {
    cell.get_attribute(attr)
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&span| span >= 1)
        .unwrap_or(1)
}

/// The table's `(horizontal, vertical)` border-spacing in pixels. Read off the
/// table box (UA default `2px`; authors override). `border-collapse` is not
/// modeled — lightningcss doesn't parse it — so a table that relies solely on
/// `border-collapse: collapse` to remove gaps keeps the default spacing; resets
/// that also set `border-spacing: 0` (the common pattern) are honored.
fn table_spacing(table: &dyn StylerAccess) -> (Subpixel, Subpixel) {
    use lightningcss::properties::Property;
    match table.get_css_property(&PropertyId::BorderSpacing) {
        Some(Property::BorderSpacing(size)) => (
            size.0.to_px().map_or(Subpixel::ZERO, Subpixel::from_f32),
            size.1.to_px().map_or(Subpixel::ZERO, Subpixel::from_f32),
        ),
        _ => (Subpixel::ZERO, Subpixel::ZERO),
    }
}

/// Whether the table uses `border-collapse: collapse`. The property is untyped
/// in this lightningcss (read as an unknown custom property, like `float`); in
/// the collapsed model border-spacing is dropped and adjacent borders merge.
fn border_collapse(table: &dyn StylerAccess) -> bool {
    use lightningcss::properties::Property;
    use lightningcss::properties::custom::{CustomPropertyName, Token, TokenOrValue};
    use lightningcss::values::ident::Ident;
    let pid = PropertyId::Custom(CustomPropertyName::Unknown(Ident("border-collapse".into())));
    let Some(Property::Custom(custom)) = table.get_css_property(&pid) else {
        return false;
    };
    custom
        .value
        .0
        .iter()
        .any(|t| matches!(t, TokenOrValue::Token(Token::Ident(kw)) if kw.as_ref() == "collapse"))
}

/// The half-border insets `(left, top, right, bottom)` the collapsed-borders
/// model adds around the cell grid: on each edge the table's own border and the
/// edge cells' borders collapse to the wider one, and half of it sits outside
/// the cell box (centered on the table's outer grid line). Uniform cell borders
/// — the overwhelmingly common case — are read from a representative cell; the
/// table's own border is maxed in per side. Zero when not collapsing.
fn collapse_offsets(
    slots: &Slots,
    table: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> (Subpixel, Subpixel, Subpixel, Subpixel) {
    if !slots.collapse {
        return (
            Subpixel::ZERO,
            Subpixel::ZERO,
            Subpixel::ZERO,
            Subpixel::ZERO,
        );
    }
    let tnode = table.node_id();
    let cell = slots.cells.first();
    // Per side: max(table border, representative cell border) / 2.
    let mut side = |table_id, cell_id| {
        let tb = resolve(table_id, tnode, table).unwrap_or(Subpixel::ZERO);
        let cb = cell.map_or(Subpixel::ZERO, |c| {
            resolve(cell_id, c.styler.node_id(), c.styler.as_ref()).unwrap_or(Subpixel::ZERO)
        });
        tb.max(cb) / Subpixel::raw(2)
    };
    (
        side(css_prop!(BorderLeftWidth), css_prop!(BorderLeftWidth)),
        side(css_prop!(BorderTopWidth), css_prop!(BorderTopWidth)),
        side(css_prop!(BorderRightWidth), css_prop!(BorderRightWidth)),
        side(css_prop!(BorderBottomWidth), css_prop!(BorderBottomWidth)),
    )
}

// ===========================================================================
// Preferred (content) cell sizes — independent of the resolved column/row.
// ===========================================================================

/// A cell's preferred border-box width: its explicit `width` (border-box, since
/// the box model defaults to `border-box` here), else its max-content width plus
/// padding and border. Reads no height inputs, keeping the width axis acyclic.
fn cell_preferred_width(
    node: NodeId,
    cell: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Subpixel {
    let base = if cell.get_css_property(&PropertyId::Width).is_some() {
        resolve(css_val!(Width), node, cell).unwrap_or(Subpixel::ZERO)
    } else {
        let content = resolve(max_content_width!(), node, cell).unwrap_or(Subpixel::ZERO);
        let pl = resolve(css_prop!(PaddingLeft), node, cell).unwrap_or(Subpixel::ZERO);
        let pr = resolve(css_prop!(PaddingRight), node, cell).unwrap_or(Subpixel::ZERO);
        let bl = resolve(css_prop!(BorderLeftWidth), node, cell).unwrap_or(Subpixel::ZERO);
        let br = resolve(css_prop!(BorderRightWidth), node, cell).unwrap_or(Subpixel::ZERO);
        content + pl + pr + bl + br
    };
    // `min-width` is a floor on the cell's preferred (column) width. Treated as
    // border-box here, consistent with how explicit `width` is handled above.
    if cell.get_css_property(&PropertyId::MinWidth).is_some() {
        let min_w = resolve(css_prop!(MinWidth), node, cell).unwrap_or(Subpixel::ZERO);
        return base.max(min_w);
    }
    base
}

/// A cell's preferred border-box height: explicit `height` (border-box), else
/// the height of its block content (laid out at the cell's resolved width) plus
/// padding and border.
fn cell_preferred_height(
    node: NodeId,
    cell: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Subpixel {
    if cell.get_css_property(&PropertyId::Height).is_some() {
        return resolve(css_val!(Height), node, cell).unwrap_or(Subpixel::ZERO);
    }
    // Auto height: lay the cell out as a block container and take that height.
    resolve(super::block::block_size(cell, Axis::Vertical), node, cell).unwrap_or(Subpixel::ZERO)
}

// ===========================================================================
// Grid model — slot assignment + resolved column widths / row heights.
// ===========================================================================

/// One cell placed in the table grid.
struct GridCell {
    styler: Styler,
    /// Zero-based row of the cell's top-left slot.
    row: usize,
    /// Zero-based column of the cell's top-left slot.
    col: usize,
    colspan: usize,
    rowspan: usize,
}

/// The table's structural grid: every cell's slot (row, col, span) plus the
/// dimensions and border-spacing. Carries no resolved track sizes, so building
/// it reads only display types and span attributes — no width/height inputs —
/// keeping the width and height axes from cycling through each other.
struct Slots {
    cells: Vec<GridCell>,
    /// Row stylers in visual order (index = grid row). Kept so row heights can
    /// honor a row's own explicit `height` — including empty spacer rows that
    /// have no cells to derive a height from.
    rows: Vec<Styler>,
    cell_at: HashMap<NodeId, usize>,
    row_index: HashMap<NodeId, usize>,
    n_cols: usize,
    n_rows: usize,
    hs: Subpixel,
    vs: Subpixel,
    /// `border-collapse: collapse` — spacing dropped, borders merged.
    collapse: bool,
}

/// Whether grid slot `(row, col)` is already occupied by an earlier (spanning)
/// cell.
fn slot_occupied(occ: &[Vec<bool>], row: usize, col: usize) -> bool {
    occ.get(row)
        .and_then(|cols| cols.get(col))
        .copied()
        .unwrap_or(false)
}

/// Mark grid slot `(row, col)` occupied, growing the row's column vector as
/// needed.
fn mark_slot(occ: &mut [Vec<bool>], row: usize, col: usize) {
    if let Some(cols) = occ.get_mut(row) {
        if col >= cols.len() {
            cols.resize(col + 1, false);
        }
        cols[col] = true;
    }
}

/// Assign every cell a grid slot honoring `colspan`/`rowspan`. Records a child
/// dependency on the table, each row-group, and each row, so any structural
/// mutation (adding/removing a group, row, or cell) invalidates the memoized
/// grid and the batches built on it.
fn build_slots(table: &dyn StylerAccess) -> Slots {
    let collapse = border_collapse(table);
    // Collapsed borders drop border-spacing entirely; the gap between cells is
    // the shared (merged) border, modeled via the half-border insets.
    let (hs, vs) = if collapse {
        (Subpixel::ZERO, Subpixel::ZERO)
    } else {
        table_spacing(table)
    };
    record_children_read(table.node_id());

    // Rows in visual order, descending through row groups.
    let mut rows: Vec<Styler> = Vec::new();
    for child in children_in_order(table) {
        if is_row(child.as_ref()) {
            rows.push(child);
        } else if is_row_group(child.as_ref()) {
            record_children_read(child.node_id());
            for grandchild in children_in_order(child.as_ref()) {
                if is_row(grandchild.as_ref()) {
                    rows.push(grandchild);
                }
            }
        }
    }
    let n_rows = rows.len();

    let mut occ: Vec<Vec<bool>> = vec![Vec::new(); n_rows];
    let mut cells: Vec<GridCell> = Vec::new();
    let mut cell_at: HashMap<NodeId, usize> = HashMap::new();
    let mut row_index: HashMap<NodeId, usize> = HashMap::new();

    for (row_i, row) in rows.iter().enumerate() {
        row_index.insert(row.node_id(), row_i);
        record_children_read(row.node_id());
        let mut col_i = 0usize;
        for cell in children_in_order(row.as_ref()) {
            if !is_cell(cell.as_ref()) {
                continue;
            }
            // Skip columns already taken by a row-spanning cell from above.
            while slot_occupied(&occ, row_i, col_i) {
                col_i += 1;
            }
            let colspan = parse_span(cell.as_ref(), "colspan");
            let mut rowspan = parse_span(cell.as_ref(), "rowspan");
            // Clamp a row span that would extend past the last row.
            if row_i + rowspan > n_rows {
                rowspan = n_rows - row_i;
            }
            for dr in 0..rowspan {
                for dc in 0..colspan {
                    mark_slot(&mut occ, row_i + dr, col_i + dc);
                }
            }
            cell_at.insert(cell.node_id(), cells.len());
            cells.push(GridCell {
                row: row_i,
                col: col_i,
                colspan,
                rowspan,
                styler: cell,
            });
            col_i += colspan;
        }
    }

    let n_cols = cells
        .iter()
        .map(|cell| cell.col + cell.colspan)
        .max()
        .unwrap_or(0);

    Slots {
        cells,
        rows,
        cell_at,
        row_index,
        n_cols,
        n_rows,
        hs,
        vs,
        collapse,
    }
}

/// Resolve the auto column widths for a slot grid. Reads only cell preferred
/// *widths* (max-content / explicit `width`), never heights.
fn column_widths(slots: &Slots, resolve: &mut ResolveFn<'_>) -> Vec<Subpixel> {
    let mut cols = vec![Subpixel::ZERO; slots.n_cols];
    // Non-spanning cells set their column's base width.
    for cell in &slots.cells {
        if cell.colspan == 1 {
            let width = cell_preferred_width(cell.styler.node_id(), cell.styler.as_ref(), resolve);
            cols[cell.col] = cols[cell.col].max(width);
        }
    }
    // Spanning cells widen their columns only if content doesn't already fit.
    // Process narrower spans first so they settle before wider ones build on them.
    let mut spanning: Vec<usize> = (0..slots.cells.len())
        .filter(|&idx| slots.cells[idx].colspan > 1)
        .collect();
    spanning.sort_by_key(|&idx| slots.cells[idx].colspan);
    for idx in spanning {
        let cell = &slots.cells[idx];
        let pref = cell_preferred_width(cell.styler.node_id(), cell.styler.as_ref(), resolve);
        let mut current = slots.hs * Subpixel::raw(cell.colspan as i32 - 1);
        for col in cell.col..cell.col + cell.colspan {
            current += cols[col];
        }
        if pref > current {
            distribute(pref - current, &mut cols[cell.col..cell.col + cell.colspan]);
        }
    }
    cols
}

/// Resolve the auto row heights for a slot grid. Reads cell preferred *heights*
/// (each cell laid out as a block at its resolved width).
fn row_heights(slots: &Slots, resolve: &mut ResolveFn<'_>) -> Vec<Subpixel> {
    let mut heights = vec![Subpixel::ZERO; slots.n_rows];
    for cell in &slots.cells {
        if cell.rowspan == 1 {
            let height =
                cell_preferred_height(cell.styler.node_id(), cell.styler.as_ref(), resolve);
            heights[cell.row] = heights[cell.row].max(height);
        }
    }
    let mut spanning: Vec<usize> = (0..slots.cells.len())
        .filter(|&idx| slots.cells[idx].rowspan > 1)
        .collect();
    spanning.sort_by_key(|&idx| slots.cells[idx].rowspan);
    for idx in spanning {
        let cell = &slots.cells[idx];
        let pref = cell_preferred_height(cell.styler.node_id(), cell.styler.as_ref(), resolve);
        let mut current = slots.vs * Subpixel::raw(cell.rowspan as i32 - 1);
        for row in cell.row..cell.row + cell.rowspan {
            current += heights[row];
        }
        if pref > current {
            distribute(
                pref - current,
                &mut heights[cell.row..cell.row + cell.rowspan],
            );
        }
    }
    // A row's own explicit `height` is a floor on its computed height (Chrome:
    // row height = max(tallest cell, explicit height)). Empty spacer rows, which
    // contribute no cells above, take their height entirely from this.
    for (row_i, row) in slots.rows.iter().enumerate() {
        if row.get_css_property(&PropertyId::Height).is_some() {
            let explicit =
                resolve(css_val!(Height), row.node_id(), row.as_ref()).unwrap_or(Subpixel::ZERO);
            heights[row_i] = heights[row_i].max(explicit);
        }
    }
    heights
}

/// Distribute `extra` across `tracks` as evenly as possible, preserving the sum
/// exactly (the remainder is spread one raw unit at a time over the leftmost
/// tracks). Used to grow columns/rows under an over-wide spanning cell.
fn distribute(extra: Subpixel, tracks: &mut [Subpixel]) {
    let count = tracks.len() as i64;
    if count == 0 {
        return;
    }
    let total = extra.to_raw();
    let base = total / count;
    let rem = total - base * count;
    for (pos, track) in tracks.iter_mut().enumerate() {
        let add = base + i64::from((pos as i64) < rem);
        *track += Subpixel::from_raw(add);
    }
}

/// Border-box width of a cell = the spanned columns' widths plus the
/// inter-column spacing absorbed between them.
fn cell_box_width(slots: &Slots, cols: &[Subpixel], node: NodeId) -> Subpixel {
    let Some(&idx) = slots.cell_at.get(&node) else {
        return Subpixel::ZERO;
    };
    let cell = &slots.cells[idx];
    let mut width = slots.hs * Subpixel::raw(cell.colspan as i32 - 1);
    for col in cell.col..cell.col + cell.colspan {
        width += cols.get(col).copied().unwrap_or(Subpixel::ZERO);
    }
    width
}

/// Border-box height of a cell = the spanned rows' heights plus the inter-row
/// spacing absorbed between them.
fn cell_box_height(slots: &Slots, rows: &[Subpixel], node: NodeId) -> Subpixel {
    let Some(&idx) = slots.cell_at.get(&node) else {
        return Subpixel::ZERO;
    };
    let cell = &slots.cells[idx];
    let mut height = slots.vs * Subpixel::raw(cell.rowspan as i32 - 1);
    for row in cell.row..cell.row + cell.rowspan {
        height += rows.get(row).copied().unwrap_or(Subpixel::ZERO);
    }
    height
}

/// X of a cell within its row = Σ widths of the columns before it, each followed
/// by one inter-column spacing.
fn cell_x(slots: &Slots, cols: &[Subpixel], node: NodeId) -> Subpixel {
    let Some(&idx) = slots.cell_at.get(&node) else {
        return Subpixel::ZERO;
    };
    let cell = &slots.cells[idx];
    let mut offset = Subpixel::ZERO;
    for col in 0..cell.col {
        offset += cols.get(col).copied().unwrap_or(Subpixel::ZERO) + slots.hs;
    }
    offset
}

/// Height of a row, looked up by node id in a resolved height vector.
fn row_height_of(slots: &Slots, heights: &[Subpixel], node: NodeId) -> Subpixel {
    slots
        .row_index
        .get(&node)
        .and_then(|&row| heights.get(row))
        .copied()
        .unwrap_or(Subpixel::ZERO)
}

// ===========================================================================
// Memoized batches (one grid rebuild per row / row-group, not per query).
// ===========================================================================

/// Cell border-box widths for every cell of a row. Keyed by the row (cells are
/// its direct children); each cell reads its own width in O(1).
static CELL_WIDTH_BATCH: Formula = Formula::Imperative(cell_width_batch);
/// Cell x-offsets within a row (see [`CELL_WIDTH_BATCH`]).
static CELL_X_BATCH: Formula = Formula::Imperative(cell_x_batch);
/// Cell border-box heights for every cell of a row.
static CELL_HEIGHT_BATCH: Formula = Formula::Imperative(cell_height_batch);
/// Heights of every row in a row-group (rows are its direct children).
static ROW_HEIGHT_BATCH: Formula = Formula::Imperative(row_height_batch);

/// Batch over a row's cells, emitting one value per cell. `styler` is some cell
/// of the row (the batch container is the row = `styler`'s parent).
fn for_row_cells(
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
    mut value: impl FnMut(&Slots, &[Subpixel], NodeId) -> Subpixel,
    columns: bool,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let row = styler.related(SingleRelationship::Parent);
    let table = table_of(styler)?;
    let slots = build_slots(table.as_ref());
    let tracks = if columns {
        column_widths(&slots, resolve)
    } else {
        row_heights(&slots, resolve)
    };
    let mut out = Vec::new();
    for cell in children_in_order(row.as_ref()) {
        if is_cell(cell.as_ref()) {
            out.push((cell.node_id(), value(&slots, &tracks, cell.node_id())));
        }
    }
    Some(out)
}

fn cell_width_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    for_row_cells(styler, resolve, cell_box_width, true)
}

fn cell_x_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    for_row_cells(styler, resolve, cell_x, true)
}

fn cell_height_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    for_row_cells(styler, resolve, cell_box_height, false)
}

/// Batch over a row-group's rows, emitting each row's height. `styler` is some
/// row of the group (the batch container is the group = `styler`'s parent).
fn row_height_batch(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Vec<(NodeId, Subpixel)>> {
    let parent = styler.related(SingleRelationship::Parent);
    let table = table_of(styler)?;
    let slots = build_slots(table.as_ref());
    let heights = row_heights(&slots, resolve);
    let mut out = Vec::new();
    for row in children_in_order(parent.as_ref()) {
        if is_row(row.as_ref()) {
            out.push((
                row.node_id(),
                row_height_of(&slots, &heights, row.node_id()),
            ));
        }
    }
    Some(out)
}

/// A row's resolved height, read from its memoized row-group batch.
fn read_row_height(row: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    resolve(&ROW_HEIGHT_BATCH, row.node_id(), row).unwrap_or(Subpixel::ZERO)
}

// ===========================================================================
// Size queries
// ===========================================================================

/// Size formula for a table-internal box (table / row-group / row / cell).
pub fn table_size(display: &DisplayType, axis: Axis) -> &'static Formula {
    match (display, axis) {
        (DisplayType::Table, Axis::Horizontal) => compute!(table_box_width),
        (DisplayType::Table, Axis::Vertical) => compute!(table_box_height),
        (DisplayType::TableRowGroup, Axis::Horizontal) => compute!(row_span_width),
        (DisplayType::TableRowGroup, Axis::Vertical) => compute!(row_group_height),
        (DisplayType::TableRow, Axis::Horizontal) => compute!(row_span_width),
        (DisplayType::TableRow, Axis::Vertical) => &ROW_HEIGHT_BATCH,
        (DisplayType::TableCell, Axis::Horizontal) => &CELL_WIDTH_BATCH,
        (DisplayType::TableCell, Axis::Vertical) => &CELL_HEIGHT_BATCH,
        // Other display types never reach here.
        _ => constant!(Subpixel::ZERO),
    }
}

/// Table border-box width = `(cols+1)` horizontal spacings + Σ column widths +
/// the table's own horizontal padding and border.
fn table_box_width(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let slots = build_slots(styler);
    let cols = column_widths(&slots, resolve);
    // Collapsed model: cells tile flush; the table border-box is Σ columns plus
    // the half-borders that sit outside the grid (no separate padding/border —
    // the table border is the collapsed one, and padding is ignored).
    if slots.collapse {
        let (hl, _, hr, _) = collapse_offsets(&slots, styler, resolve);
        let sum: Subpixel = cols.iter().fold(Subpixel::ZERO, |a, c| a + *c);
        return Some(sum + hl + hr);
    }
    let mut width = slots.hs; // leading outer spacing
    for col in &cols {
        width += *col + slots.hs;
    }
    let pl = resolve(css_prop!(PaddingLeft), node, styler).unwrap_or(Subpixel::ZERO);
    let pr = resolve(css_prop!(PaddingRight), node, styler).unwrap_or(Subpixel::ZERO);
    let bl = resolve(css_prop!(BorderLeftWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let br = resolve(css_prop!(BorderRightWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(width + pl + pr + bl + br)
}

/// Table border-box height = `(rows+1)` vertical spacings + Σ row heights + the
/// table's own vertical padding and border.
fn table_box_height(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let slots = build_slots(styler);
    let heights = row_heights(&slots, resolve);
    if slots.collapse {
        let (_, ht, _, hb) = collapse_offsets(&slots, styler, resolve);
        let sum: Subpixel = heights.iter().fold(Subpixel::ZERO, |a, h| a + *h);
        return Some(sum + ht + hb);
    }
    let mut height = slots.vs; // leading outer spacing
    for row in &heights {
        height += *row + slots.vs;
    }
    let pt = resolve(css_prop!(PaddingTop), node, styler).unwrap_or(Subpixel::ZERO);
    let pb = resolve(css_prop!(PaddingBottom), node, styler).unwrap_or(Subpixel::ZERO);
    let bt = resolve(css_prop!(BorderTopWidth), node, styler).unwrap_or(Subpixel::ZERO);
    let bb = resolve(css_prop!(BorderBottomWidth), node, styler).unwrap_or(Subpixel::ZERO);
    Some(height + pt + pb + bt + bb)
}

/// Width of a row group or row box: Σ column widths plus the inter-column
/// spacing between them (the box spans from the first cell's left to the last
/// cell's right, excluding the outer spacing which insets the box).
fn row_span_width(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let table = table_of(styler)?;
    let slots = build_slots(table.as_ref());
    let cols = column_widths(&slots, resolve);
    let mut width = Subpixel::ZERO;
    for (col_i, col) in cols.iter().enumerate() {
        if col_i > 0 {
            width += slots.hs;
        }
        width += *col;
    }
    Some(width)
}

/// Height of a row group box: Σ its row heights plus the spacing between them.
fn row_group_height(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    // `slots.vs` is 0 under collapse (and the author/UA border-spacing otherwise).
    let vs = table_of(styler).map_or(Subpixel::ZERO, |table| build_slots(table.as_ref()).vs);
    let mut height = Subpixel::ZERO;
    let mut first = true;
    for row in children_in_order(styler) {
        if is_row(row.as_ref()) {
            if !first {
                height += vs;
            }
            height += read_row_height(row.as_ref(), resolve);
            first = false;
        }
    }
    Some(height)
}

// ===========================================================================
// Offset queries (local offset of a child within its table-internal parent)
// ===========================================================================

/// Local offset of a table-internal child within its parent, by parent role.
///
/// The separated-borders spacing model: the table's direct children (row groups
/// or rows) are inset from the table edge by one border-spacing; rows stack
/// within a group separated by spacing; cells flow across a row separated by
/// spacing.
pub fn table_offset(parent_display: &DisplayType, axis: Axis) -> &'static Formula {
    match (parent_display, axis) {
        // Cells flow horizontally within a row (spacing between columns).
        (DisplayType::TableRow, Axis::Horizontal) => &CELL_X_BATCH,
        (DisplayType::TableRow, Axis::Vertical) => constant!(Subpixel::ZERO),
        // Rows are flush within their group horizontally, stacked vertically.
        (DisplayType::TableRowGroup, Axis::Horizontal) => constant!(Subpixel::ZERO),
        (DisplayType::TableRowGroup, Axis::Vertical) => compute!(row_in_group_y),
        // Table's children (groups / direct rows) are inset by the outer spacing.
        (DisplayType::Table, Axis::Horizontal) => compute!(table_child_x),
        (DisplayType::Table, Axis::Vertical) => compute!(table_child_y),
        // Cell contents lay out as a block; handled by block offset elsewhere.
        _ => constant!(Subpixel::ZERO),
    }
}

/// Local offset of a cell's content (its block children). Horizontally it is
/// ordinary block flow; vertically the content is centered within the cell, the
/// observed default vertical alignment for table cells (shift = half the slack
/// between the cell/row height and the content's natural height).
pub fn cell_content_offset(styler: &dyn StylerAccess, axis: Axis) -> &'static Formula {
    match axis {
        Axis::Horizontal => compute!(cell_content_x),
        Axis::Vertical => compute!(cell_content_y),
    }
}

/// The leading border (`left` for H, `top` for V) of `content`'s cell, halved,
/// when the cell's table uses `border-collapse: collapse` — otherwise zero. In
/// the collapsed model only half of a cell's border lies inside its border box,
/// so content is inset by half the border (the normal offset path adds the full
/// border, which this subtracts back off).
fn collapsed_half_border(
    content: &dyn StylerAccess,
    axis: Axis,
    resolve: &mut ResolveFn<'_>,
) -> Subpixel {
    let cell = content.related(SingleRelationship::Parent);
    let Some(table) = table_of(cell.as_ref()) else {
        return Subpixel::ZERO;
    };
    if !border_collapse(table.as_ref()) {
        return Subpixel::ZERO;
    }
    let id = match axis {
        Axis::Horizontal => css_prop!(BorderLeftWidth),
        Axis::Vertical => css_prop!(BorderTopWidth),
    };
    resolve(id, cell.node_id(), cell.as_ref()).unwrap_or(Subpixel::ZERO) / Subpixel::raw(2)
}

/// Horizontal offset of a cell's content: ordinary block flow, less the
/// collapsed half-border inset (see [`collapsed_half_border`]).
fn cell_content_x(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let base = resolve(
        super::block::block_offset(styler, Axis::Horizontal),
        node,
        styler,
    )
    .unwrap_or(Subpixel::ZERO);
    Some(base - collapsed_half_border(styler, Axis::Horizontal, resolve))
}

/// Vertical offset of a cell child: block-flow position plus the cell's centering
/// shift (see [`cell_content_offset`]).
fn cell_content_y(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let block_y = resolve(
        super::block::block_offset(styler, Axis::Vertical),
        node,
        styler,
    )
    .unwrap_or(Subpixel::ZERO);
    let cell = styler.related(SingleRelationship::Parent);
    let half = collapsed_half_border(styler, Axis::Vertical, resolve);
    Some(block_y + cell_vertical_shift(cell.as_ref(), resolve) - half)
}

/// Half the slack between a cell's resolved height (its spanned row height) and
/// the natural height of its content — the distance content is pushed down to
/// center it. Never negative.
fn cell_vertical_shift(cell: &dyn StylerAccess, resolve: &mut ResolveFn<'_>) -> Subpixel {
    let cell_height = resolve(&CELL_HEIGHT_BATCH, cell.node_id(), cell).unwrap_or(Subpixel::ZERO);
    let mut natural = resolve(
        super::block::block_size(cell, Axis::Vertical),
        cell.node_id(),
        cell,
    )
    .unwrap_or(Subpixel::ZERO);
    // Under collapse the cell's natural box only includes half its top/bottom
    // borders, so the content has more room to center within (block_size counts
    // the full borders).
    if table_of(cell).is_some_and(|t| border_collapse(t.as_ref())) {
        let bt = resolve(css_prop!(BorderTopWidth), cell.node_id(), cell).unwrap_or(Subpixel::ZERO);
        let bb =
            resolve(css_prop!(BorderBottomWidth), cell.node_id(), cell).unwrap_or(Subpixel::ZERO);
        natural -= (bt + bb) / Subpixel::raw(2);
    }
    let slack = cell_height - natural;
    if slack > Subpixel::ZERO {
        slack / Subpixel::raw(2)
    } else {
        Subpixel::ZERO
    }
}

/// A row's y within its row group = Σ (preceding rows' heights + spacing).
fn row_in_group_y(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let vs = table_of(styler).map_or(Subpixel::ZERO, |table| build_slots(table.as_ref()).vs);
    let mut offset = Subpixel::ZERO;
    for prev in styler.related_iter(MultiRelationship::PrevSiblings) {
        if is_row(prev.as_ref()) {
            offset += read_row_height(prev.as_ref(), resolve) + vs;
        }
    }
    Some(offset)
}

/// Horizontal inset of a table's direct child (group or row): one outer spacing.
fn table_child_x(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let Some(table) = table_of(styler) else {
        return Some(Subpixel::ZERO);
    };
    let slots = build_slots(table.as_ref());
    if slots.collapse {
        // Inset by the half outer-left border (the grid tiles flush after it).
        return Some(collapse_offsets(&slots, table.as_ref(), resolve).0);
    }
    Some(slots.hs)
}

/// Vertical offset of a table's direct child (group or direct row): the leading
/// outer spacing plus the full extent (rows + spacing) of everything before it.
fn table_child_y(
    _node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut ResolveFn<'_>,
) -> Option<Subpixel> {
    let table = table_of(styler);
    // Leading inset: the half outer-top border when collapsing, else the outer
    // vertical spacing.
    let (vs, lead) = match &table {
        Some(t) => {
            let slots = build_slots(t.as_ref());
            if slots.collapse {
                let ht = collapse_offsets(&slots, t.as_ref(), resolve).1;
                (Subpixel::ZERO, ht)
            } else {
                (slots.vs, slots.vs)
            }
        }
        None => (Subpixel::ZERO, Subpixel::ZERO),
    };
    let mut offset = lead; // leading outer inset
    for prev in styler.related_iter(MultiRelationship::PrevSiblings) {
        if is_row(prev.as_ref()) {
            offset += read_row_height(prev.as_ref(), resolve) + vs;
        } else if is_row_group(prev.as_ref()) {
            for row in children_in_order(prev.as_ref()) {
                if is_row(row.as_ref()) {
                    offset += read_row_height(row.as_ref(), resolve) + vs;
                }
            }
        }
    }
    Some(offset)
}
