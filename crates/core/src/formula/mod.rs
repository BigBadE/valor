//! Formula computation graphs for layout values.
//!
//! This module provides:
//! - `Formula`: Computation graph for a single layout value
//! - `FormulaList`: Multi-value sources from related nodes
//! - `ResolveContext`: Memoized formula evaluation
//! - Construction macros: `constant!`, `css_val!`, `css_prop!`, `related!`,
//!   `aggregate!`, `add!`, `sub!`, `mul!`, `div!`, etc.
//!
//! Key design:
//! - Formulas are pure arithmetic over values from self/parent/children
//! - `StylerAccess` trait provides CSS property access and tree navigation
//! - Formulas are non-generic — they use `&dyn StylerAccess` for dispatch
//! - No separate dependency tracking — the formula tree is the dependency graph
//! - **Construct formulas using the macros only** — never build `Formula`
//!   variants directly in query code.

#[macro_use]
mod macros;
mod resolver;

pub use resolver::{
    FloatSide, ResolveContext, StylerAccess, StylerFactory, css_sentinel, record_children_read,
    record_css_read, record_scroll_read, record_viewport_height_read, record_viewport_width_read,
};

use lightningcss::properties::PropertyId;
use std::ptr::from_ref;

use crate::{MultiRelationship, NodeId, SingleRelationship, Subpixel};

// ============================================================================
// Inline measurement parameters
// ============================================================================

/// Which axis to measure inline content along.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasureAxis {
    /// Measure width (horizontal extent).
    Width,
    /// Measure height (vertical extent).
    Height,
}

/// How to measure inline content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasureMode {
    /// Wrap to containing block width (default for inline layout).
    FitAvailable,
    /// Minimum content size: the narrowest the content can be without
    /// overflow (e.g., longest word for text).
    MinContent,
    /// Maximum content size: the widest the content would be with no
    /// line breaks (single line for text).
    MaxContent,
    /// Measure the baseline offset (distance from top of content to
    /// first baseline).
    Baseline,
    /// The inline-box (glyph) height: `ascent + descent`, excluding CSS
    /// `line-height` leading. This is the text run's own box height (what Chrome
    /// reports for a text fragment), versus `FitAvailable`'s height which is the
    /// *line box* (= `line-height`). Used for a text node's own rect.
    InlineBoxHeight,
    /// Half-leading: `(line_box_height − glyph_height) / 2`, clamped ≥ 0. The
    /// vertical offset of the glyph box within its (taller) line box, so text is
    /// centered when `line-height` exceeds the font's glyph height.
    HalfLeading,
    /// Descent below the baseline in pixels. Paired with `Baseline` (which gives
    /// the ascent) to build a baseline-aligned line box: line-box height =
    /// `max(ascent) + max(descent)` over the inline-level items on the line.
    Descent,
}

// ============================================================================
// Text measurement result
// ============================================================================

/// Result of measuring inline text content.
///
/// Returned by `StylerAccess::measure_text` so that the resolver can
/// extract width, height, or baseline as needed by the `MeasureMode`.
#[derive(Debug, Clone, Copy)]
pub struct TextMeasurement {
    /// Width of the measured text in pixels.
    pub width: f32,
    /// Total height of the measured text in pixels (all wrapped lines).
    pub height: f32,
    /// Ascent above the baseline in pixels (positive upward).
    pub ascent: f32,
    /// Descent below the baseline in pixels (positive downward).
    pub descent: f32,
    /// Height of a single line box in pixels (the used `line-height`). Equals
    /// `height` for single-line text; for N wrapped lines `height ≈ N *
    /// line_height`. Lets the resolver recover the glyph-box span of a multi-line
    /// run: `height - line_height + (ascent + descent)`.
    pub line_height: f32,
    /// x-height in pixels (height of the lowercase "x"), for `vertical-align:
    /// middle`.
    pub x_height: f32,
}

// ============================================================================
// Operations
// ============================================================================

/// Arithmetic operations for formulas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Add,
    Sub,
    Mul,
    Div,
    Max,
    Min,
}

/// Apply a binary [`Operation`] to two resolved values.
///
/// The single source of truth for `BinOp` arithmetic semantics, shared by the
/// resolver's runtime evaluation and the compile-time constant folder
/// ([`Formula::const_value`]) so the two can never diverge. `Div` by zero yields
/// zero (matching CSS division-by-zero fallbacks elsewhere in layout).
#[inline]
pub fn apply_operation(oper: Operation, lhs: Subpixel, rhs: Subpixel) -> Subpixel {
    match oper {
        Operation::Add => lhs + rhs,
        Operation::Sub => lhs - rhs,
        Operation::Mul => lhs * rhs,
        Operation::Div => {
            if rhs == Subpixel::ZERO {
                Subpixel::ZERO
            } else {
                lhs / rhs
            }
        }
        Operation::Max => {
            if lhs > rhs {
                lhs
            } else {
                rhs
            }
        }
        Operation::Min => {
            if lhs < rhs {
                lhs
            } else {
                rhs
            }
        }
    }
}

// ============================================================================
// Query function type
// ============================================================================

/// Query function type - takes a styler trait object and returns a formula.
/// Returns None if the query lacks confidence (missing CSS properties).
pub type QueryFn = fn(&dyn StylerAccess) -> Option<&'static Formula>;

/// Batch-returning imperative resolver function.
///
/// Unlike declarative formulas, imperative functions can perform arbitrary
/// computation including iteration and conditionals on computed values.
/// They return results for multiple nodes at once; the resolver batch-inserts
/// all results into the cache so subsequent sibling lookups are O(1).
///
/// The `resolve` callback allows reading any other formula value through
/// the same cache context.
pub type ImperativeFn = fn(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Vec<(NodeId, Subpixel)>>;

/// Per-node imperative resolver: computes a *single* value for one node by
/// running arbitrary Rust, reading inputs through the `resolve` callback. Unlike
/// [`ImperativeFn`] (a container batch), this caches as one ordinary entry, so
/// its reads are captured as that entry's forward deps and incrementality is
/// preserved at the node level. Used to "fuse" a node's box (size/offset) into
/// a few entries instead of a deep tree of `BinOp`/`CssValue`/`Related` nodes.
pub type ComputeFn = fn(
    node: NodeId,
    styler: &dyn StylerAccess,
    resolve: &mut dyn FnMut(&'static Formula, NodeId, &dyn StylerAccess) -> Option<Subpixel>,
) -> Option<Subpixel>;

// ============================================================================
// Formula List
// ============================================================================

/// A source of multiple values from related nodes.
///
/// Construct via the `aggregate!` macro rather than building directly.
pub enum FormulaList {
    /// Run a query on each node in a multi-relationship.
    Related(MultiRelationship, QueryFn),
}

/// Aggregation operations that reduce a list to a single value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregation {
    Sum,
    Max,
    Min,
    Average,
    /// Count of nodes that return `Some` from the query function.
    Count,
}

// ============================================================================
// Formula - Computation graph
// ============================================================================

/// A formula describing how to compute a layout value.
///
/// Uses `dyn StylerAccess` for CSS property access and tree navigation,
/// so formulas can live in `static` variables without generic parameters.
///
/// **Construct via macros only**: `constant!`, `css_val!`, `css_prop!`,
/// `related!`, `related_val!`, `aggregate!`, `add!`, `sub!`, `mul!`, `div!`,
/// `viewport_width!`, `viewport_height!`, `line_aggregate!`, `line_item_aggregate!`.
pub enum Formula {
    /// A constant value.
    Constant(Subpixel),

    /// Read a CSS property value (needs unit conversion).
    CssValue(PropertyId<'static>),

    /// Read a CSS property value, returning a default if unset.
    CssValueOrDefault(PropertyId<'static>, Subpixel),

    /// Run a query on a related node to get a formula, then resolve it
    /// in that node's context.
    Related(SingleRelationship, QueryFn),

    /// Aggregate a list into a single value.
    Aggregate(Aggregation, &'static FormulaList),

    /// The viewport width in pixels.
    ViewportWidth,

    /// The viewport height in pixels.
    ViewportHeight,

    /// The animation/transition clock: elapsed document time in milliseconds,
    /// as a `Subpixel` (whole-ms granularity is ample for interpolation). Reads
    /// record a dependency on the clock input, so advancing the clock
    /// re-resolves the interpolated value. See `ResolveContext::advance_clock`.
    Clock,

    /// Binary operation: lhs op rhs.
    BinOp(Operation, &'static Self, &'static Self),

    /// Inline content measurement — parameterized by axis and mode.
    ///
    /// Replaces the old `InlineWidth` / `InlineHeight` variants with a
    /// unified measurement that also supports min-content, max-content,
    /// and baseline queries.
    ///
    /// - `FitAvailable` + `Width`:  wrap to containing block, return width
    /// - `FitAvailable` + `Height`: wrap to containing block, return height
    /// - `MinContent`   + `Width`:  narrowest width without overflow
    /// - `MaxContent`   + `Width`:  widest width (no line breaks)
    /// - `Baseline`     + `Height`: distance from top to first baseline
    /// Measure inline (text) content. The optional third operand is a layout-
    /// supplied *inset* formula (float intrusion) subtracted from the available
    /// wrap width for the wrapping modes (`FitAvailable`/`InlineBoxHeight`); it
    /// lets the layout layer make text wrap beside floats without core needing
    /// float geometry. `None` → no inset (the common case).
    InlineMeasure(MeasureAxis, MeasureMode, Option<&'static Formula>),

    /// Line-breaking aggregate over children.
    ///
    /// Groups children into lines by accumulating each child's main-axis
    /// size (from `item_main_size` query). When the accumulated size plus
    /// gap exceeds `available_main`, a new line starts. Then aggregates:
    /// - Within each line: combines item values using `within_line_agg`
    /// - Across lines: combines line values using `line_agg`
    ///
    /// Used for both inline IFC (line boxes) and flex-wrap (flex lines).
    LineAggregate(LineAggregateParams),

    /// Line-aware aggregate over siblings on the same line.
    ///
    /// Like `Aggregate`, but only considers siblings that share the same
    /// line as the current item. Line assignments are computed by walking
    /// the parent's children and breaking lines using `item_main_size`,
    /// `available_main`, and `gap` — identical to `LineAggregate`.
    ///
    /// The `relationship` field determines which siblings to include:
    /// - `PrevSiblings`: only same-line siblings before this item
    /// - `NextSiblings`: only same-line siblings after this item
    /// - `Children`: all items on the same line (used for totals like sum of grow)
    LineItemAggregate(LineItemAggregateParams),

    /// Aggregate over all lines before the current item's line.
    ///
    /// Computes line assignments (same as `LineAggregate`), finds which
    /// line the current item belongs to, then for each *previous* line:
    /// aggregates item values within the line using `within_line_agg`,
    /// then aggregates across those previous lines using `line_agg`.
    /// Also adds `line_gap * prev_line_count` to account for cross gaps.
    ///
    /// Used for cross-axis offsets in flex-wrap: the cross offset of an
    /// item equals the sum of all previous lines' max cross sizes plus
    /// the cross gaps between them.
    PrevLinesAggregate(PrevLinesAggregateParams),

    /// Imperative resolution with batch caching.
    ///
    /// Delegates to a Rust function that can perform arbitrary computation
    /// (iteration, conditionals on computed values, multi-step algorithms
    /// like CSS Flexbox §9.7 freeze-and-redistribute).
    ///
    /// The function returns results for multiple nodes at once. The resolver
    /// inserts all of them into the cache, so sibling lookups are O(1).
    Imperative(ImperativeFn),

    /// Per-node imperative: computes one value for the current node inline (see
    /// [`ComputeFn`]). Caches as a single entry whose forward deps are captured
    /// from the reads it makes — used to fuse a node's box computation.
    Compute(ComputeFn),
}

/// Parameters for `Formula::LineAggregate`.
#[derive(Clone, Copy)]
pub struct LineAggregateParams {
    /// How to combine line values across lines (e.g., Sum for total cross
    /// height, Max for max main width).
    pub line_agg: Aggregation,
    /// How to combine item values within each line (e.g., Sum for main
    /// sizes, Max for cross sizes).
    pub within_line_agg: Aggregation,
    /// Query to get each child's main-axis size for line-breaking decisions.
    pub item_main_size: QueryFn,
    /// Query to get the value to aggregate per item.
    pub item_value: QueryFn,
    /// Formula for available main-axis space (resolved on the parent).
    pub available_main: &'static Formula,
    /// Formula for gap between items on a line (resolved on the parent).
    pub gap: &'static Formula,
    /// Formula for gap between lines (resolved on the parent).
    pub line_gap: &'static Formula,
    /// Optional per-line floor (resolved on the parent): each line's aggregated
    /// value is `max(within_line_agg(items), floor)`. Models the inline
    /// formatting context *strut* — a phantom box with the block's font metrics
    /// present on every line box — so a text-less line (only inline-blocks) is
    /// still at least as tall as the block's line-height.
    pub per_line_floor: Option<&'static Formula>,
}

/// Parameters for `Formula::LineItemAggregate`.
#[derive(Clone, Copy)]
pub struct LineItemAggregateParams {
    /// How to aggregate the values.
    pub agg: Aggregation,
    /// Which relationship to filter to same-line items.
    pub relationship: MultiRelationship,
    /// Query to get each sibling's value.
    pub query: QueryFn,
    /// Query to get each child's main-axis size (for line-breaking).
    pub item_main_size: QueryFn,
    /// Formula for available main-axis space (resolved on parent).
    pub available_main: &'static Formula,
    /// Formula for gap between items on a line (resolved on parent).
    pub gap: &'static Formula,
}

/// Parameters for `Formula::PrevLinesAggregate`.
#[derive(Clone, Copy)]
pub struct PrevLinesAggregateParams {
    /// How to combine line values across previous lines (e.g., Sum).
    pub line_agg: Aggregation,
    /// How to combine item values within each previous line (e.g., Max).
    pub within_line_agg: Aggregation,
    /// Query to get each child's main-axis size (for line-breaking).
    pub item_main_size: QueryFn,
    /// Query to get the value to aggregate per item.
    pub item_value: QueryFn,
    /// Formula for available main-axis space (resolved on the parent).
    pub available_main: &'static Formula,
    /// Formula for gap between items on a line (resolved on the parent).
    pub gap: &'static Formula,
    /// Formula for gap between lines (resolved on the parent).
    pub line_gap: &'static Formula,
    /// Optional per-line floor (resolved on the parent): see
    /// [`LineAggregateParams::per_line_floor`].
    pub per_line_floor: Option<&'static Formula>,
}

/// Dependency information for a formula - describes what relationships affect it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormulaDependency {
    /// Depends on the node's own CSS properties.
    SelfCss,
    /// Depends on the parent node.
    Parent,
    /// Depends on children.
    Children,
    /// Depends on siblings (prev, next, or all).
    Siblings,
    /// Depends on viewport dimensions.
    Viewport,
    /// No external dependencies (constant).
    None,
}

/// Compact bitset of formula dependency types.
///
/// Used by `Formula::dependency_flags()` to efficiently represent the
/// union of all dependency types in a formula tree (including `BinOp`
/// operands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DependencyFlags(u8);

impl DependencyFlags {
    pub const SELF_CSS: Self = Self(1 << 0);
    pub const PARENT: Self = Self(1 << 1);
    pub const CHILDREN: Self = Self(1 << 2);
    pub const SIBLINGS: Self = Self(1 << 3);
    pub const VIEWPORT: Self = Self(1 << 4);

    /// All dependency types set.
    pub const ALL: Self = Self(0b0001_1111);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns true if any bit in `other` is also set in `self`.
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    pub fn insert(&mut self, other: DependencyFlags) {
        self.0 = self.0 | other.0;
    }
}

impl Formula {
    /// Fold this formula to a compile-time constant, if it is one.
    ///
    /// Returns `Some(value)` iff the entire tree is input-free — a `Constant`,
    /// or a `BinOp` over operands that themselves fold. Any node that reads a
    /// CSS property, the viewport, a related node, or runs opaque code yields
    /// `None`. A folded formula has no dependencies and never changes, so the
    /// resolver returns its value inline without materializing a cache entry.
    pub fn const_value(&self) -> Option<Subpixel> {
        match self {
            Self::Constant(value) => Some(*value),
            Self::BinOp(oper, lhs, rhs) => Some(apply_operation(
                *oper,
                lhs.const_value()?,
                rhs.const_value()?,
            )),
            _ => None,
        }
    }

    /// Collect all CSS property IDs that this formula reads.
    ///
    /// Walks the formula tree and collects all `CssValue` and `CssValueOrDefault`
    /// property IDs. Used to determine which cached values need re-evaluation
    /// when a CSS property changes.
    pub fn css_dependencies(&self, out: &mut Vec<PropertyId<'static>>) {
        match self {
            Formula::CssValue(prop_id) | Formula::CssValueOrDefault(prop_id, _) => {
                if !out.contains(prop_id) {
                    out.push(prop_id.clone());
                }
            }
            Formula::BinOp(_, lhs, rhs) => {
                lhs.css_dependencies(out);
                rhs.css_dependencies(out);
            }
            Formula::Related(_, _query_fn) => {
                // Query functions return formulas dynamically - we can't statically
                // determine their CSS dependencies without running them.
                // This is a limitation; for now we assume Related formulas might
                // depend on any property.
            }
            Formula::Aggregate(_, _list) => {
                // Similarly, aggregate query functions are dynamic.
            }
            Formula::LineAggregate(params) => {
                params.available_main.css_dependencies(out);
                params.gap.css_dependencies(out);
                params.line_gap.css_dependencies(out);
                if let Some(floor) = params.per_line_floor {
                    floor.css_dependencies(out);
                }
            }
            Formula::LineItemAggregate(params) => {
                params.available_main.css_dependencies(out);
                params.gap.css_dependencies(out);
            }
            Formula::PrevLinesAggregate(params) => {
                params.available_main.css_dependencies(out);
                params.gap.css_dependencies(out);
                params.line_gap.css_dependencies(out);
                if let Some(floor) = params.per_line_floor {
                    floor.css_dependencies(out);
                }
            }
            // These don't read CSS properties directly
            Formula::Constant(_)
            | Formula::ViewportWidth
            | Formula::ViewportHeight
            | Formula::Clock
            | Formula::InlineMeasure(_, _, _)
            | Formula::Imperative(_)
            | Formula::Compute(_) => {}
        }
    }

    /// Check if this formula reads a specific CSS property on the current node.
    ///
    /// Only returns `true` for formulas that directly read `prop_id` via
    /// `CssValue`/`CssValueOrDefault`, or `BinOp`s containing such reads.
    /// `Related(Parent/PrevSibling/...)` and `Aggregate` read from OTHER
    /// nodes, not the current node, so they return `false` — changes to
    /// those nodes are handled by propagation, not by per-node property
    /// refresh.
    ///
    /// `Related(Self_, ...)` returns `true` conservatively since the
    /// query function may return a formula that reads the current node.
    pub fn depends_on_css_property(&self, prop_id: &PropertyId<'static>) -> bool {
        match self {
            Formula::CssValue(p) | Formula::CssValueOrDefault(p, _) => p == prop_id,
            Formula::BinOp(_, lhs, rhs) => {
                lhs.depends_on_css_property(prop_id) || rhs.depends_on_css_property(prop_id)
            }
            Formula::LineAggregate(params) => {
                params.available_main.depends_on_css_property(prop_id)
                    || params.gap.depends_on_css_property(prop_id)
                    || params.line_gap.depends_on_css_property(prop_id)
            }
            Formula::LineItemAggregate(params) => {
                params.available_main.depends_on_css_property(prop_id)
                    || params.gap.depends_on_css_property(prop_id)
            }
            Formula::PrevLinesAggregate(params) => {
                params.available_main.depends_on_css_property(prop_id)
                    || params.gap.depends_on_css_property(prop_id)
                    || params.line_gap.depends_on_css_property(prop_id)
            }
            // Related(Self_) might read self CSS via query function.
            // Related(Parent/PrevSibling/BlockContainer) reads OTHER nodes.
            Formula::Related(rel, _) => {
                matches!(rel, SingleRelationship::Self_)
            }
            // Aggregate/Imperative/Compute read other nodes — handled by propagation.
            Formula::Aggregate(_, _) | Formula::Imperative(_) | Formula::Compute(_) => false,
            // InlineMeasure reads font properties (font-size, font-family,
            // font-weight, font-style) indirectly via measure_text().
            // Report dependency on these so text is re-measured when they change.
            Formula::InlineMeasure(_, _, _) => matches!(
                prop_id,
                PropertyId::FontSize
                    | PropertyId::FontFamily
                    | PropertyId::FontWeight
                    | PropertyId::FontStyle
                    | PropertyId::LineHeight
            ),
            Formula::Constant(_)
            | Formula::ViewportWidth
            | Formula::ViewportHeight
            | Formula::Clock => false,
        }
    }

    /// Collect pointers of all sub-formulas that read a CSS property.
    ///
    /// Walks the formula tree and collects `self` plus any sub-formulas
    /// where `depends_on_css_property` is true. These are the cache
    /// entries that become stale when the property changes.
    pub fn collect_stale_ptrs_for_css(
        &'static self,
        prop_id: &PropertyId<'static>,
        out: &mut Vec<usize>,
    ) {
        if !self.depends_on_css_property(prop_id) {
            return;
        }
        out.push(from_ref(self) as usize);
        if let Formula::BinOp(_, lhs, rhs) = self {
            lhs.collect_stale_ptrs_for_css(prop_id, out);
            rhs.collect_stale_ptrs_for_css(prop_id, out);
        }
    }

    /// Collect pointers of all sub-formulas that have a given dependency.
    ///
    /// Used during propagation: when a parent's value changes, collect
    /// child formulas with `PARENT` dependency so only those are
    /// refreshed.
    pub fn collect_stale_ptrs_for_dep(&'static self, dep: DependencyFlags, out: &mut Vec<usize>) {
        if !self.dependency_flags().intersects(dep) {
            return;
        }
        out.push(from_ref(self) as usize);
        if let Formula::BinOp(_, lhs, rhs) = self {
            lhs.collect_stale_ptrs_for_dep(dep, out);
            rhs.collect_stale_ptrs_for_dep(dep, out);
        }
    }

    /// Collect the dependency types for this formula into a flags set.
    ///
    /// Walks the formula tree recursively. For `BinOp`, collects the
    /// union of both operands' dependencies. Returns a compact bitset
    /// so callers can test individual dependency types.
    pub fn dependency_flags(&self) -> DependencyFlags {
        let mut flags = DependencyFlags::empty();
        self.collect_dependency_flags(&mut flags);
        flags
    }

    /// Recursive helper for `dependency_flags`.
    fn collect_dependency_flags(&self, flags: &mut DependencyFlags) {
        match self {
            // Clock is a time input: invalidation flows through the resolver's
            // CLOCK sentinel (recorded at resolve time), not the eager-push
            // DependencyFlags graph, so it contributes no flags here.
            Formula::Constant(_) | Formula::Clock => {}
            Formula::ViewportWidth | Formula::ViewportHeight => {
                flags.insert(DependencyFlags::VIEWPORT);
            }
            Formula::CssValue(_) | Formula::CssValueOrDefault(_, _) => {
                flags.insert(DependencyFlags::SELF_CSS);
            }
            Formula::Related(rel, _) => match rel {
                SingleRelationship::Parent | SingleRelationship::BlockContainer => {
                    flags.insert(DependencyFlags::PARENT);
                }
                SingleRelationship::Self_ => {
                    // Related(Self_, query_fn) calls a query function that may
                    // inspect parent display, siblings, etc. Conservatively
                    // include PARENT since local_offset_query and size_query
                    // check parent's display to determine layout mode.
                    flags.insert(DependencyFlags::SELF_CSS);
                    flags.insert(DependencyFlags::PARENT);
                }
                SingleRelationship::PrevSibling => {
                    flags.insert(DependencyFlags::SIBLINGS);
                }
            },
            Formula::Aggregate(_, list) => {
                let FormulaList::Related(rel, _) = list;
                match rel {
                    MultiRelationship::Children | MultiRelationship::OrderedChildren => {
                        flags.insert(DependencyFlags::CHILDREN);
                    }
                    MultiRelationship::PrevSiblings
                    | MultiRelationship::NextSiblings
                    | MultiRelationship::OrderedPrevSiblings
                    | MultiRelationship::Siblings => {
                        flags.insert(DependencyFlags::SIBLINGS);
                    }
                }
            }
            Formula::BinOp(_, lhs, rhs) => {
                lhs.collect_dependency_flags(flags);
                rhs.collect_dependency_flags(flags);
            }
            Formula::InlineMeasure(_, _, _) => {
                flags.insert(DependencyFlags::SELF_CSS);
                flags.insert(DependencyFlags::CHILDREN);
                // Font properties are inherited — parent changes affect measurement.
                flags.insert(DependencyFlags::PARENT);
            }
            Formula::LineAggregate(_) => {
                flags.insert(DependencyFlags::CHILDREN);
            }
            Formula::LineItemAggregate(params) => match params.relationship {
                MultiRelationship::Children | MultiRelationship::OrderedChildren => {
                    flags.insert(DependencyFlags::CHILDREN);
                    flags.insert(DependencyFlags::PARENT);
                }
                _ => {
                    flags.insert(DependencyFlags::SIBLINGS);
                    flags.insert(DependencyFlags::PARENT);
                }
            },
            Formula::PrevLinesAggregate(_) => {
                flags.insert(DependencyFlags::SIBLINGS);
                flags.insert(DependencyFlags::PARENT);
            }
            Formula::Imperative(_) | Formula::Compute(_) => {
                // Imperative/Compute functions can depend on anything.
                flags.insert(DependencyFlags::ALL);
            }
        }
    }
}
