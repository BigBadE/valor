//! Formula resolution with **demand-driven** memoization (salsa-style
//! red-green validation).
//!
//! The resolver evaluates formulas to concrete pixel values, caching results
//! keyed by `(NodeId, formula_ptr)`. Each entry records the *forward*
//! dependencies it read and the revision it last changed / was verified at. An
//! input change just bumps a global revision; nothing recomputes eagerly. On
//! the next read, an entry is reused if it was already verified this revision,
//! or revalidated by checking whether any dependency changed — recomputing only
//! what actually moved (equality cutoff). There is no dirty queue and no
//! reverse-dependency graph.

use crate::{
    Aggregation, Formula, FormulaList, LineAggregateParams, LineItemAggregateParams, MeasureAxis,
    MeasureMode, MultiRelationship, NodeId, Operation, PrevLinesAggregateParams, QueryFn,
    SingleRelationship, Subpixel, TextMeasurement, apply_operation,
};
use lightningcss::properties::{Property, PropertyId};
// Fast, non-cryptographic hashing for the hot `(NodeId, usize)`-keyed maps
// (cache, formulas, dep graph, dirty set). Profiling showed SipHash on these
// keys dominated layout time; `FxHashMap`/`FxHashSet` cut it dramatically.
use dashmap::DashMap;
use parking_lot::RwLock;
use rustc_hash::{FxBuildHasher, FxHashMap as HashMap, FxHashSet};
use std::collections::VecDeque;
use std::ptr::from_ref;
use std::sync::Arc;

/// A concurrent map specialized to fast integer-ish keys.
type CMap<K, V> = DashMap<K, V, FxBuildHasher>;

/// A cache entry identity: a node and the formula pointer resolved for it.
///
/// The `usize` is either a real `&'static Formula` pointer (a large heap/
/// static address) or a small **sentinel id** (`1..=SENTINEL_MAX`) standing
/// for "this node's value of CSS property P". Sentinels can never collide
/// with real pointers, so the same map holds both formula entries and
/// per-property dependency anchors.
type Key = (NodeId, usize);

/// Map a `PropertyId` to a small, stable sentinel id used as the second
/// component of a `Key`. Every CSS read recorded at the `StylerAccess`
/// boundary anchors a dependency edge on `(node, css_sentinel(prop))`, so a
/// change to that property invalidates exactly the formulas that read it —
/// including reads hidden inside query functions (display/position) and the
/// value resolver (em/rem/%). Untracked properties collapse to one bucket;
/// they are never read during layout, so that bucket has no dependents.
#[allow(clippy::too_many_lines, reason = "exhaustive property→id mapping")]
pub fn css_sentinel(prop_id: &PropertyId<'static>) -> usize {
    use PropertyId as P;
    match prop_id {
        P::Display => 1,
        P::Position => 2,
        P::FontSize => 3,
        P::FontFamily => 4,
        P::FontWeight => 5,
        P::FontStyle => 6,
        P::LineHeight => 7,
        P::Width => 8,
        P::Height => 9,
        P::MinWidth => 10,
        P::MinHeight => 11,
        P::MaxWidth => 12,
        P::MaxHeight => 13,
        P::MarginTop => 14,
        P::MarginRight => 15,
        P::MarginBottom => 16,
        P::MarginLeft => 17,
        P::PaddingTop => 18,
        P::PaddingRight => 19,
        P::PaddingBottom => 20,
        P::PaddingLeft => 21,
        P::BorderTopWidth => 22,
        P::BorderRightWidth => 23,
        P::BorderBottomWidth => 24,
        P::BorderLeftWidth => 25,
        P::BorderTopStyle => 26,
        P::BorderRightStyle => 27,
        P::BorderBottomStyle => 28,
        P::BorderLeftStyle => 29,
        P::FlexDirection(_) => 30,
        P::FlexWrap(_) => 31,
        P::FlexGrow(_) => 32,
        P::FlexShrink(_) => 33,
        P::FlexBasis(_) => 34,
        P::JustifyContent(_) => 35,
        P::AlignItems(_) => 36,
        P::AlignSelf(_) => 37,
        P::AlignContent(_) => 38,
        P::Order(_) => 39,
        P::Gap => 40,
        P::RowGap => 41,
        P::ColumnGap => 42,
        P::Top => 43,
        P::Right => 44,
        P::Bottom => 45,
        P::Left => 46,
        P::BoxSizing(_) => 47,
        P::Overflow => 48,
        P::OverflowX => 49,
        P::OverflowY => 50,
        _ => SENTINEL_BUCKET,
    }
}

/// Catch-all sentinel for properties not tracked individually.
const SENTINEL_BUCKET: usize = 51;
/// Sentinel anchoring a parent's line-breaking assignment (flex-wrap / inline
/// line layout). Formulas that read the line assignment depend on it; the
/// child sizes / gap / available width that determine it feed it. Lets line
/// layout participate in the dependency graph instead of a side-cache.
const LINE_SENTINEL: usize = 53;
/// Sentinel anchoring a node's **set of children**. Every formula that
/// iterates a node's children (or a node's siblings, via the parent's set) —
/// block height, flex container sizes, the flex batch, sibling offset sums —
/// records a read of `(node, CHILDREN_SENTINEL)`. Adding/removing a child
/// invalidates exactly that, hitting the child-set-dependent entries without
/// touching the parent's own size/offset (so no child-offset cascade).
pub const CHILDREN_SENTINEL: usize = 54;

/// Sentinel anchoring the viewport width. `Formula::ViewportWidth` records a
/// read of `(NodeId::ROOT, VIEWPORT_W_SENTINEL)` so a window resize that bumps
/// just this one anchor invalidates exactly the formulas that read the viewport
/// (root sizing, fixed-position offsets, `vw` units, containing-block fallback).
const VIEWPORT_W_SENTINEL: usize = 55;
/// Sentinel anchoring the viewport height (see [`VIEWPORT_W_SENTINEL`]).
const VIEWPORT_H_SENTINEL: usize = 56;
/// Sentinel anchoring the viewport's block-axis SCROLL offset. `position:
/// fixed`/`sticky` offsets read `StylerAccess::viewport_scroll()` and record a
/// dep on `(NodeId::ROOT, SCROLL_SENTINEL)` so a scroll bump invalidates exactly
/// those offsets (and nothing else).
const SCROLL_SENTINEL: usize = 57;
/// Sentinel anchoring the animation/transition **clock** (elapsed document time
/// in milliseconds). Time-varying computed values (transition/animation
/// interpolation via `Formula::Clock`) record a read of
/// `(NodeId::ROOT, CLOCK_SENTINEL)`, so advancing the clock — via
/// [`ResolveContext::advance_clock`] — invalidates exactly the interpolated
/// entries and nothing else. Mirrors `VIEWPORT_*`/`SCROLL` exactly.
///
/// INTEGRATION NOTE (for the layout-track merge): this is the ONLY new sentinel
/// added by the animation track. It is `58`, one past `SCROLL_SENTINEL` (57),
/// and `SENTINEL_MAX` was bumped from `SCROLL_SENTINEL` to `CLOCK_SENTINEL`.
const CLOCK_SENTINEL: usize = 58;

/// Highest sentinel id. Any second key component `<= SENTINEL_MAX` is a
/// sentinel (a per-property / structural dependency anchor); anything larger
/// is a real `&'static Formula` pointer.
const SENTINEL_MAX: usize = CLOCK_SENTINEL;

/// High bit OR-ed into an imperative formula pointer to form a **batch key**
/// `(container, imp_ptr | BATCH_BIT)`, kept distinct from the item-value key
/// `(node, imp_ptr)`. A node that is *both* a flex item and a flex container
/// (nested flex) caches its own main size at `(node, imp_ptr)` while its inner
/// batch lives at `(node, imp_ptr | BATCH_BIT)`; without the bit the two would
/// alias and a dirty meant for one would be handled as the other. Real
/// pointers are well below 2^48, so this bit never collides with one.
const BATCH_BIT: usize = 1 << 63;

/// A revision counter. The context holds a monotonically increasing "current"
/// revision; an input bumps it when it changes. Demand-driven validation
/// (salsa's red-green) compares an entry's `verified_at`/`changed_at` against it
/// to decide, on read, whether a memoized value can be reused or must recompute.
type Revision = u64;

/// A memoized cache entry: its value plus the bookkeeping that lets a later
/// read validate it without any eager push.
///
/// * `deps` — the *forward* dependencies: the keys this entry read while
///   computing. Replaces the old reverse `read_by` graph entirely; we walk
///   these on read to decide staleness.
/// * `changed_at` — the revision at which this entry's value last *changed*
///   (equality cutoff keeps it pinned when a recompute yields the same value).
/// * `verified_at` — the revision at which we last confirmed this entry is
///   up to date (value reused as-is). The `verified_at == current` fast path is
///   what makes unchanged subtrees O(1) to revalidate.
struct Entry {
    value: Option<Subpixel>,
    /// Forward dependencies: the keys this entry read while computing. Stored as
    /// `Arc<[Key]>` so a validation snapshot clones a refcount, not the slice —
    /// the green-check on a hot relayout reads these on every entry. Also makes
    /// the entry small (one fat pointer vs an inline `[Key; 8]` buffer) and lets
    /// identical dep-lists be interned in a later pass.
    deps: Arc<[Key]>,
    changed_at: Revision,
    verified_at: Revision,
}

/// A tiny per-node map from formula-pointer/sentinel key → `Entry`, stored as
/// structure-of-arrays. With ~15–22 entries/node, a linear scan of the
/// contiguous `keys` (no hashing, sequential cache lines, branch-predictable)
/// is competitive with — and on the get-heavy validation path often beats — a
/// hash map, which probes scattered buckets and hashes every lookup. Exposes the
/// subset of the `HashMap` API the `c_*` accessors use.
#[derive(Default)]
struct NodeMap {
    keys: Vec<usize>,
    vals: Vec<Entry>,
}

impl NodeMap {
    #[inline]
    fn pos(&self, key: usize) -> Option<usize> {
        self.keys.iter().position(|&k| k == key)
    }
    #[inline]
    fn get(&self, key: &usize) -> Option<&Entry> {
        self.pos(*key).map(|i| &self.vals[i])
    }
    #[inline]
    fn get_mut(&mut self, key: &usize) -> Option<&mut Entry> {
        self.pos(*key).map(|i| &mut self.vals[i])
    }
    #[inline]
    fn insert(&mut self, key: usize, entry: Entry) {
        match self.pos(key) {
            Some(i) => self.vals[i] = entry,
            None => {
                self.keys.push(key);
                self.vals.push(entry);
            }
        }
    }
    fn iter(&self) -> impl Iterator<Item = (&usize, &Entry)> {
        self.keys.iter().zip(self.vals.iter())
    }
    fn keys(&self) -> impl Iterator<Item = &usize> {
        self.keys.iter()
    }
    fn len(&self) -> usize {
        self.keys.len()
    }
    fn clear(&mut self) {
        self.keys.clear();
        self.vals.clear();
    }
}

/// An empty dependency list (cold/structural entries with no recorded reads).
fn no_deps() -> Arc<[Key]> {
    Arc::from(Vec::new())
}

/// True if the element's `white-space` suppresses line wrapping (`nowrap` or
/// `pre`). Such text is measured on a single line (no `max_width`). The read is
/// recorded as a dependency by the `StylerAccess` impl, so a change reflows.
fn white_space_no_wrap(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::text::WhiteSpace;
    matches!(
        styler.get_css_property(&PropertyId::WhiteSpace),
        Some(Property::WhiteSpace(WhiteSpace::NoWrap | WhiteSpace::Pre))
    )
}

/// Whether an element's width is content-sized (shrink-to-fit) rather than
/// derived from its containing block: floats, absolutely/fixed-positioned boxes,
/// and inline-level atomic boxes (inline-block / inline-flex / inline-table).
/// The containing-block walk stops at these to stay acyclic.
/// Whether `styler` is a block-level box for intrinsic inline-size aggregation:
/// it stacks vertically (breaking an inline run) rather than flowing inline.
/// Text nodes and replaced/intrinsic nodes are inline-level (return false); an
/// element is block-level when its outer display is not `inline` — including
/// `block`, `flex`, `grid`, `table`, and `list-item`. Missing display defaults
/// to inline (matches an unstyled anonymous/inline context).
fn child_is_block_level(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::display::{Display, DisplayOutside};
    if styler.is_intrinsic() {
        return false;
    }
    match styler.get_css_property(&PropertyId::Display) {
        Some(Property::Display(Display::Pair(pair))) => {
            !matches!(pair.outside, DisplayOutside::Inline)
        }
        // `display: list-item` and keyword forms not captured as a Pair, plus any
        // element with no explicit `display`, are treated as inline here so we
        // never wrongly break an inline text run.
        _ => false,
    }
}

/// A node's border-box size in `axis` when it has a DEFINITE (absolute-length)
/// explicit size there — otherwise `None`. Used for min/max-content: such a box
/// contributes exactly this to its ancestor's intrinsic size regardless of its
/// own (possibly empty/replaced) content. Content-box sizes are widened to the
/// border box by adding padding+border; `box-sizing: border-box` already
/// includes them so is returned unchanged.
fn definite_axis_border_box_size(
    styler: &dyn StylerAccess,
    axis: MeasureAxis,
) -> Option<Subpixel> {
    use lightningcss::properties::size::BoxSizing;
    use lightningcss::vendor_prefix::VendorPrefix;
    let size_prop = match axis {
        MeasureAxis::Width => PropertyId::Width,
        MeasureAxis::Height => PropertyId::Height,
    };
    let css = styler.get_css_property(&size_prop)?;
    if !property_is_absolute_length(&css) {
        return None;
    }
    let size = styler.get_property(&size_prop)?;
    let is_border_box = matches!(
        styler.get_css_property(&PropertyId::BoxSizing(VendorPrefix::None)),
        Some(Property::BoxSizing(BoxSizing::BorderBox, _))
    );
    if is_border_box {
        return Some(size);
    }
    let edges = match axis {
        MeasureAxis::Width => [
            PropertyId::PaddingLeft,
            PropertyId::PaddingRight,
            PropertyId::BorderLeftWidth,
            PropertyId::BorderRightWidth,
        ],
        MeasureAxis::Height => [
            PropertyId::PaddingTop,
            PropertyId::PaddingBottom,
            PropertyId::BorderTopWidth,
            PropertyId::BorderBottomWidth,
        ],
    };
    let extra = edges
        .iter()
        .filter_map(|prop| styler.get_property(prop))
        .fold(Subpixel::ZERO, |acc, edge| acc + edge);
    Some(size + extra)
}

fn is_content_sized_width(styler: &dyn StylerAccess) -> bool {
    use lightningcss::properties::display::{Display, DisplayInside, DisplayOutside};
    use lightningcss::properties::position::Position;
    if styler.float_side().is_some() {
        return true;
    }
    if let Some(Property::Position(Position::Absolute | Position::Fixed)) =
        styler.get_css_property(&PropertyId::Position)
    {
        return true;
    }
    matches!(
        styler.get_css_property(&PropertyId::Display),
        Some(Property::Display(Display::Pair(pair)))
            if matches!(pair.outside, DisplayOutside::Inline)
                && !matches!(pair.inside, DisplayInside::Flow)
    )
}

/// One in-progress force on the current thread: the entry being computed and
/// the set of entries it has read so far. Becomes the entry's `deps`.
struct ForceFrame {
    key: Key,
    reads: smallvec::SmallVec<[Key; 8]>,
}

thread_local! {
    /// Stack of in-progress forces on this thread (the recursion of `resolve`
    /// calls). The top frame is the "current reader"; CSS and sub-formula reads
    /// are buffered into it. Per-thread, so parallel forces are independent.
    static FORCE_STACK: std::cell::RefCell<Vec<ForceFrame>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Record that the current force reads `target` (buffered, not yet committed).
/// No-op when no force is in progress on this thread.
fn record_dep(target: Key) {
    FORCE_STACK.with(|fs| {
        if let Some(frame) = fs.borrow_mut().last_mut()
            && frame.key != target
        {
            frame.reads.push(target);
        }
    });
}

/// Push a new force frame for `key` onto this thread's stack.
fn push_force(key: Key) {
    FORCE_STACK.with(|fs| {
        fs.borrow_mut().push(ForceFrame {
            key,
            reads: smallvec::SmallVec::new(),
        });
    });
}

/// Pop the top force frame (with its buffered reads) for committing.
fn pop_force() -> Option<ForceFrame> {
    FORCE_STACK.with(|fs| fs.borrow_mut().pop())
}

/// Whether `key` is currently being forced on this thread (cycle guard).
fn force_in_progress(key: Key) -> bool {
    FORCE_STACK.with(|fs| fs.borrow().iter().any(|f| f.key == key))
}

thread_local! {
    /// Keys whose green-check (dependency revalidation) is in progress on this
    /// thread. The compute path is guarded by [`FORCE_STACK`], but the
    /// *validation* walk (`fetch`/`validate_batch` → `maybe_changed_at` → …) has
    /// its own recursion: a cyclic dependency graph — which the compute path
    /// tolerates by returning a stale value via [`force_in_progress`] yet still
    /// *records* as a cyclic edge — would otherwise recurse here until the stack
    /// overflows. Re-entering a key already on this stack means a cycle; the
    /// re-entrant call returns without recursing (the outer validation settles
    /// it), recovering with the cached value.
    static VALIDATING: std::cell::RefCell<Vec<Key>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether `key`'s green-check is already in progress on this thread.
fn validating(key: Key) -> bool {
    VALIDATING.with(|stack| stack.borrow().iter().any(|&entry| entry == key))
}

/// Push `key` onto the validation stack for the duration of its green-check.
fn push_validating(key: Key) {
    VALIDATING.with(|stack| stack.borrow_mut().push(key));
}

/// Pop the most recent validation key.
fn pop_validating() {
    VALIDATING.with(|stack| {
        stack.borrow_mut().pop();
    });
}

/// Record a CSS property read on `node`, attributing it to the current force.
/// Called from the `StylerAccess` implementation on every
/// `get_property`/`get_css_property`. No-op when not inside a force.
pub fn record_css_read(node: NodeId, prop_id: &PropertyId<'static>) {
    record_dep((node, css_sentinel(prop_id)));
}

/// Record a dependency on `node`'s child set.
///
/// Adding or removing a child of `node` then invalidates the current
/// computation. Aggregates record this automatically; query functions that
/// navigate children directly (e.g. table layout reading rows/cells two levels
/// down) must call it so a structural mutation re-runs them. No-op outside a
/// force.
pub fn record_children_read(node: NodeId) {
    record_dep((node, CHILDREN_SENTINEL));
}

/// Record that the current force depends on the viewport WIDTH. Called from the
/// styler when a value falls back to the viewport through a path that isn't the
/// `Formula::ViewportWidth` variant (e.g. a `%` resolved against an auto-width
/// containing block, which bottoms out at the viewport). Without this the
/// dependency graph would miss that read and a resize would not invalidate it.
pub fn record_viewport_width_read() {
    record_dep((NodeId::ROOT, VIEWPORT_W_SENTINEL));
}

/// Record that the current force depends on the viewport HEIGHT (see
/// [`record_viewport_width_read`]).
pub fn record_viewport_height_read() {
    record_dep((NodeId::ROOT, VIEWPORT_H_SENTINEL));
}

/// Record that the current force depends on the viewport SCROLL offset, so a
/// `LayoutState::set_scroll` invalidates it. Called by `position: fixed`/`sticky`
/// offset formulas alongside reading `StylerAccess::viewport_scroll`.
pub fn record_scroll_read() {
    record_dep((NodeId::ROOT, SCROLL_SENTINEL));
}

/// Record that the current force depends on the animation/transition CLOCK, so
/// advancing time (via [`ResolveContext::advance_clock`]) invalidates it. Called
/// by `Formula::Clock` and by any interpolating value formula that reads the
/// current document time.
pub fn record_clock_read() {
    record_dep((NodeId::ROOT, CLOCK_SENTINEL));
}

/// Which side an element floats to (`float: left | right`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatSide {
    Left,
    Right,
}

/// Trait for the interface the resolver needs from a styler.
///
/// This covers both the resolver's needs (property resolution, tree
/// navigation) and the query functions' needs (CSS property inspection,
/// intrinsic node detection).
pub trait StylerAccess: Send + Sync {
    /// Query a CSS property for the current node, converted to pixels.
    fn get_property(&self, prop_id: &PropertyId<'static>) -> Option<Subpixel>;

    /// Query the raw CSS property for the current node (for display-mode dispatch).
    fn get_css_property(&self, prop_id: &PropertyId<'static>) -> Option<Property<'static>>;

    /// Get a boxed styler for a related node.
    fn related(&self, rel: SingleRelationship) -> Box<dyn StylerAccess>;

    /// Get boxed stylers for all nodes in a multi-relationship.
    fn related_iter(&self, rel: MultiRelationship) -> Vec<Box<dyn StylerAccess>>;

    /// Visit each related node's styler without heap-allocating a
    /// `Vec<Box<dyn StylerAccess>>`. Hot resolver loops (aggregates) use this to
    /// avoid per-container allocation churn. The default delegates to
    /// `related_iter`; impls should override to build each styler on the stack.
    fn for_each_related(&self, rel: MultiRelationship, f: &mut dyn FnMut(&dyn StylerAccess)) {
        for styler in self.related_iter(rel) {
            f(styler.as_ref());
        }
    }

    /// Get the node ID this styler is scoped to.
    fn node_id(&self) -> NodeId;

    /// Get the viewport width in pixels.
    fn viewport_width(&self) -> u32;

    /// Get the viewport height in pixels.
    fn viewport_height(&self) -> u32;

    /// The viewport's block-axis (vertical) scroll offset in pixels — the amount
    /// the document has scrolled up. `position: fixed`/`sticky` offsets read it so
    /// they stay pinned/clamped as the page scrolls. Defaults to 0 (top of the
    /// document), so a static render is unaffected.
    fn viewport_scroll(&self) -> Subpixel {
        Subpixel::ZERO
    }

    /// Get a styler for the root element (the `<html>` element).
    fn root(&self) -> Box<dyn StylerAccess>;

    /// Whether this node is an intrinsic node (text node, replaced element).
    /// Intrinsic nodes don't own their display type — they inherit layout
    /// behavior from their parent.
    fn is_intrinsic(&self) -> bool;

    /// Whether the node has *no* explicitly-set property in `prop_id`'s group,
    /// so a `CssValueOrDefault(prop_id, default)` read is known to be `default`
    /// without resolving. Lets the resolver skip materializing default box-model
    /// entries for "boring" nodes. Default `false` (always resolve).
    fn css_group_absent(&self, _prop_id: &PropertyId<'static>) -> bool {
        false
    }

    /// Get the text content of this node, if it is a text node.
    fn text_content(&self) -> Option<String>;

    /// Whether this node is the last *element* child of its parent (no following
    /// element sibling). Used by bottom margin-collapse. The default scans
    /// following siblings (O(n)); DOM-backed stylers override it with an O(1)
    /// check, since per-child callers otherwise make a container O(n²).
    fn is_last_element_child(&self) -> bool {
        !self
            .related_iter(MultiRelationship::NextSiblings)
            .iter()
            .any(|sibling| sibling.get_css_property(&PropertyId::Display).is_some())
    }

    /// Read a raw HTML attribute on this node (e.g. `colspan`, `rowspan`), if
    /// present. Table layout uses this for span attributes, which are HTML
    /// attributes rather than CSS properties. The default returns `None`, for
    /// stylers not backed by a DOM node (e.g. test mocks).
    fn get_attribute(&self, _name: &str) -> Option<Box<str>> {
        None
    }

    /// The element's lowercase tag name (e.g. `"br"`, `"hr"`), or `None` for text
    /// nodes and stylers not backed by a DOM element. Used by layout for the few
    /// elements whose behavior isn't expressible in the CSS cascade (a forced
    /// line break, etc.). The default returns `None`.
    fn tag_name(&self) -> Option<Box<str>> {
        None
    }

    /// Whether this element is a *replaced* element (`<img>`, `<svg>`,
    /// `<canvas>`, `<video>`, `<embed>`, `<iframe>`, `<object>`). Replaced
    /// elements have an intrinsic size and, unlike ordinary inline boxes, DO
    /// honor an explicit `width`/`height` even while inline-level (they generate
    /// an inline-block-like box). The HTML presentation-attribute pass maps a
    /// replaced element's `width`/`height` attributes to CSS `width`/`height`,
    /// but the inline-sizing guard would otherwise discard them, collapsing the
    /// box to its line-box height (the Stripe `a.hds-link` logo-carousel bug).
    fn is_replaced(&self) -> bool {
        self.tag_name().is_some_and(|tag| {
            matches!(
                tag.as_ref(),
                "img" | "svg" | "canvas" | "video" | "embed" | "iframe" | "object"
            )
        })
    }

    /// Whether this element forces a line break *after* itself while still sitting
    /// on the current line — i.e. `<br>`. Distinct from a block-level child (which
    /// returns `None` from the inline main-size query and gets its own line). The
    /// default returns `false`.
    fn forces_line_break_after(&self) -> bool {
        false
    }

    /// The element's `float` value (`left`/`right`), or `None` for `none`/unset.
    /// `float` is not a typed property in the CSS parser, so the implementation
    /// reads it as an unknown custom property. The default returns `None`.
    fn float_side(&self) -> Option<FloatSide> {
        None
    }

    /// Whether the document contains any float (a per-document flag). Lets the
    /// float-intrusion pass skip entirely on float-free pages. Default `false`.
    fn has_floats(&self) -> bool {
        false
    }

    /// Whether the document contains any multi-column container (a per-document
    /// flag). Lets the layout multicol routing skip its per-node container probe
    /// on multicol-free pages. Default `false`.
    fn has_columns(&self) -> bool {
        false
    }

    /// Measure text with the node's font properties.
    ///
    /// Returns full text metrics (width, height, ascent, descent).
    /// If `max_width` is `Some`, the text is wrapped at that width.
    /// If `None`, text is measured as a single unwrapped line.
    fn measure_text(&self, text: &str, max_width: Option<f32>) -> Option<TextMeasurement>;
}

/// Sub-key identifying a specific line assignment WITHIN a parent's bucket:
/// (item_main_size_fn_ptr, available_main_ptr, gap_ptr). The parent is the outer
/// `line_cache` key, so dropping a parent's assignments on a structural change is
/// an O(1) `remove(parent)` instead of an O(all-assignments) scan.
type LineSubKey = (usize, usize, usize);

/// Cached line assignment for a parent's children.
/// Each inner `Vec<usize>` contains the child indices on that line.
struct LineAssignment {
    lines: Vec<Vec<usize>>,
}

/// Builds a styler scoped to any node. The resolver uses it to (re)compute an
/// arbitrary entry during demand-driven validation, when it holds only the
/// entry's key and not a navigated styler. Supplied by the host (renderer).
pub type StylerFactory = Box<dyn Fn(NodeId) -> Box<dyn StylerAccess> + Send + Sync>;

/// Context for formula resolution with **demand-driven** memoization
/// (salsa-style red-green validation).
///
/// Values are keyed by `(NodeId, formula_ptr)`. Each [`Entry`] records its
/// forward dependencies and the revision it last changed/was verified at.
/// Inputs (CSS properties, child sets) bump the `current` revision when they
/// change; nothing recomputes eagerly. On the next read, an entry is reused if
/// `verified_at == current`, else revalidated by walking its deps — recomputing
/// only when a dependency actually changed (equality cutoff).
///
/// A reverse-dependency map and damage set are maintained alongside the lazy
/// pull: [`Self::push_recompute`] uses them to drive an eager push (recompute a
/// changed input's dependents directly) and report which nodes moved, while the
/// default read path stays pull-based.
pub struct ResolveContext {
    /// Memoized entries, grouped per node: `cache[node][formula_ptr] = Entry`.
    /// Stored as a **dense, NodeId-indexed** `boxcar::Vec` (node ids are dense
    /// and assigned in order) of per-node maps behind their own `RwLock`. Versus
    /// the old `DashMap<NodeId, …>` this removes the outer hash on the hot
    /// validation path and gives **per-node** locking, so resolving different
    /// nodes in parallel never contends (DashMap shard collisions did). Growth
    /// (`ensure_capacity`) is single-threaded — the renderer pre-sizes before the
    /// parallel finalize and grows on incremental node insert — so concurrent
    /// access only ever *reads* the boxcar (lock-free indexing). All access goes
    /// through the `c_*` accessors, which never hold a lock across a nested
    /// resolve (re-entrancy-safe).
    cache: boxcar::Vec<RwLock<NodeMap>>,

    /// Cached line assignments: computed once per (parent, line-breaking params),
    /// reused by both `LineAggregate` and `LineItemAggregate`. Memo only — the
    /// `(parent, LINE_SENTINEL)` entry in `cache` carries its deps/revisions.
    line_cache: CMap<NodeId, HashMap<LineSubKey, LineAssignment>>,

    /// Batch-imperative results, cached once per `(container, imp_ptr|BATCH_BIT)`
    /// so a flex container's whole flexible-length distribution is one entry (all
    /// items index into it). The matching `cache` entry carries deps/revisions.
    batch_cache: CMap<Key, HashMap<NodeId, Subpixel>>,

    /// Revision at which each *input* anchor last changed, keyed by its sentinel
    /// key `(node, css_sentinel(prop) | CHILDREN_SENTINEL | …)`. Absent = never
    /// changed (revision 0). Bumped by the host on a property / child-set change.
    input_changed: CMap<Key, Revision>,

    /// Reverse dependency edges: `dep -> {entries that read dep}`. Mirrors every
    /// forward dep recorded in `compute`/`validate_*`. Lets [`Self::push_recompute`]
    /// walk *outward* from a changed input to its dependents (eager push) instead
    /// of discovering them by green-checking every node (lazy pull). Edges are
    /// over-approximate (stale edges from a prior dep-set are never pruned), which
    /// only costs extra green-checks, never correctness.
    reverse_deps: CMap<Key, Vec<Key>>,

    /// Nodes whose computed layout value actually changed since the last
    /// [`Self::drain_damage`]. Populated by `compute` at the equality cutoff, so
    /// it is complete by construction for whatever was resolved. The renderer
    /// drains it to repaint only what moved instead of re-reading every node.
    damage: CMap<NodeId, ()>,

    /// Whether the reverse index + damage set are live. Starts false so cold
    /// load pays nothing; flips true the first time `push_recompute` is called
    /// (it builds the reverse index in one pass from the deps already stored in
    /// every entry) or when [`Self::enable_dep_tracking`] pre-builds it. Once
    /// live, `compute` maintains edges/damage incrementally.
    track_deps: std::sync::atomic::AtomicBool,

    /// The current revision. Incremented once per externally-applied change.
    current: std::sync::atomic::AtomicU64,

    /// Memoized constant fold, keyed by formula pointer: `Some(v)` if the formula
    /// folds to a compile-time constant, `Some(None)` if it provably does not.
    /// Lets [`Self::resolve`] return a constant inline (no cache entry, no dep
    /// edge) after walking the formula tree at most once per distinct formula.
    const_cache: CMap<usize, Option<Subpixel>>,

    /// Builds a styler for any node, for validation-time recomputation.
    factory: StylerFactory,

    /// Viewport width in pixels.
    pub viewport_width: u32,
    /// Viewport height in pixels.
    pub viewport_height: u32,

    /// Animation/transition clock: elapsed document time in milliseconds.
    /// Advanced by the app frame loop via [`Self::advance_clock`]; read by
    /// `Formula::Clock`. An `AtomicU64` (bits of an `f64`) so a shared `&self`
    /// interpolation read is lock-free, mirroring `current`/`track_deps`.
    clock_ms: std::sync::atomic::AtomicU64,
    /// Layout-supplied formula that resolves a node's *used* available inline
    /// (content) width — the containing block's USED content width from the
    /// layout algorithm (flex/grid track sizing, shrink/grow), not merely its
    /// explicit CSS width. Used ONLY by `resolve_inline_measure` to pick a
    /// text-wrap width; every other caller keeps using `containing_block_width`.
    /// `None` (the default) preserves the pre-existing behaviour byte-identically.
    /// Set by the renderer at construction via [`Self::with_avail_inline_width`].
    pub avail_inline_width: Option<&'static Formula>,
}

thread_local! {
    /// Per-thread recursion-depth guard for `compute_and_cache` (a backstop
    /// against pathological cycles). Thread-local so parallel forces don't
    /// clobber each other's depth.
    static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

impl ResolveContext {
    /// Create a new resolve context. `factory` builds a styler for any node,
    /// used to recompute entries during demand-driven validation.
    pub fn new(viewport_width: u32, viewport_height: u32, factory: StylerFactory) -> Self {
        Self {
            cache: boxcar::Vec::new(),
            line_cache: CMap::default(),
            batch_cache: CMap::default(),
            input_changed: CMap::default(),
            reverse_deps: CMap::default(),
            damage: CMap::default(),
            const_cache: CMap::default(),
            track_deps: std::sync::atomic::AtomicBool::new(false),
            // Start at revision 1 so freshly-computed entries (verified_at = 1)
            // sit above the default input revision (0); an unchanged input never
            // looks newer than the entries that read it during the load pass.
            current: std::sync::atomic::AtomicU64::new(1),
            factory,
            viewport_width,
            viewport_height,
            clock_ms: std::sync::atomic::AtomicU64::new(0.0f64.to_bits()),
            avail_inline_width: None,
        }
    }

    /// The current animation clock (elapsed document time, ms).
    #[must_use]
    pub fn clock_ms(&self) -> f64 {
        f64::from_bits(self.clock_ms.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Advance (set) the animation clock to `now_ms` and invalidate exactly the
    /// formulas that read it (transition/animation interpolation). Called once
    /// per frame by the app loop. No-op'ing this leaves the last rendered frame
    /// pinned — time-varying values only change when the clock does.
    pub fn advance_clock(&mut self, now_ms: f64) {
        self.clock_ms
            .store(now_ms.to_bits(), std::sync::atomic::Ordering::Relaxed);
        self.invalidate_inputs(&[(NodeId::ROOT, CLOCK_SENTINEL)]);
    }

    /// The dependency anchor for the animation clock (invalidate to refresh
    /// every interpolated value). Paired with [`Self::advance_clock`].
    #[must_use]
    pub fn clock_key() -> Key {
        (NodeId::ROOT, CLOCK_SENTINEL)
    }

    /// Install the layout-supplied available-inline-width formula (see the
    /// [`Self::avail_inline_width`] field). Called by the renderer once at
    /// construction, before any resolve.
    pub fn with_avail_inline_width(mut self, f: &'static Formula) -> Self {
        self.avail_inline_width = Some(f);
        self
    }

    /// Number of materialized cache entries (for profiling working-set size).
    pub fn entry_count(&self) -> usize {
        self.cache.iter().map(|(_, lock)| lock.read().len()).sum()
    }

    /// Bucket cache entries by `Formula` variant (for working-set profiling /
    /// fusion analysis). Returns `(label, count)` pairs, unsorted.
    pub fn entry_histogram(&self) -> Vec<(&'static str, usize)> {
        use std::collections::HashMap as Map;
        let mut counts: Map<&'static str, usize> = Map::new();
        for (_, lock) in self.cache.iter() {
            for &ptr in lock.read().keys() {
                let label = if ptr & BATCH_BIT != 0 {
                    "batch"
                } else if ptr <= SENTINEL_BUCKET {
                    "css-sentinel"
                } else if ptr <= SENTINEL_MAX {
                    "struct-sentinel"
                } else {
                    // SAFETY: a formula-pointer key (> SENTINEL_MAX, no BATCH_BIT)
                    // is a `&'static Formula` address — the same deref `compute`
                    // performs to recover a formula from its key.
                    match unsafe { &*(ptr as *const Formula) } {
                        Formula::Constant(_) => "Constant",
                        Formula::ViewportWidth | Formula::ViewportHeight => "Viewport",
                        Formula::Clock => "Clock",
                        Formula::BinOp(..) => "BinOp",
                        Formula::CssValue(_) => "CssValue",
                        Formula::CssValueOrDefault(..) => "CssValueOrDefault",
                        Formula::Related(..) => "Related",
                        Formula::Aggregate(..) => "Aggregate",
                        Formula::InlineMeasure(..) => "InlineMeasure",
                        Formula::LineAggregate(_) => "LineAggregate",
                        Formula::LineItemAggregate(_) => "LineItemAggregate",
                        Formula::PrevLinesAggregate(_) => "PrevLinesAggregate",
                        Formula::Imperative(_) => "Imperative",
                        Formula::Compute(_) => "Compute",
                    }
                };
                *counts.entry(label).or_insert(0) += 1;
            }
        }
        counts.into_iter().collect()
    }

    // --- Cache accessors (dense per-node storage) --------------------------
    // Each takes a per-node `RwLock` for a single statement only, so no guard is
    // ever live across a nested `resolve` (which would re-enter and deadlock).

    /// The per-node lock for `node`, if its slot exists.
    fn slot(&self, node: NodeId) -> Option<&RwLock<NodeMap>> {
        self.cache.get(node.0 as usize)
    }

    /// Ensure a slot exists for `node`, growing the dense vec with empty maps.
    /// **Single-threaded only** (the renderer pre-sizes before parallel finalize
    /// and grows on incremental insert); during parallel resolution every needed
    /// slot already exists, so this is a no-op count check (no `push`, no race).
    fn ensure_slot(&self, node: NodeId) {
        let idx = node.0 as usize;
        while self.cache.count() <= idx {
            self.cache.push(RwLock::new(NodeMap::default()));
        }
    }

    /// Grow the cache so every node id `< count` has a slot. Call single-threaded
    /// before any parallel resolution touches these nodes.
    pub fn ensure_capacity(&self, count: usize) {
        while self.cache.count() < count {
            self.cache.push(RwLock::new(NodeMap::default()));
        }
    }

    /// The stored value of `key`, flattening "absent entry" and "entry whose
    /// value is `None`" to `None`.
    fn c_value(&self, key: Key) -> Option<Subpixel> {
        self.slot(key.0)?
            .read()
            .get(&key.1)
            .and_then(|entry| entry.value)
    }

    /// A copy of `key`'s entry bookkeeping (value, deps, revisions), if present.
    fn c_snapshot(&self, key: Key) -> Option<(Option<Subpixel>, Arc<[Key]>, Revision, Revision)> {
        self.slot(key.0)?.read().get(&key.1).map(|entry| {
            (
                entry.value,
                // Cheap: clones the `Arc` refcount, not the dep slice.
                Arc::clone(&entry.deps),
                entry.changed_at,
                entry.verified_at,
            )
        })
    }

    /// `key`'s `changed_at`, if the entry exists.
    fn c_changed_at(&self, key: Key) -> Option<Revision> {
        self.slot(key.0)?
            .read()
            .get(&key.1)
            .map(|entry| entry.changed_at)
    }

    /// Mark `key` verified at `rev` (no-op if absent).
    fn c_set_verified(&self, key: Key, rev: Revision) {
        if let Some(slot) = self.slot(key.0)
            && let Some(entry) = slot.write().get_mut(&key.1)
        {
            entry.verified_at = rev;
        }
    }

    /// Insert/replace `key`'s entry.
    fn c_insert(&self, key: Key, entry: Entry) {
        self.ensure_slot(key.0);
        if let Some(slot) = self.slot(key.0) {
            slot.write().insert(key.1, entry);
        }
    }

    /// The current revision.
    fn current(&self) -> Revision {
        self.current.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Apply an external input change: bump the revision and stamp each changed
    /// input anchor (a `(node, sentinel)` key) as changed at the new revision.
    /// Nothing recomputes — the next read of a dependent entry revalidates.
    pub fn invalidate_inputs(&self, anchors: &[Key]) {
        let next = self
            .current
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        for &anchor in anchors {
            self.input_changed.insert(anchor, next);
        }
    }

    /// Drop all cached state for a node that was removed from the DOM: its cache
    /// entries, its input anchors, and any pending damage. Stale reverse edges
    /// pointing at it are left in place — harmless, since a removed node is
    /// filtered from its parent's children and never read again.
    pub fn purge_node(&self, node: NodeId) {
        // The dense slot can't be removed (boxcar is append-only); clear it so
        // the node holds no entries. The slot is never read again (a removed node
        // is filtered from its parent's children).
        if let Some(slot) = self.slot(node) {
            slot.write().clear();
        }
        self.damage.remove(&node);
        self.input_changed.retain(|key, _| key.0 != node);
    }

    /// Drain the set of nodes whose computed layout changed since the last call.
    /// The renderer reads this to repaint only what moved instead of re-reading
    /// every node. Clears the set.
    pub fn drain_damage(&self) -> Vec<NodeId> {
        let nodes: Vec<NodeId> = self.damage.iter().map(|e| *e.key()).collect();
        self.damage.clear();
        nodes
    }

    /// **Eager push.** Apply an input change and then recompute its dependents by
    /// walking the reverse-dependency closure (breadth-first, pruned at the
    /// equality cutoff), rather than waiting for a lazy pull to discover them.
    /// Returns the nodes whose layout actually changed (drained damage).
    ///
    /// This is glitch-free without a height-ordered queue: validating an entry
    /// (`maybe_changed_at`) validates its own deps first, so a dependent never
    /// reads a half-updated input. The reverse edges only decide *what to visit*.
    pub fn push_recompute(&self, anchors: &[Key]) -> Vec<NodeId> {
        // Build the reverse index lazily the first time push is used, from the
        // forward deps already stored in every entry — so cold load paid nothing
        // and tracking is effectively always-on without a caller opt-in.
        if !self.track_deps.load(std::sync::atomic::Ordering::Relaxed) {
            self.build_reverse_index();
            self.track_deps
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let next = self
            .current
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        for &anchor in anchors {
            self.input_changed.insert(anchor, next);
            // Seed damage with the directly-changed node itself. Its own box may
            // be resolved *inline* (leaf `CssValue` reads materialize no entry,
            // so they carry no reverse edge), in which case the closure walk
            // below would never reach it. Marking it here keeps the damage list
            // complete — a superset is safe for a repaint signal.
            self.damage.insert(anchor.0, ());
        }

        let mut visited: FxHashSet<Key> = FxHashSet::default();
        let mut queue: VecDeque<Key> = VecDeque::new();
        for &anchor in anchors {
            if let Some(deps) = self.reverse_deps.get(&anchor) {
                for &dependent in deps.iter() {
                    if visited.insert(dependent) {
                        queue.push_back(dependent);
                    }
                }
            }
        }

        while let Some(key) = queue.pop_front() {
            // Validates (and recomputes if stale) `key`, returning the revision
            // at which it last changed. Only propagate outward when it actually
            // moved this revision — the equality cutoff prunes the wavefront.
            if self.maybe_changed_at(key) == next {
                if let Some(deps) = self.reverse_deps.get(&key) {
                    for &dependent in deps.iter() {
                        if visited.insert(dependent) {
                            queue.push_back(dependent);
                        }
                    }
                }
            }
        }

        self.drain_damage()
    }

    /// Set the viewport fields directly (without invalidating). Used by the
    /// affine-delta resize path, which applies the new viewport value first
    /// (so any fallback recompute reads the correct viewport) and then drives
    /// the delta through [`Self::push_delta`].
    pub fn set_viewport_fields(&mut self, viewport_width: u32, viewport_height: u32) {
        self.viewport_width = viewport_width;
        self.viewport_height = viewport_height;
    }

    /// The partial derivative ∂(formula value)/∂(value of `input`), as an `f32`,
    /// or `None` if the formula is not *provably* affine in `input` (the caller
    /// must then fall back to a full recompute).
    ///
    /// "Affine" means the formula's value is `a * input + b` over the region
    /// around the current inputs, with `a` the returned coefficient and `b`
    /// constant w.r.t. `input`. Only the cases that are exactly linear are
    /// admitted; anything that could clamp (`Max`/`Min`), multiply two
    /// input-dependent terms, or read a value through an opaque unit conversion
    /// that *might* depend on `input` returns `None`. This is the correctness
    /// crux of the delta fast path: a wrong coefficient silently corrupts
    /// layout, so every uncertain case is `None` (recompute) rather than a guess.
    ///
    /// `self.resolve(...)` calls here read the *cached, pre-delta* operand
    /// values; they are only made for operands whose coefficient is `0.0` (i.e.
    /// input-independent), so their value is stable across the delta.
    fn delta_coefficient(
        &self,
        formula: &'static Formula,
        node: NodeId,
        styler: &dyn StylerAccess,
        input: Key,
    ) -> Option<f32> {
        match formula {
            Formula::Constant(_) => Some(0.0),
            Formula::ViewportWidth => Some(if input == (NodeId::ROOT, VIEWPORT_W_SENTINEL) {
                1.0
            } else {
                0.0
            }),
            Formula::ViewportHeight => Some(if input == (NodeId::ROOT, VIEWPORT_H_SENTINEL) {
                1.0
            } else {
                0.0
            }),
            Formula::BinOp(Operation::Add, l, r) => {
                let cl = self.delta_coefficient(l, node, styler, input)?;
                let cr = self.delta_coefficient(r, node, styler, input)?;
                Some(cl + cr)
            }
            Formula::BinOp(Operation::Sub, l, r) => {
                let cl = self.delta_coefficient(l, node, styler, input)?;
                let cr = self.delta_coefficient(r, node, styler, input)?;
                Some(cl - cr)
            }
            Formula::BinOp(Operation::Mul, l, r) => {
                let cl = self.delta_coefficient(l, node, styler, input)?;
                let cr = self.delta_coefficient(r, node, styler, input)?;
                if cl == 0.0 {
                    // l is input-independent: value scales r's coefficient by l.
                    Some(self.resolve(l, node, styler)?.to_f32() * cr)
                } else if cr == 0.0 {
                    Some(self.resolve(r, node, styler)?.to_f32() * cl)
                } else {
                    // Product of two input-dependent terms is nonlinear.
                    None
                }
            }
            Formula::BinOp(Operation::Div, l, r) => {
                let cl = self.delta_coefficient(l, node, styler, input)?;
                let cr = self.delta_coefficient(r, node, styler, input)?;
                if cr == 0.0 {
                    let rv = self.resolve(r, node, styler)?.to_f32();
                    if rv == 0.0 { None } else { Some(cl / rv) }
                } else {
                    // input appears in the divisor — nonlinear.
                    None
                }
            }
            // Max/Min are the clamp boundary: the derivative flips across the
            // crossover, so a delta can carry the value past it incorrectly.
            Formula::BinOp(Operation::Max | Operation::Min, _, _) => None,
            Formula::Related(rel, query) => {
                let t = styler.related(*rel);
                let f = query(t.as_ref())?;
                self.delta_coefficient(f, t.node_id(), t.as_ref(), input)
            }
            Formula::Aggregate(Aggregation::Sum, list) => {
                let FormulaList::Related(rel, query) = list;
                let query = *query;
                let mut total = 0.0_f32;
                let mut ok = true;
                styler.for_each_related(*rel, &mut |child| {
                    if !ok {
                        return;
                    }
                    if let Some(f) = query(child) {
                        match self.delta_coefficient(f, child.node_id(), child, input) {
                            Some(c) => total += c,
                            None => ok = false,
                        }
                    }
                });
                if ok { Some(total) } else { None }
            }
            // Only Sum aggregation is affine; Max/Min clamp, Count/Average are
            // not linear in a single child's value the way we model deltas.
            Formula::Aggregate(_, _) => None,
            // Leaf CSS read: its resolved value may depend on `input` through an
            // opaque unit conversion (%, vw, em, …) inside `get_property`. Only
            // return 0.0 when we can CONFIRM the value is viewport/containing-
            // block/font INDEPENDENT — absent (⇒ absolute-length default) or an
            // explicit absolute px length. Otherwise None (conservative).
            Formula::CssValue(p) | Formula::CssValueOrDefault(p, _) => {
                match styler.get_css_property(p) {
                    // Absent: falls back to the default, an absolute length.
                    None => Some(0.0),
                    Some(prop) => {
                        if property_is_absolute_length(&prop) {
                            Some(0.0)
                        } else {
                            None
                        }
                    }
                }
            }
            // Everything else: opaque to the affine analysis, recompute.
            // (`Clock` is a time input, never affine in the viewport.)
            Formula::InlineMeasure(..)
            | Formula::LineAggregate(_)
            | Formula::LineItemAggregate(_)
            | Formula::PrevLinesAggregate(_)
            | Formula::Imperative(_)
            | Formula::Compute(_)
            | Formula::Clock => None,
        }
    }

    /// **Affine eager push.** Like [`Self::push_recompute`], but for an input
    /// whose numeric value changed by a known `delta`, it tries to update each
    /// dependent entry by `coeff * delta` (where `coeff` is its provable partial
    /// derivative from [`Self::delta_coefficient`]) instead of recomputing it.
    /// Entries that are not provably affine fall back to the full validate path.
    ///
    /// Contract (mirrors `push_recompute`): this bumps the revision and stamps
    /// `anchor` itself. The caller must have already applied the *actual* input
    /// change to the underlying source (e.g. set the viewport field) so that any
    /// fallback recompute reads the new value — see
    /// [`Self::set_viewport_fields`] and the renderer's `resize_delta`.
    pub fn push_delta(&self, anchor: Key, delta: f32) -> Vec<NodeId> {
        // Lazily build the reverse index, exactly like push_recompute.
        if !self.track_deps.load(std::sync::atomic::Ordering::Relaxed) {
            self.build_reverse_index();
            self.track_deps
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let next = self
            .current
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        self.input_changed.insert(anchor, next);
        // Seed damage with the directly-changed node (same rationale as push).
        self.damage.insert(anchor.0, ());

        let mut visited: FxHashSet<Key> = FxHashSet::default();
        let mut queue: VecDeque<Key> = VecDeque::new();
        if let Some(deps) = self.reverse_deps.get(&anchor) {
            for &dependent in deps.iter() {
                if visited.insert(dependent) {
                    queue.push_back(dependent);
                }
            }
        }

        while let Some(key) = queue.pop_front() {
            let (node, ptr) = key;
            // Only real-formula entries can take the affine path; sentinel /
            // batch / line keys go through the ordinary validate path.
            let changed = if ptr > SENTINEL_MAX && ptr & BATCH_BIT == 0 {
                self.push_delta_entry(key, node, ptr, anchor, delta, next)
            } else {
                self.maybe_changed_at(key) == next
            };
            if changed {
                if let Some(deps) = self.reverse_deps.get(&key) {
                    for &dependent in deps.iter() {
                        if visited.insert(dependent) {
                            queue.push_back(dependent);
                        }
                    }
                }
            }
        }

        self.drain_damage()
    }

    /// Try the affine fast path for one formula-entry `key`. Returns whether the
    /// entry's value changed at revision `next` (so the caller propagates to its
    /// dependents). On an affine hit, the value is bumped by `coeff * delta` and
    /// the entry is re-inserted KEEPING its old deps (the dependency structure is
    /// unchanged by an affine input nudge). On a miss, falls back to the full
    /// validate/recompute (`maybe_changed_at`).
    fn push_delta_entry(
        &self,
        key: Key,
        node: NodeId,
        ptr: usize,
        anchor: Key,
        delta: f32,
        next: Revision,
    ) -> bool {
        let Some((old_value, old_deps, old_changed, _old_verified)) = self.c_snapshot(key) else {
            // No entry yet — fall back (it will be computed fresh).
            return self.maybe_changed_at(key) == next;
        };

        // SAFETY: a formula-pointer key (> SENTINEL_MAX, no BATCH_BIT) is the
        // address of the `&'static Formula` it was resolved for — the same
        // deref `compute` performs to recover a formula from its key.
        let formula = unsafe { &*(ptr as *const Formula) };
        let styler = (self.factory)(node);

        match self.delta_coefficient(formula, node, styler.as_ref(), anchor) {
            Some(coeff) => {
                let new_value = old_value.map(|v| v + Subpixel::from_f32(coeff * delta));
                let changed = new_value != old_value;
                let changed_at = if changed { next } else { old_changed };
                self.c_insert(
                    key,
                    Entry {
                        value: new_value,
                        deps: old_deps,
                        changed_at,
                        verified_at: next,
                    },
                );
                if changed {
                    self.damage.insert(node, ());
                }
                changed
            }
            None => {
                // Not provably affine: full validate/recompute. (`maybe_changed_at`
                // recomputes against the already-applied input and marks damage.)
                self.maybe_changed_at(key) == next
            }
        }
    }

    /// Change the viewport and invalidate exactly the formulas that read it
    /// (root sizing, `vw`/`vh`, fixed offsets, containing-block fallback).
    pub fn resize(&mut self, viewport_width: u32, viewport_height: u32) {
        self.viewport_width = viewport_width;
        self.viewport_height = viewport_height;
        self.invalidate_inputs(&[
            (NodeId::ROOT, VIEWPORT_W_SENTINEL),
            (NodeId::ROOT, VIEWPORT_H_SENTINEL),
        ]);
    }

    /// The dependency anchor for viewport width (invalidate to refresh every
    /// formula that read it). Paired with [`Self::resize`].
    pub fn viewport_width_key() -> Key {
        (NodeId::ROOT, VIEWPORT_W_SENTINEL)
    }

    /// The dependency anchor for viewport height (see [`Self::viewport_width_key`]).
    pub fn viewport_height_key() -> Key {
        (NodeId::ROOT, VIEWPORT_H_SENTINEL)
    }

    /// The dependency anchor for the viewport scroll offset (invalidate via
    /// [`Self::invalidate_inputs`] to refresh `fixed`/`sticky` offsets). Paired
    /// with `LayoutState::set_scroll`.
    pub fn scroll_key() -> Key {
        (NodeId::ROOT, SCROLL_SENTINEL)
    }

    /// Record that the current reader depends on the set of children that a
    /// `MultiRelationship` iterates: a child relationship reads `styler`'s own
    /// children; a sibling relationship reads `styler`'s parent's children.
    fn record_children_dep(&self, rel: MultiRelationship, styler: &dyn StylerAccess) {
        let owner = match rel {
            MultiRelationship::Children | MultiRelationship::OrderedChildren => styler.node_id(),
            MultiRelationship::PrevSiblings
            | MultiRelationship::NextSiblings
            | MultiRelationship::Siblings
            | MultiRelationship::OrderedPrevSiblings => {
                styler.related(SingleRelationship::Parent).node_id()
            }
        };
        record_dep((owner, CHILDREN_SENTINEL));
    }

    /// The key for a specific formula resolved on a node.
    pub fn key_of(formula: &'static Formula, node: NodeId) -> Key {
        (node, from_ref::<Formula>(formula) as usize)
    }

    /// The child-set dependency key for `node`: invalidating it refreshes
    /// exactly the formulas that iterate `node`'s children (or its children as
    /// someone's siblings). Seed it when `node` gains or loses a child.
    pub fn children_key(node: NodeId) -> Key {
        (node, CHILDREN_SENTINEL)
    }

    /// The dependency-anchor key for property `prop` on `node`: invalidating
    /// it refreshes exactly the formulas that read `prop` on `node`.
    pub fn css_key(node: NodeId, prop_id: &PropertyId<'static>) -> Key {
        (node, css_sentinel(prop_id))
    }

    /// Selection readers are no longer tracked as dependency edges: the host
    /// re-selects a node's active formulas on every pull (it re-reads display/
    /// position to choose the formula), so a selection-affecting change is
    /// naturally picked up. Kept as no-ops for call-site compatibility.
    pub fn begin_selection(&self, _node: NodeId) {}

    /// See [`Self::begin_selection`].
    pub fn end_selection(&self) {}

    /// Look up a previously resolved value from the cache (no validation).
    /// Returns `None` if the formula was never resolved for this node.
    pub fn get_cached(&self, formula: &'static Formula, node: NodeId) -> Option<Subpixel> {
        let formula_ptr = from_ref::<Formula>(formula) as usize;
        self.c_value((node, formula_ptr))
    }

    /// Resolve a formula for a node, validating against the current revision.
    /// Records the read into the caller's force frame so the caller depends on
    /// this entry.
    pub fn resolve(
        &self,
        formula: &'static Formula,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        // Leaf CSS reads are resolved *inline*, without materializing a cache
        // entry. A `CssValueOrDefault`/`CssValue` formula just reads the DB value
        // (resolving units against the — memoized — font-size/viewport) and
        // returns it; the styler records the property's input sentinel on the
        // caller's force frame, so the caller depends directly on the property
        // (one-hop invalidation) and a property change re-runs exactly the
        // formulas that read it.
        //
        // This is the single largest lever on the per-node working set: every
        // node reads ~20–30 CSS properties, and memoizing each as its own entry
        // dominated the cache. A leaf read is cheap to recompute (no fan-out
        // beyond the unit reads, which stay memoized), so dropping the entry is a
        // clear win for both the cold layout pull and incremental relayout.
        match formula {
            Formula::CssValueOrDefault(prop_id, default) => {
                // Absent group ⇒ the value is *known* to be the default; skip
                // even the DB lookup, anchoring the read on the sentinel.
                if styler.css_group_absent(prop_id) {
                    record_css_read(node, prop_id);
                    return Some(*default);
                }
                // `get_property` records the read (and any transitive unit deps).
                return Some(styler.get_property(prop_id).unwrap_or(*default));
            }
            Formula::CssValue(prop_id) => {
                return styler.get_property(prop_id);
            }
            // Const-fold: a wholly input-free formula (a bare constant, or
            // arithmetic over constants) has no dependencies and never changes —
            // return its value inline, no cache entry, no dep edge. The `BinOp`
            // walk is memoized per formula pointer so it runs at most once.
            Formula::Constant(value) => return Some(*value),
            Formula::BinOp(..) => {
                let ptr = from_ref::<Formula>(formula) as usize;
                if let Some(folded) = self.const_for_ptr(ptr, formula) {
                    return Some(folded);
                }
            }
            _ => {}
        }

        let key = (node, from_ref::<Formula>(formula) as usize);
        record_dep(key);
        self.fetch(key, Some(formula), Some(styler))
    }

    /// Resolve a `BinOp` operand, fusing same-node arithmetic into the caller's
    /// cache entry (see the `BinOp` arm of [`Self::resolve_inner`]).
    ///
    /// Arithmetic and viewport operands are evaluated *inline* via
    /// `resolve_inner` — no per-operand cache entry — so a deep arithmetic chain
    /// collapses into one entry on the enclosing formula. Their leaf reads still
    /// record input sentinels on the ambient force frame, so the enclosing entry
    /// depends on exactly the same inputs and invalidates identically. Every
    /// other operand routes through `resolve`: leaf CSS reads are already inlined
    /// there (with absent-group handling), and cross-node / opaque operands
    /// (`Related`, `Aggregate`, `Line*`, `InlineMeasure`, `Imperative`,
    /// `Compute`) keep their own entry so an input change crosses the boundary.
    fn resolve_operand(
        &self,
        formula: &'static Formula,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        match formula {
            Formula::BinOp(..)
            | Formula::ViewportWidth
            | Formula::ViewportHeight
            | Formula::Clock => self.resolve_inner(formula, node, styler),
            _ => self.resolve(formula, node, styler),
        }
    }

    /// Memoized constant fold for a formula pointer: `None` if the formula is not
    /// a compile-time constant, `Some(value)` if it folds. Cached so the
    /// structural walk in [`Formula::const_value`] runs once per distinct formula.
    fn const_for_ptr(&self, ptr: usize, formula: &'static Formula) -> Option<Subpixel> {
        if let Some(cached) = self.const_cache.get(&ptr) {
            return *cached;
        }
        let folded = formula.const_value();
        self.const_cache.insert(ptr, folded);
        folded
    }

    /// Get a key's current value, validating it against the current revision:
    /// reuse if its `verified_at` is current or all deps are unchanged, else
    /// recompute. `formula`/`styler` are hints used on the compute path; when
    /// absent they are reconstructed (formula from the key, styler from the
    /// factory) so validation can recompute any entry it reaches.
    fn fetch(
        &self,
        key: Key,
        formula: Option<&'static Formula>,
        styler: Option<&dyn StylerAccess>,
    ) -> Option<Subpixel> {
        let cur = self.current();
        if let Some((value, deps, changed_at, verified_at)) = self.c_snapshot(key) {
            if verified_at == cur {
                return value;
            }

            // Cycle guard: if this entry's green-check is already on the stack,
            // its dependencies route back into it. Don't recurse — return the
            // cached value; the outer validation settles the cycle.
            if validating(key) {
                return value;
            }

            // Green check: reuse the cached value unless some dependency has
            // changed since we last verified this entry.
            push_validating(key);
            let mut stale = false;
            for dep in deps.iter() {
                if self.maybe_changed_at(*dep) > verified_at {
                    stale = true;
                    break;
                }
            }
            pop_validating();
            if !stale {
                self.c_set_verified(key, cur);
                return value;
            }
            // Red: recompute against fresh inputs, with equality cutoff. Pass the
            // old deps so `compute` can reuse the `Arc` when they're unchanged.
            return self.compute(key, formula, styler, Some((value, deps, changed_at)));
        }
        // Cold: never computed.
        self.compute(key, formula, styler, None)
    }

    /// The revision at which `key` last changed, validating it if it is a
    /// computed entry. Input anchors (CSS props, child sets) read their stamp
    /// from `input_changed` (absent = revision 0, i.e. never changed).
    fn maybe_changed_at(&self, key: Key) -> Revision {
        let (_, ptr) = key;
        if ptr & BATCH_BIT != 0 {
            self.validate_batch(key, None);
            return self.c_changed_at(key).unwrap_or(0);
        }
        if ptr == LINE_SENTINEL {
            self.validate_line(key);
            return self.c_changed_at(key).unwrap_or(0);
        }
        if ptr <= SENTINEL_MAX {
            // Pure input anchor.
            return self.input_changed.get(&key).map_or(0, |r| *r);
        }
        // Computed value entry: validate it, then report its change revision.
        self.fetch(key, None, None);
        self.c_changed_at(key).unwrap_or(0)
    }

    /// Recompute `key` and store the result, with equality cutoff: if the new
    /// value equals `old`'s value, the entry's `changed_at` is preserved (so
    /// dependents that verified after that revision stay green); otherwise it is
    /// stamped at the current revision.
    fn compute(
        &self,
        key: Key,
        formula: Option<&'static Formula>,
        styler: Option<&dyn StylerAccess>,
        old: Option<(Option<Subpixel>, Arc<[Key]>, Revision)>,
    ) -> Option<Subpixel> {
        let (node, ptr) = key;
        let formula = formula.unwrap_or_else(|| unsafe { &*(ptr as *const Formula) });

        let depth = DEPTH.with(|d| {
            let v = d.get() + 1;
            d.set(v);
            v
        });
        if depth > 200 {
            DEPTH.with(|d| d.set(d.get() - 1));
            return None;
        }

        push_force(key);
        let value = match styler {
            Some(styler) => self.resolve_inner(formula, node, styler),
            None => {
                let built = (self.factory)(node);
                self.resolve_inner(formula, node, built.as_ref())
            }
        };
        let reads = pop_force().map(|f| f.reads).unwrap_or_default();
        DEPTH.with(|d| d.set(d.get() - 1));

        let cur = self.current();
        let (changed_at, deps) = match old {
            Some((old_value, old_deps, old_changed)) => {
                let changed_at = if old_value == value { old_changed } else { cur };
                // Reuse the old dep `Arc` when the dependency SET is unchanged
                // (the common case — a value-only relayout reads the same inputs),
                // saving a heap allocation + copy on every recompute.
                let deps = if reads.as_slice() == old_deps.as_ref() {
                    old_deps
                } else {
                    Arc::from(reads.as_slice())
                };
                (changed_at, deps)
            }
            None => (cur, Arc::from(reads.as_slice())),
        };
        self.add_reverse_edges(key, &reads);
        self.c_insert(
            key,
            Entry {
                value,
                deps,
                changed_at,
                verified_at: cur,
            },
        );
        // Damage: a real-formula entry (not a sentinel/batch anchor) whose value
        // moved this revision marks its node for repaint. Complete by
        // construction — anything resolved this revision that changed is here.
        let (_, ptr) = key;
        if self.track_deps.load(std::sync::atomic::Ordering::Relaxed)
            && changed_at == cur
            && ptr > SENTINEL_MAX
            && ptr & BATCH_BIT == 0
        {
            self.damage.insert(node, ());
        }
        value
    }

    /// Mirror an entry's forward deps into the reverse-dependency map so a later
    /// input change can push outward to `key`. Over-approximate by design: a
    /// stale edge only costs an extra green-check, never a missed update.
    fn add_reverse_edges(&self, key: Key, deps: &[Key]) {
        if !self.track_deps.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        for &dep in deps {
            self.reverse_deps.entry(dep).or_default().push(key);
        }
    }

    /// Eagerly activate reverse-dependency + damage tracking. Optional: push
    /// lazily activates on first use anyway. Useful to pre-build the index (from
    /// whatever is already cached) so the first `push_recompute` isn't slowed.
    /// Idempotent.
    pub fn enable_dep_tracking(&self) {
        self.build_reverse_index();
        self.track_deps
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Rebuild the reverse-dependency map from the forward deps stored in every
    /// cache entry — one pass over the cache. Cheap relative to layout, and only
    /// run when incremental push is first needed, so cold load is untaxed.
    fn build_reverse_index(&self) {
        self.reverse_deps.clear();
        for (idx, lock) in self.cache.iter() {
            let node = NodeId(idx as u32);
            for (&ptr, entry) in lock.read().iter() {
                let key = (node, ptr);
                for &dep in entry.deps.iter() {
                    self.reverse_deps.entry(dep).or_default().push(key);
                }
            }
        }
    }

    /// Resolve a formula in the context of a different node.
    fn resolve_for_node(
        &self,
        formula: &'static Formula,
        target: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let target_node = target.node_id();
        self.resolve(formula, target_node, target)
    }

    /// Resolve a `Related` formula — navigate to a related node, query it
    /// for a formula, and resolve that formula in the target's context.
    fn resolve_related(
        &self,
        rel: SingleRelationship,
        query_fn: QueryFn,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let target = styler.related(rel);
        let result_formula = query_fn(target.as_ref())?;
        self.resolve_for_node(result_formula, target.as_ref())
    }

    /// Internal resolve function.
    fn resolve_inner(
        &self,
        formula: &'static Formula,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        match formula {
            Formula::Constant(value) => Some(*value),
            Formula::ViewportWidth => {
                record_dep((NodeId::ROOT, VIEWPORT_W_SENTINEL));
                Some(Subpixel::from_px(self.viewport_width as i32))
            }
            Formula::ViewportHeight => {
                record_dep((NodeId::ROOT, VIEWPORT_H_SENTINEL));
                Some(Subpixel::from_px(self.viewport_height as i32))
            }
            Formula::Clock => {
                record_clock_read();
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "clock ms fits f32 for any realistic session length"
                )]
                Some(Subpixel::from_f32(self.clock_ms() as f32))
            }
            Formula::BinOp(oper, lhs, rhs) => {
                // Fuse same-node arithmetic into THIS entry: inlineable operands
                // (constants, own-CSS reads, viewport, nested arithmetic) are
                // evaluated via `resolve_operand` without each getting its own
                // cache entry — their leaf reads still record input deps on the
                // ambient force frame, so this entry depends on exactly the same
                // inputs. Cross-node operands keep their own entry (propagation).
                let lhs_val = self.resolve_operand(lhs, node, styler)?;
                let rhs_val = self.resolve_operand(rhs, node, styler)?;
                Some(apply_operation(*oper, lhs_val, rhs_val))
            }
            Formula::CssValue(prop_id) => styler.get_property(prop_id),
            Formula::CssValueOrDefault(prop_id, default) => {
                Some(styler.get_property(prop_id).unwrap_or(*default))
            }
            Formula::Related(rel, query_fn) => self.resolve_related(*rel, *query_fn, styler),
            Formula::Aggregate(agg, list) => self.resolve_aggregate(*agg, list, styler),
            Formula::InlineMeasure(axis, mode, inset) => {
                self.resolve_inline_measure(formula, *axis, *mode, *inset, node, styler)
            }
            Formula::LineAggregate(params) => self.resolve_line_aggregate(params, node, styler),
            Formula::LineItemAggregate(params) => {
                self.resolve_line_item_aggregate(params, node, styler)
            }
            Formula::PrevLinesAggregate(params) => {
                self.resolve_prev_lines_aggregate(params, node, styler)
            }
            Formula::Imperative(func) => self.resolve_imperative(*func, formula, node, styler),
            Formula::Compute(func) => func(node, styler, &mut |formula, target, styler| {
                self.resolve(formula, target, styler)
            }),
        }
    }

    /// Resolve a batch imperative (e.g. flex flexible-length distribution).
    ///
    /// The imperative computes values for ALL of a container's items in one
    /// pass. Rather than store N independent per-item entries (which fragment
    /// one logical computation and cause the whole batch to re-run on every
    /// per-item ripple), the batch is cached **once per container** in
    /// `batch_cache` keyed by `(container, imp_ptr)`. Each item just indexes
    /// into it.
    ///
    /// Dependencies are anchored on the single container key `(container,
    /// imp_ptr)`: the item entry that triggered resolution depends on it, and
    /// the batch's inputs (sibling bases, container size, gap) are recorded
    /// against it (computed under it as the reader). So the batch is
    /// invalidated exactly once when a real input changes, and
    /// `invalidate`/`clear_node` drop `batch_cache` entries for the container.
    fn resolve_imperative(
        &self,
        _func: crate::ImperativeFn,
        formula: &'static Formula,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let imp_ptr = from_ref::<Formula>(formula) as usize;
        let container = styler.related(SingleRelationship::Parent).node_id();
        // Batch key carries `BATCH_BIT` so it never aliases the item-value key
        // `(node, imp_ptr)` — crucial for nested flex, where `container` is
        // itself a flex item with its own `(container, imp_ptr)` value entry.
        let bkey = (container, imp_ptr | BATCH_BIT);

        // This item's value depends on the container's batch.
        record_dep(bkey);
        self.validate_batch(bkey, Some(styler));
        self.batch_cache
            .get(&bkey)
            .and_then(|m| m.get(&node).copied())
    }

    /// Validate (recompute if stale) the batch result for `bkey = (container,
    /// imp_ptr | BATCH_BIT)`. The batch is one logical computation producing a
    /// value for every item of the container; it is tracked as a single entry
    /// (deps + revisions in `cache`, the value map in `batch_cache`). On a
    /// recompute, its `changed_at` advances only if the produced map differs
    /// (equality cutoff at the batch granularity). `styler_hint`, when given, is
    /// any item of the container (its parent is the container); otherwise an
    /// item is found via the factory.
    fn validate_batch(&self, bkey: Key, styler_hint: Option<&dyn StylerAccess>) {
        let cur = self.current();
        if let Some((_, deps, _, verified_at)) = self.c_snapshot(bkey) {
            if verified_at == cur {
                return;
            }
            // Cycle guard for the validation walk (see `fetch`): a batch whose
            // deps route back into it would recurse here without this.
            if validating(bkey) {
                return;
            }
            push_validating(bkey);
            let mut stale = false;
            for dep in deps.iter() {
                if self.maybe_changed_at(*dep) > verified_at {
                    stale = true;
                    break;
                }
            }
            pop_validating();
            if !stale {
                self.c_set_verified(bkey, cur);
                return;
            }
        }

        // Cycle guard: if this batch is already being computed (its inputs route
        // back into it — e.g. the container's main size depends on the items the
        // batch distributes), don't re-enter. Leave the prior map in place.
        if force_in_progress(bkey) {
            return;
        }

        let (container, raw) = bkey;
        let imp_ptr = raw & !BATCH_BIT;
        // SAFETY: `imp_ptr` is the address of the `&'static Formula` that
        // produced this batch key; it is `Formula::Imperative`.
        let formula = unsafe { &*(imp_ptr as *const Formula) };
        let Formula::Imperative(func) = formula else {
            return;
        };

        // The batch iterates the container's children, so it depends on the
        // container's child set. Inputs read while running it anchor on `bkey`.
        let old_changed = self.c_changed_at(bkey);
        let old_map = self.batch_cache.get(&bkey).map(|m| m.clone());

        push_force(bkey);
        record_dep((container, CHILDREN_SENTINEL));
        let results = match styler_hint {
            Some(item) => func(item.node_id(), item, &mut |f, n, s| self.resolve(f, n, s)),
            None => {
                let container_styler = (self.factory)(container);
                let items = container_styler.related_iter(MultiRelationship::OrderedChildren);
                match items.first() {
                    Some(item) => func(item.node_id(), item.as_ref(), &mut |f, n, s| {
                        self.resolve(f, n, s)
                    }),
                    None => Some(Vec::new()),
                }
            }
        };
        let reads = pop_force().map(|f| f.reads).unwrap_or_default();

        let new_map: HashMap<NodeId, Subpixel> = results.unwrap_or_default().into_iter().collect();
        let cur = self.current();
        let changed_at = match (&old_map, old_changed) {
            (Some(old), Some(oc)) if *old == new_map => oc,
            _ => cur,
        };
        self.batch_cache.insert(bkey, new_map);
        self.add_reverse_edges(bkey, &reads);
        self.c_insert(
            bkey,
            Entry {
                value: None,
                deps: Arc::from(reads.as_slice()),
                changed_at,
                verified_at: cur,
            },
        );
    }

    /// Compute the available inline width from the containing block.
    ///
    /// Walks up the block-ancestor chain (CSS 2.2 §10.1). A block with an
    /// explicit `width` is definite: its content width is `width − own
    /// padding/border`, minus any insets accumulated from auto-width descendant
    /// blocks (whose own content box = containing-block content − their
    /// margin/border/padding). The walk bottoms out at the viewport.
    ///
    /// It reads only explicit `width` + box-model insets, never content /
    /// max-content sizes, so it stays acyclic. A content-sized context
    /// (float / inline-block / absolutely-positioned) is shrink-to-fit rather
    /// than containing-block-sized, so the walk stops there and falls back to
    /// the viewport (minus accumulated insets) to avoid a width↔content cycle.
    fn containing_block_width(&self, styler: &dyn StylerAccess) -> f32 {
        let inset = |n: &dyn StylerAccess, include_margin: bool| {
            let mut v = n
                .get_property(&PropertyId::PaddingLeft)
                .unwrap_or(Subpixel::ZERO)
                + n.get_property(&PropertyId::PaddingRight)
                    .unwrap_or(Subpixel::ZERO)
                + n.get_property(&PropertyId::BorderLeftWidth)
                    .unwrap_or(Subpixel::ZERO)
                + n.get_property(&PropertyId::BorderRightWidth)
                    .unwrap_or(Subpixel::ZERO);
            if include_margin {
                v = v
                    + n.get_property(&PropertyId::MarginLeft)
                        .unwrap_or(Subpixel::ZERO)
                    + n.get_property(&PropertyId::MarginRight)
                        .unwrap_or(Subpixel::ZERO);
            }
            v
        };

        let mut current = styler.related(SingleRelationship::Parent);
        let mut accumulated = Subpixel::ZERO;
        loop {
            let display = current.get_css_property(&PropertyId::Display);
            let is_block = match &display {
                Some(Property::Display(display)) => {
                    use lightningcss::properties::display::{
                        Display, DisplayInside, DisplayOutside,
                    };
                    !matches!(
                        display,
                        Display::Pair(pair)
                            if matches!(pair.outside, DisplayOutside::Inline)
                                && matches!(pair.inside, DisplayInside::Flow)
                    )
                }
                _ => true,
            };

            if is_block {
                if let Some(width) = current.get_property(&PropertyId::Width) {
                    // Definite width → containing-block content resolved.
                    return (width - inset(current.as_ref(), false) - accumulated)
                        .max(Subpixel::ZERO)
                        .to_f32();
                }
                // Auto-width block. If it is content-sized (shrink-to-fit), stop:
                // its width depends on content, which we must not resolve here.
                if is_content_sized_width(current.as_ref()) {
                    record_dep((NodeId::ROOT, VIEWPORT_W_SENTINEL));
                    return (Subpixel::from_px(self.viewport_width as i32) - accumulated)
                        .max(Subpixel::ZERO)
                        .to_f32();
                }
                // Normal auto-width block: its content box is the containing
                // block's content minus its own margin/border/padding. Accumulate
                // and keep walking up to the definite ancestor.
                accumulated += inset(current.as_ref(), true);
            }

            let parent = current.related(SingleRelationship::Parent);
            if parent.node_id() == current.node_id() {
                record_dep((NodeId::ROOT, VIEWPORT_W_SENTINEL));
                return (Subpixel::from_px(self.viewport_width as i32) - accumulated)
                    .max(Subpixel::ZERO)
                    .to_f32();
            }
            current = parent;
        }
    }

    /// Resolve `InlineMeasure` for a single node.
    ///
    /// Handles all combinations of `MeasureAxis` × `MeasureMode`:
    /// - `FitAvailable`: wrap text to containing block width
    /// - `MinContent`: measure at max_width=0 (narrowest without overflow)
    /// - `MaxContent`: measure with no wrapping (single line)
    /// - `Baseline`: return ascent (distance from top to first baseline)
    fn resolve_inline_measure(
        &self,
        formula: &'static Formula,
        axis: MeasureAxis,
        mode: MeasureMode,
        inset: Option<&'static Formula>,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        // Layout-supplied wrap-width inset (float intrusion), resolved once.
        // 0 on the common (no-float) path. Subtracted from the available width
        // in the wrapping modes below so text wraps beside floats.
        let inset_px = inset
            .and_then(|f| self.resolve(f, node, styler))
            .map_or(0.0, |s| s.to_f32());
        // Font reads (inherited) and containing-block-width reads are now
        // captured precisely at the `StylerAccess` boundary: `measure_text`
        // records the font properties it reads, and `containing_block_width`
        // reads ancestor width/padding/border via `get_property`. Both anchor
        // dependency edges, so no manual ancestor walk is needed.

        // Text node: measure directly.
        if let Some(text) = styler.text_content() {
            if text.trim().is_empty() {
                return None;
            }

            // For MinContent width, we need the longest word's width.
            // measure_text with max_width=0 would break at every glyph,
            // so we split on whitespace and measure each word unwrapped.
            if mode == MeasureMode::MinContent && axis == MeasureAxis::Width {
                let mut max_word_width: f32 = 0.0;
                for word in text.split_whitespace() {
                    if let Some(wm) = styler.measure_text(word, None) {
                        if wm.width > max_word_width {
                            max_word_width = wm.width;
                        }
                    }
                }
                return Some(Subpixel::from_f32(max_word_width));
            }

            let max_width = match mode {
                // InlineBoxHeight must wrap (like FitAvailable) to span all lines.
                // `white-space: nowrap`/`pre` suppress wrapping → measure on one
                // line (max_width = None) so the run keeps its full width and
                // single-line height instead of wrapping to the container.
                MeasureMode::FitAvailable | MeasureMode::InlineBoxHeight
                    if !white_space_no_wrap(styler) =>
                {
                    // Prefer the layout-supplied USED content width of the
                    // containing block (reflects flex/grid track sizing +
                    // shrink/grow), so text wraps to an item's algorithm-assigned
                    // width even when its CSS `width` is `auto`. Falls back to the
                    // CSS-only `containing_block_width` walk when no formula is
                    // installed or it cannot resolve — byte-identical to before.
                    let avail = self
                        .avail_inline_width
                        .and_then(|f| self.resolve(f, node, styler))
                        .map(|s| s.to_f32())
                        .unwrap_or_else(|| self.containing_block_width(styler));
                    Some((avail - inset_px).max(0.0))
                }
                // `white-space: pre`/`pre-wrap` preserve newlines as forced line
                // breaks, so text containing one must be measured multi-line (the
                // single-line path reports just one line-height). A very large
                // wrap width counts the explicit `\n` breaks without introducing
                // any soft wrapping.
                MeasureMode::FitAvailable | MeasureMode::InlineBoxHeight if text.contains('\n') => {
                    Some(1.0e7)
                }
                MeasureMode::FitAvailable | MeasureMode::InlineBoxHeight => None,
                MeasureMode::MinContent => Some(0.0), // height at narrowest
                MeasureMode::MaxContent
                | MeasureMode::Baseline
                | MeasureMode::HalfLeading
                | MeasureMode::Descent => None,
            };

            let m = styler.measure_text(&text, max_width)?;

            return Some(Subpixel::from_f32(match (axis, mode) {
                (MeasureAxis::Width, _) => m.width,
                (MeasureAxis::Height, MeasureMode::Baseline) => m.ascent,
                // The glyph-box span: first line's glyph top to last line's glyph
                // bottom. For 1 line this is `ascent + descent`; for N lines it is
                // `total_height - line_height + (ascent + descent)` (the run is the
                // line box minus the top half-leading of the first line and the
                // bottom half-leading of the last).
                (MeasureAxis::Height, MeasureMode::InlineBoxHeight) => {
                    m.height - m.line_height + m.ascent + m.descent
                }
                // Half the gap between the line box (`line_height`) and the glyph
                // box, clamped ≥ 0. Chrome floors the top half-leading (the odd
                // pixel goes below the text).
                (MeasureAxis::Height, MeasureMode::HalfLeading) => {
                    ((m.line_height - m.ascent - m.descent) / 2.0)
                        .max(0.0)
                        .floor()
                }
                // Descent below the baseline (raw glyph metric, paired with
                // `Baseline`'s ascent). Explicit `line-height` leading is added by
                // the strut, not the run, so this stays the glyph descent.
                (MeasureAxis::Height, MeasureMode::Descent) => m.descent,
                (MeasureAxis::Height, _) => m.height,
            }));
        }

        // A descendant with a DEFINITE (absolute-length) size in the measured
        // axis contributes exactly that size to its ancestor's min/max-content —
        // its own content cannot make it any narrower or wider (CSS Sizing §4.1).
        // Recursing into such a node instead would measure ITS content, which for
        // an empty/replaced box (e.g. an `<img width>` or a fixed-size card image)
        // is 0, wrongly collapsing the ancestor to zero. Only for the intrinsic
        // (min/max-content) width/height modes; sizing/wrapping modes still flow.
        if matches!(mode, MeasureMode::MinContent | MeasureMode::MaxContent)
            && let Some(border_box) = definite_axis_border_box_size(styler, axis)
        {
            return Some(border_box);
        }

        // Inline element (e.g. <span>): recurse into children.
        // Record a children read so min/max-content over this element's children
        // invalidates when a descendant is added or removed (the aggregate below
        // reads the child set but did not anchor a dependency on it).
        record_children_read(node);
        let children = styler.related_iter(MultiRelationship::Children);
        if children.is_empty() {
            return None;
        }

        // Recurse through `resolve()` so each child's measurement is memoized
        // per `(child, formula)` and records a dependency edge — instead of
        // recomputing the whole subtree on every parent measurement.
        match axis {
            MeasureAxis::Width => {
                // Min/max-content width of a subtree: inline children flow
                // horizontally and their widths SUM within a run; a block-level
                // child (`display:block`, `flex`, `grid`, `table`, `list-item`, …)
                // stacks vertically, breaking the run — so it does not add to the
                // inline run but instead competes via MAX. The result is the widest
                // of every block child and every inline run. Treating block
                // children as summed (the old inline-only assumption) over-widened
                // e.g. a flex-column card to the SUM of its stacked image + logo
                // instead of their MAX (CSS Sizing §4.1 / §5).
                let mut max_block = Subpixel::ZERO;
                let mut run = Subpixel::ZERO;
                for child in &children {
                    let Some(val) = self.resolve(formula, child.node_id(), child.as_ref()) else {
                        continue;
                    };
                    if child_is_block_level(child.as_ref()) {
                        // Block child breaks the current inline run and competes
                        // via MAX against it and against prior blocks.
                        max_block = max_block.max(run).max(val);
                        run = Subpixel::ZERO;
                    } else {
                        run += val;
                    }
                }
                Some(max_block.max(run))
            }
            MeasureAxis::Height => {
                // Max of children's heights (tallest child determines line height).
                let mut max_val = Subpixel::ZERO;
                for child in &children {
                    if let Some(val) = self.resolve(formula, child.node_id(), child.as_ref())
                        && val > max_val
                    {
                        max_val = val;
                    }
                }
                Some(max_val)
            }
        }
    }

    /// Resolve an aggregate formula.
    fn resolve_aggregate(
        &self,
        agg: Aggregation,
        list: &'static FormulaList,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let FormulaList::Related(rel, query_fn) = list;

        // This aggregate depends on the relevant node's *set of children*:
        // child relationships read the node's own children; sibling
        // relationships read the parent's children. Recording it means a
        // child add/remove invalidates exactly the child-set-dependent
        // aggregates (no need to invalidate the parent's size/offset).
        self.record_children_dep(*rel, styler);

        // Force each related node's per-item formula and combine. Visited via
        // `for_each_related` (stack-built stylers) to avoid allocating a
        // `Vec<Box<dyn StylerAccess>>` per aggregate.
        let query_fn = *query_fn;
        let mut values: smallvec::SmallVec<[Subpixel; 16]> = smallvec::SmallVec::new();
        styler.for_each_related(*rel, &mut |target| {
            if let Some(formula) = query_fn(target) {
                let key = Self::key_of(formula, target.node_id());
                record_dep(key);
                if let Some(val) = self.fetch(key, Some(formula), Some(target)) {
                    values.push(val);
                }
            }
        });

        Some(aggregate_values(agg, &values))
    }

    // ========================================================================
    // Line-breaking aggregate resolution
    // ========================================================================

    /// Compute or retrieve cached line assignments for a parent's children.
    ///
    /// Groups children into lines by walking them in order and accumulating
    /// their main-axis sizes. When the accumulated size (plus gaps) exceeds
    /// `available_main`, a new line starts.
    fn compute_line_assignments(
        &self,
        parent_node: NodeId,
        parent_styler: &dyn StylerAccess,
        children: &[Box<dyn StylerAccess>],
        item_main_size: QueryFn,
        available_main: &'static Formula,
        gap: &'static Formula,
    ) -> Vec<Vec<usize>> {
        let sub_key: LineSubKey = (
            item_main_size as usize,
            from_ref::<Formula>(available_main) as usize,
            from_ref::<Formula>(gap) as usize,
        );

        // The caller (an item's line/offset formula) depends on this parent's
        // line assignment, anchored on `(parent, LINE_SENTINEL)`. Validate that
        // anchor against the current revision first: if a line input changed,
        // it drops the stale assignment(s) so we recompute below.
        let anchor = (parent_node, LINE_SENTINEL);
        record_dep(anchor);
        self.validate_line(anchor);

        if let Some(bucket) = self.line_cache.get(&parent_node)
            && let Some(cached) = bucket.get(&sub_key)
        {
            return cached.lines.clone();
        }

        // Compute under the line-assignment reader so every input read (child
        // main-sizes, available width, gap) is captured as the anchor's deps.
        push_force(anchor);

        // The line assignment partitions *this parent's children* by index, so
        // it depends on the parent's child set: a child added / removed / moved
        // (in or out) changes the index space and must drop the stale
        // assignment. Without this the cached `lines` could index a child list
        // of a different length (out-of-bounds) after a structural mutation.
        record_dep((parent_node, CHILDREN_SENTINEL));

        let available = self
            .resolve(available_main, parent_node, parent_styler)
            .unwrap_or(Subpixel::from_px(self.viewport_width as i32))
            .to_f32();
        let gap_val = self
            .resolve(gap, parent_node, parent_styler)
            .unwrap_or(Subpixel::ZERO)
            .to_f32();

        let mut lines: Vec<Vec<usize>> = vec![Vec::new()];
        let mut line_used: f32 = 0.0;

        // The children array is in reverse DOM order (last-appended first,
        // from the prepend-to-head linked list). Line-breaking must process
        // items in DOM order, so iterate in reverse. We still store the
        // original indices so callers can look up `children[idx]`.
        let dom_order: Vec<usize> = (0..children.len()).rev().collect();

        for &idx in &dom_order {
            let child = &children[idx];
            let child_formula = item_main_size(child.as_ref());

            // If the main-size query returns None, this item forces a line
            // break (e.g., a block item inside an inline formatting context).
            // Flush the current line, add this item as its own line, and
            // start a fresh line for subsequent items.
            let Some(formula) = child_formula else {
                if !lines.last().unwrap().is_empty() {
                    lines.push(Vec::new());
                }
                lines.last_mut().unwrap().push(idx);
                lines.push(Vec::new());
                line_used = 0.0;
                continue;
            };

            let child_size = self
                .resolve_for_node(formula, child.as_ref())
                .unwrap_or(Subpixel::ZERO)
                .to_f32();

            let current_line = lines.last().unwrap();
            let needed = if current_line.is_empty() {
                child_size
            } else {
                child_size + gap_val
            };

            if !current_line.is_empty() && line_used + needed > available {
                // Break to new line.
                lines.push(Vec::new());
                line_used = child_size;
            } else {
                line_used += needed;
            }

            lines.last_mut().unwrap().push(idx);

            // A `<br>` sits on the current line, then forces everything after it
            // onto a new line (a break *after*, unlike a block child's own line).
            if child.forces_line_break_after() {
                lines.push(Vec::new());
                line_used = 0.0;
            }
        }

        // Remove trailing empty line (from block-item flush).
        if lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            lines.push(Vec::new());
        }

        self.line_cache.entry(parent_node).or_default().insert(
            sub_key,
            LineAssignment {
                lines: lines.clone(),
            },
        );

        // Record the line-breaking input reads as the anchor's forward deps so a
        // later revision can tell whether the assignment may have changed. A
        // parent may hold several assignments (different params) sharing one
        // anchor, so merge into (rather than replace) any existing deps.
        let reads = pop_force().map(|f| f.reads).unwrap_or_default();
        let cur = self.current();
        self.add_reverse_edges(anchor, &reads);
        self.ensure_slot(anchor.0);
        if let Some(slot) = self.slot(anchor.0) {
            let mut row = slot.write();
            match row.get_mut(&anchor.1) {
                // Merge into any existing assignment's deps (rebuilding the Arc,
                // since it is shared-immutable) so several assignments under one
                // anchor accumulate their inputs.
                Some(entry) => {
                    let mut merged: Vec<Key> = entry.deps.to_vec();
                    merged.extend(reads.iter().copied());
                    entry.deps = Arc::from(merged);
                    entry.verified_at = cur;
                }
                None => {
                    row.insert(
                        anchor.1,
                        Entry {
                            value: None,
                            deps: Arc::from(reads.as_slice()),
                            changed_at: cur,
                            verified_at: cur,
                        },
                    );
                }
            }
        }

        lines
    }

    /// Validate the line-assignment anchor `(parent, LINE_SENTINEL)` against the
    /// current revision. If any line-breaking input changed, drop the parent's
    /// cached assignments and stamp the anchor as changed (so dependents
    /// recompute and re-capture inputs); the assignments themselves are rebuilt
    /// lazily by [`Self::compute_line_assignments`].
    fn validate_line(&self, anchor: Key) {
        let cur = self.current();
        let Some((_, deps, _, verified_at)) = self.c_snapshot(anchor) else {
            return;
        };
        if verified_at == cur {
            return;
        }

        let mut stale = false;
        for dep in deps.iter() {
            if self.maybe_changed_at(*dep) > verified_at {
                stale = true;
                break;
            }
        }
        if !stale {
            self.c_set_verified(anchor, cur);
            return;
        }
        // Stale: clear the parent's assignments and reset the anchor (deps are
        // repopulated when an assignment is next computed this revision).
        let parent = anchor.0;
        self.line_cache.remove(&parent);
        self.c_insert(
            anchor,
            Entry {
                value: None,
                deps: no_deps(),
                changed_at: cur,
                verified_at: cur,
            },
        );
    }

    /// Resolve a `LineAggregate` formula.
    ///
    /// Groups children into lines, aggregates values within each line
    /// using `within_line_agg`, then aggregates across lines using `line_agg`.
    fn resolve_line_aggregate(
        &self,
        params: &LineAggregateParams,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        self.record_children_dep(MultiRelationship::Children, styler);
        let children = styler.related_iter(MultiRelationship::Children);
        if children.is_empty() {
            return Some(Subpixel::ZERO);
        }

        let lines = self.compute_line_assignments(
            node,
            styler,
            &children,
            params.item_main_size,
            params.available_main,
            params.gap,
        );

        let line_gap_val = self
            .resolve(params.line_gap, node, styler)
            .unwrap_or(Subpixel::ZERO);

        let mut line_values: Vec<Subpixel> = Vec::new();

        for line_indices in &lines {
            let mut item_values: Vec<Subpixel> = Vec::new();

            for &child_idx in line_indices {
                let child = children[child_idx].as_ref();
                if let Some(formula) = (params.item_value)(child) {
                    if let Some(val) = self.resolve_for_node(formula, child) {
                        item_values.push(val);
                    }
                }
            }

            let mut line_val = aggregate_values(params.within_line_agg, &item_values);
            // Apply the per-line strut floor (the block's font metrics), so a
            // text-less line is still at least the strut's height.
            if let Some(floor) = params.per_line_floor
                && let Some(f) = self.resolve(floor, node, styler)
                && f > line_val
            {
                line_val = f;
            }
            line_values.push(line_val);
        }

        // Add line gaps between lines.
        let total_line_gap = if lines.len() > 1 {
            line_gap_val * Subpixel::raw(lines.len() as i32 - 1)
        } else {
            Subpixel::ZERO
        };

        let result = aggregate_values(params.line_agg, &line_values);
        Some(result + total_line_gap)
    }

    /// Resolve a `LineItemAggregate` formula.
    ///
    /// Computes line assignments for the parent's children, determines
    /// which line the current item is on, then aggregates only over the
    /// siblings on that same line according to the specified relationship.
    fn resolve_line_item_aggregate(
        &self,
        params: &LineItemAggregateParams,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        // Get the parent to compute line assignments.
        let parent = styler.related(SingleRelationship::Parent);
        let parent_node = parent.node_id();
        record_dep((parent_node, CHILDREN_SENTINEL));
        let all_children = parent.related_iter(MultiRelationship::Children);

        if all_children.is_empty() {
            return Some(Subpixel::ZERO);
        }

        let lines = self.compute_line_assignments(
            parent_node,
            parent.as_ref(),
            &all_children,
            params.item_main_size,
            params.available_main,
            params.gap,
        );

        // Find which line the current node is on and its position within.
        let mut my_line_idx = 0;
        let mut my_pos_in_line = 0;
        'outer: for (line_idx, line) in lines.iter().enumerate() {
            for (pos, &child_idx) in line.iter().enumerate() {
                if all_children[child_idx].node_id() == node {
                    my_line_idx = line_idx;
                    my_pos_in_line = pos;
                    break 'outer;
                }
            }
        }

        let my_line = &lines[my_line_idx];

        // Determine which children to aggregate based on the relationship.
        let target_indices: Vec<usize> = match params.relationship {
            MultiRelationship::PrevSiblings | MultiRelationship::OrderedPrevSiblings => {
                my_line[..my_pos_in_line].to_vec()
            }
            MultiRelationship::NextSiblings => {
                if my_pos_in_line + 1 < my_line.len() {
                    my_line[my_pos_in_line + 1..].to_vec()
                } else {
                    Vec::new()
                }
            }
            MultiRelationship::Children
            | MultiRelationship::OrderedChildren
            | MultiRelationship::Siblings => {
                // All items on the same line (including self for Children,
                // excluding self for Siblings).
                if matches!(params.relationship, MultiRelationship::Siblings) {
                    my_line
                        .iter()
                        .copied()
                        .filter(|&idx| all_children[idx].node_id() != node)
                        .collect()
                } else {
                    my_line.to_vec()
                }
            }
        };

        let mut values: Vec<Subpixel> = Vec::new();
        for child_idx in &target_indices {
            let child = all_children[*child_idx].as_ref();
            if let Some(formula) = (params.query)(child) {
                if let Some(val) = self.resolve_for_node(formula, child) {
                    values.push(val);
                }
            }
        }

        Some(aggregate_values(params.agg, &values))
    }

    /// Resolve a `PrevLinesAggregate` formula.
    ///
    /// Computes line assignments for the parent's children, finds which
    /// line the current item is on, then aggregates values from all
    /// *previous* lines (lines before the current item's line).
    ///
    /// Within each previous line, item values are aggregated using
    /// `within_line_agg` (e.g., Max for cross sizes). Across previous
    /// lines, the per-line values are aggregated using `line_agg`
    /// (e.g., Sum to get total cross offset). Line gaps are added
    /// between previous lines.
    fn resolve_prev_lines_aggregate(
        &self,
        params: &PrevLinesAggregateParams,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let parent = styler.related(SingleRelationship::Parent);
        let parent_node = parent.node_id();
        record_dep((parent_node, CHILDREN_SENTINEL));
        let all_children = parent.related_iter(MultiRelationship::Children);

        if all_children.is_empty() {
            return Some(Subpixel::ZERO);
        }

        let lines = self.compute_line_assignments(
            parent_node,
            parent.as_ref(),
            &all_children,
            params.item_main_size,
            params.available_main,
            params.gap,
        );

        // Find which line the current node is on.
        let mut my_line_idx = 0;
        'outer: for (line_idx, line) in lines.iter().enumerate() {
            for &child_idx in line {
                if all_children[child_idx].node_id() == node {
                    my_line_idx = line_idx;
                    break 'outer;
                }
            }
        }

        // If on line 0, there are no previous lines.
        if my_line_idx == 0 {
            return Some(Subpixel::ZERO);
        }

        // Aggregate values from lines 0..my_line_idx.
        let mut line_values: Vec<Subpixel> = Vec::new();
        for line_indices in &lines[..my_line_idx] {
            let mut item_values: Vec<Subpixel> = Vec::new();
            for &child_idx in line_indices {
                let child = all_children[child_idx].as_ref();
                if let Some(formula) = (params.item_value)(child)
                    && let Some(val) = self.resolve_for_node(formula, child)
                {
                    item_values.push(val);
                }
            }
            let mut line_val = aggregate_values(params.within_line_agg, &item_values);
            if let Some(floor) = params.per_line_floor
                && let Some(f) = self.resolve(floor, parent_node, parent.as_ref())
                && f > line_val
            {
                line_val = f;
            }
            line_values.push(line_val);
        }

        let line_gap_val = self
            .resolve(params.line_gap, parent_node, parent.as_ref())
            .unwrap_or(Subpixel::ZERO);

        // Add line gaps between previous lines.
        let total_line_gap = if my_line_idx > 0 {
            line_gap_val * Subpixel::raw(my_line_idx as i32)
        } else {
            Subpixel::ZERO
        };

        let result = aggregate_values(params.line_agg, &line_values);
        Some(result + total_line_gap)
    }
}

/// Whether a `LengthValue` is an **absolute** length — one whose pixel value is
/// independent of the viewport, the containing block, and any font metric. These
/// are exactly the units the value resolver converts with a fixed factor (see
/// `resolve_length`): px and the physical units. em/rem/lh (font-relative),
/// vw/vh/vmin/… (viewport-relative), and the container-query units are NOT
/// absolute, so a value in them may move when the delta's input moves.
fn length_value_is_absolute(lv: &lightningcss::values::length::LengthValue) -> bool {
    use lightningcss::values::length::LengthValue::{Cm, In, Mm, Pc, Pt, Px, Q};
    matches!(lv, Px(_) | In(_) | Cm(_) | Mm(_) | Q(_) | Pt(_) | Pc(_))
}

/// Whether a raw box-model `Property`'s value is a confirmed absolute length
/// (so a `CssValue`/`CssValueOrDefault` reading it cannot depend on the delta's
/// input). Percentages, `auto`, `calc()`, font/viewport-relative units, and any
/// property shape we don't explicitly recognize all return `false` — the
/// conservative answer that makes the caller recompute rather than guess.
fn property_is_absolute_length(prop: &Property<'static>) -> bool {
    use lightningcss::properties::Property::{
        BorderBottomWidth, BorderLeftWidth, BorderRightWidth, BorderTopWidth, Bottom, Height, Left,
        MarginBottom, MarginLeft, MarginRight, MarginTop, MaxHeight, MaxWidth, MinHeight, MinWidth,
        PaddingBottom, PaddingLeft, PaddingRight, PaddingTop, Right, Top, Width,
    };
    use lightningcss::properties::border::BorderSideWidth;
    use lightningcss::properties::size::{MaxSize, Size};
    use lightningcss::values::length::{Length, LengthPercentageOrAuto};
    use lightningcss::values::percentage::DimensionPercentage;

    fn dim_pct_is_absolute(
        lp: &DimensionPercentage<lightningcss::values::length::LengthValue>,
    ) -> bool {
        match lp {
            DimensionPercentage::Dimension(lv) => length_value_is_absolute(lv),
            // Percentage depends on the containing block; calc() is opaque.
            DimensionPercentage::Percentage(_) | DimensionPercentage::Calc(_) => false,
        }
    }
    fn lpa_is_absolute(v: &LengthPercentageOrAuto) -> bool {
        match v {
            LengthPercentageOrAuto::LengthPercentage(lp) => dim_pct_is_absolute(lp),
            LengthPercentageOrAuto::Auto => false,
        }
    }

    match prop {
        Width(Size::LengthPercentage(lp))
        | MinWidth(Size::LengthPercentage(lp))
        | Height(Size::LengthPercentage(lp))
        | MinHeight(Size::LengthPercentage(lp)) => dim_pct_is_absolute(lp),
        MaxWidth(MaxSize::LengthPercentage(lp)) | MaxHeight(MaxSize::LengthPercentage(lp)) => {
            dim_pct_is_absolute(lp)
        }
        MarginTop(v) | MarginRight(v) | MarginBottom(v) | MarginLeft(v) | PaddingTop(v)
        | PaddingRight(v) | PaddingBottom(v) | PaddingLeft(v) | Top(v) | Right(v) | Bottom(v)
        | Left(v) => lpa_is_absolute(v),
        BorderTopWidth(w) | BorderRightWidth(w) | BorderBottomWidth(w) | BorderLeftWidth(w) => {
            match w {
                BorderSideWidth::Length(Length::Value(lv)) => length_value_is_absolute(lv),
                // Thin/Medium/Thick keywords resolve to fixed px — also absolute.
                BorderSideWidth::Thin | BorderSideWidth::Medium | BorderSideWidth::Thick => true,
                BorderSideWidth::Length(Length::Calc(_)) => false,
            }
        }
        // Anything else (auto sizes, keyword sizes, non-box properties): not a
        // confirmed absolute length.
        _ => false,
    }
}

/// Aggregate a slice of values using the given aggregation mode.
fn aggregate_values(agg: Aggregation, values: &[Subpixel]) -> Subpixel {
    match agg {
        Aggregation::Sum => values.iter().copied().sum(),
        Aggregation::Max => values.iter().copied().max().unwrap_or(Subpixel::ZERO),
        Aggregation::Min => values.iter().copied().min().unwrap_or(Subpixel::ZERO),
        Aggregation::Average => {
            if values.is_empty() {
                Subpixel::ZERO
            } else {
                let sum: Subpixel = values.iter().copied().sum();
                sum / Subpixel::raw(values.len() as i32)
            }
        }
        Aggregation::Count => Subpixel::raw(values.len() as i32),
    }
}
