//! Formula resolution with memoization.
//!
//! The resolver evaluates formulas to concrete pixel values, caching
//! results keyed by `(NodeId, formula_ptr)`. No separate dependency
//! tracking — the formula tree itself encodes dependencies. When a
//! value may be stale, evict the relevant cache entries and
//! re-resolve the formula.

use crate::{
    Aggregation, Formula, FormulaList, LineAggregateParams, LineItemAggregateParams, MeasureAxis,
    MeasureMode, MultiRelationship, NodeId, Operation, PrevLinesAggregateParams, QueryFn,
    SingleRelationship, Subpixel, TextMeasurement,
};
use lightningcss::properties::{Property, PropertyId};
// Fast, non-cryptographic hashing for the hot `(NodeId, usize)`-keyed maps
// (cache, formulas, dep graph, dirty set). Profiling showed SipHash on these
// keys dominated layout time; `FxHashMap`/`FxHashSet` cut it dramatically.
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::ptr::from_ref;

/// Per-node cache: maps formula pointer → resolved value.
type NodeCache = HashMap<usize, Subpixel>;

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
/// Sentinel anchoring a node's formula-selection reads (which `size_query`/
/// `offset_query` formula applies, based on display/position/etc.).
const SELECT_SENTINEL: usize = 52;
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

/// Highest sentinel id. Any second key component `<= SENTINEL_MAX` is a
/// sentinel (a per-property / structural dependency anchor); anything larger
/// is a real `&'static Formula` pointer.
const SENTINEL_MAX: usize = CHILDREN_SENTINEL;

/// High bit OR-ed into an imperative formula pointer to form a **batch key**
/// `(container, imp_ptr | BATCH_BIT)`, kept distinct from the item-value key
/// `(node, imp_ptr)`. A node that is *both* a flex item and a flex container
/// (nested flex) caches its own main size at `(node, imp_ptr)` while its inner
/// batch lives at `(node, imp_ptr | BATCH_BIT)`; without the bit the two would
/// alias and a dirty meant for one would be handled as the other. Real
/// pointers are well below 2^48, so this bit never collides with one.
const BATCH_BIT: usize = 1 << 63;

/// Safety cap on a single propagation: the number of entry recomputations
/// before we bail out. Change propagation converges on the (acyclic) layout
/// dependency graph, so this is only a backstop against an unexpected cycle
/// that fails to reach a fixpoint — it should never be hit in practice.
const MAX_PROPAGATE_STEPS: u64 = 50_000_000;

/// The interface the resolver needs from its host (the renderer) to drive
/// change propagation: build a styler for any node, and re-select a node's
/// active layout formulas. Implemented by the renderer, which owns the styler
/// and the `size_query`/`offset_query` formula selection.
pub trait LayoutEnv {
    /// Build a styler scoped to `node`.
    fn styler(&self, node: NodeId) -> Box<dyn StylerAccess>;

    /// The active layout formulas for `node` under the current CSS state
    /// (size/offset/box-model), as selected by the layout query functions.
    /// Called inside a selection reader so the selection's CSS reads are
    /// recorded as dependency edges.
    fn active_formulas(&self, node: NodeId) -> Vec<&'static Formula>;
}

/// Reader set for one dependency target. Most targets are read by only a
/// couple of entries, so the common case lives inline in a `SmallVec` — no
/// heap allocation, and dedup by linear scan beats hashing for a handful of
/// keys. High-degree targets (a shared CSS/children sentinel) promote to a
/// `HashSet` so dedup/iteration stay amortized O(1).
enum Readers {
    Few(smallvec::SmallVec<[Key; 4]>),
    Many(HashSet<Key>),
}

impl Default for Readers {
    fn default() -> Self {
        Self::Few(smallvec::SmallVec::new())
    }
}

impl Readers {
    /// Inline-set size at which a target promotes to a hashed set.
    const PROMOTE_AT: usize = 16;

    fn insert(&mut self, reader: Key) {
        match self {
            Self::Few(v) => {
                if v.contains(&reader) {
                    return;
                }
                if v.len() >= Self::PROMOTE_AT {
                    let mut set: HashSet<Key> = v.iter().copied().collect();
                    set.insert(reader);
                    *self = Self::Many(set);
                } else {
                    v.push(reader);
                }
            }
            Self::Many(s) => {
                s.insert(reader);
            }
        }
    }

    fn for_each(&self, mut f: impl FnMut(Key)) {
        match self {
            Self::Few(v) => v.iter().copied().for_each(&mut f),
            Self::Many(s) => s.iter().copied().for_each(&mut f),
        }
    }
}

/// Dependency graph recorded during resolution. Lives behind a `RefCell` in
/// the `ResolveContext` and is reached from the styler (which records CSS
/// reads) via a thread-local pointer installed for the duration of a
/// resolution. `read_by[K]` is the set of entries that read entry `K`;
/// `reader_stack` tracks the entry currently being resolved (the "reader").
#[derive(Default)]
struct DepGraph {
    read_by: HashMap<Key, Readers>,
    reader_stack: Vec<Key>,
}

impl DepGraph {
    /// Record that the current reader depends on entry `target`.
    fn record(&mut self, target: Key) {
        if let Some(&reader) = self.reader_stack.last()
            && reader != target
        {
            self.read_by.entry(target).or_default().insert(reader);
        }
    }
}

thread_local! {
    /// Pointer to the currently-resolving context's `DepGraph`. Set at the
    /// top of a resolution and cleared when it unwinds. Null when no
    /// resolution is in progress (reads outside resolution are ignored).
    static ACTIVE_DEPS: std::cell::Cell<*const std::cell::RefCell<DepGraph>> =
        const { std::cell::Cell::new(std::ptr::null()) };
}

/// Record a CSS property read on `node`, attributing it to the resolver's
/// current reader. Called from the `StylerAccess` implementation on every
/// `get_property`/`get_css_property`. No-op when not inside a resolution.
pub fn record_css_read(node: NodeId, prop_id: &PropertyId<'static>) {
    let ptr = ACTIVE_DEPS.with(std::cell::Cell::get);
    if ptr.is_null() {
        return;
    }
    // SAFETY: the pointer is installed for the lifetime of an in-progress
    // resolution on this thread (which holds the layout lock), and cleared
    // before the `RefCell` is dropped. Borrows here are short and never
    // overlap the resolver's own short borrows.
    let cell = unsafe { &*ptr };
    if let Ok(mut deps) = cell.try_borrow_mut() {
        deps.record((node, css_sentinel(prop_id)));
    }
}

/// Trait for the interface the resolver needs from a styler.
///
/// This covers both the resolver's needs (property resolution, tree
/// navigation) and the query functions' needs (CSS property inspection,
/// intrinsic node detection).
pub trait StylerAccess {
    /// Query a CSS property for the current node, converted to pixels.
    fn get_property(&self, prop_id: &PropertyId<'static>) -> Option<Subpixel>;

    /// Query the raw CSS property for the current node (for display-mode dispatch).
    fn get_css_property(&self, prop_id: &PropertyId<'static>) -> Option<Property<'static>>;

    /// Get a boxed styler for a related node.
    fn related(&self, rel: SingleRelationship) -> Box<dyn StylerAccess>;

    /// Get boxed stylers for all nodes in a multi-relationship.
    fn related_iter(&self, rel: MultiRelationship) -> Vec<Box<dyn StylerAccess>>;

    /// Get the node ID this styler is scoped to.
    fn node_id(&self) -> NodeId;

    /// Get the viewport width in pixels.
    fn viewport_width(&self) -> u32;

    /// Get the viewport height in pixels.
    fn viewport_height(&self) -> u32;

    /// Get a styler for the root element (the `<html>` element).
    fn root(&self) -> Box<dyn StylerAccess>;

    /// Whether this node is an intrinsic node (text node, replaced element).
    /// Intrinsic nodes don't own their display type — they inherit layout
    /// behavior from their parent.
    fn is_intrinsic(&self) -> bool;

    /// Get the text content of this node, if it is a text node.
    fn text_content(&self) -> Option<String>;

    /// Measure text with the node's font properties.
    ///
    /// Returns full text metrics (width, height, ascent, descent).
    /// If `max_width` is `Some`, the text is wrapped at that width.
    /// If `None`, text is measured as a single unwrapped line.
    fn measure_text(&self, text: &str, max_width: Option<f32>) -> Option<TextMeasurement>;
}

/// Key for cached line assignments: (parent_node, item_main_size_fn_ptr, available_main_ptr, gap_ptr).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LineCacheKey {
    parent: NodeId,
    main_size_fn: usize,
    available_ptr: usize,
    gap_ptr: usize,
}

/// Cached line assignment for a parent's children.
/// Each inner `Vec<usize>` contains the child indices on that line.
struct LineAssignment {
    lines: Vec<Vec<usize>>,
}

/// Context for formula resolution with memoization.
///
/// Caches resolved values keyed by `(NodeId, formula_ptr)`. The styler
/// is passed to each `resolve` call, keeping the context free of
/// lifetime parameters and allowing it to persist across resolution
/// passes.
pub struct ResolveContext {
    /// Cached resolved values: node → (formula_ptr → pixels).
    cache: HashMap<NodeId, NodeCache>,

    /// Cached line assignments: computed once per (parent, line-breaking params),
    /// reused by both `LineAggregate` and `LineItemAggregate`.
    line_cache: HashMap<LineCacheKey, LineAssignment>,

    /// Batch-imperative results, cached once per `(container, imp_ptr)` so a
    /// flex container's whole flexible-length distribution is one cache entry
    /// (all items index into it) rather than N fragmented per-item entries.
    batch_cache: HashMap<Key, HashMap<NodeId, Subpixel>>,

    /// The `&'static Formula` last resolved for each cache entry. Lets change
    /// propagation recompute an arbitrary entry in isolation (it knows *which*
    /// formula produced the entry, not just its pointer). Populated alongside
    /// the value cache on every compute.
    formulas: HashMap<Key, &'static Formula>,

    /// Dependency graph (reverse edges + reader stack), behind a `RefCell` so
    /// the styler can record CSS reads into it via a thread-local pointer
    /// during resolution while the resolver mutates other fields.
    deps: std::cell::RefCell<DepGraph>,

    /// Work queue of entries whose value may have changed and whose readers
    /// therefore need recomputing. Both pull (`resolve` on a cache miss that
    /// fills a previously-absent entry) and push (`recompute`) feed it; an
    /// event drains it to a fixpoint via [`Self::flush`]. This is what makes a
    /// value that first appears during one node's pull propagate to the other
    /// entries that already read it as absent.
    dirty: std::collections::VecDeque<Key>,
    /// Membership set for `dirty`, so an entry is queued at most once at a time.
    in_dirty: HashSet<Key>,

    /// Viewport width in pixels.
    pub viewport_width: u32,
    /// Viewport height in pixels.
    pub viewport_height: u32,

    /// Debug: recursion depth counter.
    depth: u32,
}

impl ResolveContext {
    /// Create a new resolve context.
    pub fn new(viewport_width: u32, viewport_height: u32) -> Self {
        Self {
            cache: HashMap::default(),
            line_cache: HashMap::default(),
            batch_cache: HashMap::default(),
            formulas: HashMap::default(),
            deps: std::cell::RefCell::new(DepGraph::default()),
            dirty: std::collections::VecDeque::new(),
            in_dirty: HashSet::default(),
            viewport_width,
            viewport_height,
            depth: 0,
        }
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
        self.deps.borrow_mut().record((owner, CHILDREN_SENTINEL));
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

    /// Begin a "formula selection" reader for `node`. CSS reads made while
    /// active (e.g. `size_query` reading the parent's `display` to choose a
    /// layout mode) are attributed to `(node, SELECT_SENTINEL)`, so a change
    /// to those properties invalidates the node and forces re-selection.
    /// Pair with [`Self::end_selection`].
    pub fn begin_selection(&self, node: NodeId) {
        let first = {
            let mut deps = self.deps.borrow_mut();
            let first = deps.reader_stack.is_empty();
            deps.reader_stack.push((node, SELECT_SENTINEL));
            first
        };
        if first {
            ACTIVE_DEPS.with(|p| p.set(std::ptr::from_ref(&self.deps)));
        }
    }

    /// End a formula-selection reader started by [`Self::begin_selection`].
    pub fn end_selection(&self) {
        let empty = {
            let mut deps = self.deps.borrow_mut();
            deps.reader_stack.pop();
            deps.reader_stack.is_empty()
        };
        if empty {
            ACTIVE_DEPS.with(|p| p.set(std::ptr::null()));
        }
    }

    /// Propagate a set of changes through the dependency graph, recomputing
    /// only what actually changes (equality-cutoff change propagation).
    ///
    /// `seeds` are the entries whose inputs changed externally — property
    /// anchors `(node, css_sentinel(prop))` for a CSS change, or
    /// `(parent, CHILDREN_SENTINEL)` for a child add/remove. Seeds are marked
    /// dirty and the queue is drained: each dirty entry is recomputed against
    /// its current (cached) inputs and compared to its old value. **If the
    /// value is unchanged, propagation stops there** — its dependents cannot
    /// have changed, so they are never recomputed. Only when a value actually
    /// changes are its readers enqueued.
    ///
    /// Note that values which first *appear* during a pull (a cache miss that
    /// fills an entry other entries already read as absent) also enqueue their
    /// readers — see [`Self::compute_and_cache`] — so a value produced as a
    /// side effect of one node's resolution still reaches every entry that
    /// depends on it, regardless of visit order. This is the eager analogue of
    /// the old "clear the whole closure then recompute it all" pass, but it
    /// recomputes work proportional to what *changed*, not to the closure size.
    pub fn propagate(&mut self, seeds: &[Key], env: &dyn LayoutEnv) {
        for &s in seeds {
            self.mark_dirty(s);
        }
        self.flush(env);
    }

    /// Drain the dirty queue to a fixpoint, processing each entry once per time
    /// it is queued. Both [`Self::propagate`] (after seeding) and the renderer
    /// (after a fresh-node pull) drive this; it terminates when no value moves.
    pub fn flush(&mut self, env: &dyn LayoutEnv) {
        let mut steps: u64 = 0;
        while let Some(key) = self.dirty.pop_front() {
            self.in_dirty.remove(&key);
            steps += 1;
            if steps > MAX_PROPAGATE_STEPS {
                debug_assert!(false, "propagation failed to converge");
                break;
            }
            self.process_entry(key, env);
        }
    }

    /// Queue `key` for (re)processing, if not already queued.
    fn mark_dirty(&mut self, key: Key) {
        if self.in_dirty.insert(key) {
            self.dirty.push_back(key);
        }
    }

    /// Queue every entry that reads `key` (its dependents).
    fn mark_readers_dirty(&mut self, key: Key) {
        let mut readers: smallvec::SmallVec<[Key; 8]> = smallvec::SmallVec::new();
        if let Some(set) = self.deps.borrow().read_by.get(&key) {
            set.for_each(|r| readers.push(r));
        }
        for r in readers {
            self.mark_dirty(r);
        }
    }

    /// Process one dirty entry: recompute it (if it bears a value) or refresh
    /// its dependents (if it is an anchor). Recomputation enqueues readers
    /// internally when the value changes; anchors enqueue readers directly.
    fn process_entry(&mut self, key: Key, env: &dyn LayoutEnv) {
        let (node, ptr) = key;
        if ptr <= SENTINEL_MAX {
            // A dependency anchor, not a value-bearing entry.
            match ptr {
                SELECT_SENTINEL => {
                    // A property feeding this node's formula *selection*
                    // changed: re-select its active formulas and recompute them.
                    self.process_select(node, env);
                }
                LINE_SENTINEL => {
                    // An input to this parent's line breaking changed: drop the
                    // stale line assignment so dependent items recompute it.
                    self.line_cache.retain(|lk, _| lk.parent != node);
                    self.mark_readers_dirty(key);
                }
                CHILDREN_SENTINEL => {
                    // This node's child set changed. Line assignments group this
                    // node's children, so a cached assignment is now stale —
                    // drop it (it is keyed by membership, not just by the input
                    // sizes that `LINE_SENTINEL` tracks). The batch result is
                    // invalidated separately via its own anchor edge.
                    self.line_cache.retain(|lk, _| lk.parent != node);
                    self.mark_readers_dirty(key);
                }
                // A CSS property source: the change is given, so propagate
                // unconditionally to whatever read it.
                _ => self.mark_readers_dirty(key),
            }
        } else if self.batch_cache.remove(&key).is_some() {
            // A batch-imperative input changed: the cached batch result is now
            // stale. Dropping it makes the first dependent item re-run the
            // whole distribution; the per-item cutoff handles the rest.
            self.mark_readers_dirty(key);
        } else if let Some(formula) = self.formulas.get(&key).copied() {
            // A normal formula entry: recompute (cuts off if unchanged).
            self.recompute(key, formula, env);
        } else {
            // An entry we have no formula for (e.g. a read that never cached a
            // value). Conservatively propagate so dependents refresh.
            self.mark_readers_dirty(key);
        }
    }

    /// Re-select `node`'s active layout formulas (recording the selection's CSS
    /// reads as fresh edges) and recompute each. Used when a property feeding
    /// the selection changes.
    fn process_select(&mut self, node: NodeId, env: &dyn LayoutEnv) {
        self.begin_selection(node);
        let formulas = env.active_formulas(node);
        self.end_selection();
        for formula in formulas {
            let key = Self::key_of(formula, node);
            self.recompute(key, formula, env);
        }
    }

    /// Force-recompute a formula entry against its current (cached) inputs,
    /// comparing to its existing cached value; on a change the new value is
    /// written and its readers enqueued (handled inside `compute_and_cache`).
    fn recompute(&mut self, key: Key, formula: &'static Formula, env: &dyn LayoutEnv) {
        let (node, ptr) = key;
        let old = self.cache.get(&node).and_then(|nc| nc.get(&ptr)).copied();
        let styler = env.styler(node);
        self.compute_and_cache(formula, node, key, styler.as_ref(), old);
    }

    /// Look up a previously resolved value from the cache.
    /// Returns `None` if the formula was never resolved for this node.
    pub fn get_cached(&self, formula: &'static Formula, node: NodeId) -> Option<Subpixel> {
        let formula_ptr = from_ref::<Formula>(formula) as usize;
        self.cache
            .get(&node)
            .and_then(|nc| nc.get(&formula_ptr))
            .copied()
    }

    /// Resolve a formula for a node, using cache if available.
    pub fn resolve(
        &mut self,
        formula: &'static Formula,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let formula_ptr = from_ref::<Formula>(formula) as usize;
        let key = (node, formula_ptr);

        // Record the dependency edge (current reader → this entry), so cache
        // hits still establish dependencies.
        self.deps.borrow_mut().record(key);

        if let Some(&cached) = self.cache.get(&node).and_then(|nc| nc.get(&formula_ptr)) {
            return Some(cached);
        }

        // Cache miss: compute. The previously-cached value is `None`, so if the
        // computed value is `Some` and this entry already has readers (it was
        // read while absent), they are enqueued — propagating a value that
        // first appears during this pull to everything that depends on it.
        self.compute_and_cache(formula, node, key, styler, None)
    }

    /// Compute `formula` for `key` under a fresh reader context, then reconcile
    /// the result against `old` (the value callers expect to be replacing):
    /// if it differs, update the cache (insert/remove) and enqueue this entry's
    /// readers. Returns the computed value. This single reconciliation point is
    /// what unifies pull (`resolve`, `old = None`) and push (`recompute`,
    /// `old =` prior cached value) so every value change propagates exactly
    /// once and equal values cut off.
    fn compute_and_cache(
        &mut self,
        formula: &'static Formula,
        node: NodeId,
        key: Key,
        styler: &dyn StylerAccess,
        old: Option<Subpixel>,
    ) -> Option<Subpixel> {
        self.depth += 1;
        if self.depth > 200 {
            self.depth -= 1;
            return None;
        }

        // Push this entry as the reader for nested resolves and styler reads.
        // At the outermost level, install the thread-local pointer so the
        // styler can record CSS reads into this context's graph.
        let outermost = {
            let mut deps = self.deps.borrow_mut();
            let first = deps.reader_stack.is_empty();
            deps.reader_stack.push(key);
            first
        };
        if outermost {
            ACTIVE_DEPS.with(|p| p.set(std::ptr::from_ref(&self.deps)));
        }

        let value = self.resolve_inner(formula, node, styler);

        if outermost {
            ACTIVE_DEPS.with(|p| p.set(std::ptr::null()));
        }
        self.deps.borrow_mut().reader_stack.pop();
        self.depth -= 1;

        // Remember which formula produced this entry so change propagation can
        // recompute it in isolation later (recorded even for `None`, so a read
        // that newly becomes `Some` is detected as a change).
        self.formulas.insert(key, formula);

        if value != old {
            match value {
                Some(val) => {
                    self.cache.entry(node).or_default().insert(key.1, val);
                }
                None => {
                    if let Some(nc) = self.cache.get_mut(&node) {
                        nc.remove(&key.1);
                    }
                }
            }
            self.mark_readers_dirty(key);
        }
        value
    }

    /// Resolve a formula in the context of a different node.
    fn resolve_for_node(
        &mut self,
        formula: &'static Formula,
        target: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let target_node = target.node_id();
        self.resolve(formula, target_node, target)
    }

    /// Resolve a `Related` formula — navigate to a related node, query it
    /// for a formula, and resolve that formula in the target's context.
    fn resolve_related(
        &mut self,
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
        &mut self,
        formula: &'static Formula,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        match formula {
            Formula::Constant(value) => Some(*value),
            Formula::ViewportWidth => Some(Subpixel::from_px(self.viewport_width as i32)),
            Formula::ViewportHeight => Some(Subpixel::from_px(self.viewport_height as i32)),
            Formula::BinOp(oper, lhs, rhs) => {
                let lhs_val = self.resolve(lhs, node, styler)?;
                let rhs_val = self.resolve(rhs, node, styler)?;
                Some(match oper {
                    Operation::Add => lhs_val + rhs_val,
                    Operation::Sub => lhs_val - rhs_val,
                    Operation::Mul => lhs_val * rhs_val,
                    Operation::Div => {
                        if rhs_val == Subpixel::ZERO {
                            Subpixel::ZERO
                        } else {
                            lhs_val / rhs_val
                        }
                    }
                    Operation::Max => {
                        if lhs_val > rhs_val {
                            lhs_val
                        } else {
                            rhs_val
                        }
                    }
                    Operation::Min => {
                        if lhs_val < rhs_val {
                            lhs_val
                        } else {
                            rhs_val
                        }
                    }
                })
            }
            Formula::CssValue(prop_id) => styler.get_property(prop_id),
            Formula::CssValueOrDefault(prop_id, default) => {
                Some(styler.get_property(prop_id).unwrap_or(*default))
            }
            Formula::Related(rel, query_fn) => self.resolve_related(*rel, *query_fn, styler),
            Formula::Aggregate(agg, list) => self.resolve_aggregate(*agg, list, styler),
            Formula::InlineMeasure(axis, mode) => {
                self.resolve_inline_measure(formula, *axis, *mode, styler)
            }
            Formula::LineAggregate(params) => self.resolve_line_aggregate(params, node, styler),
            Formula::LineItemAggregate(params) => {
                self.resolve_line_item_aggregate(params, node, styler)
            }
            Formula::PrevLinesAggregate(params) => {
                self.resolve_prev_lines_aggregate(params, node, styler)
            }
            Formula::Imperative(func) => self.resolve_imperative(*func, formula, node, styler),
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
        &mut self,
        func: crate::ImperativeFn,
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

        // The triggering entry depends on the container's batch.
        self.deps.borrow_mut().record(bkey);

        if let Some(batch) = self.batch_cache.get(&bkey) {
            return batch.get(&node).copied();
        }

        // Cycle guard: if this batch is already being computed (its inputs
        // route back into it — e.g. the container's main size depends on the
        // items the batch is distributing), don't re-run it. Re-running would
        // recurse until the depth limit, producing hundreds of redundant
        // batch evaluations per real one.
        if self.deps.borrow().reader_stack.contains(&bkey) {
            return None;
        }

        // Compute the batch with `bkey` as the reader so all of its input
        // reads anchor on the single container key. The batch iterates the
        // container's children, so it depends on the container's child set.
        self.deps.borrow_mut().reader_stack.push(bkey);
        self.deps
            .borrow_mut()
            .record((container, CHILDREN_SENTINEL));
        let results = func(node, styler, &mut |f, n, s| self.resolve(f, n, s));
        self.deps.borrow_mut().reader_stack.pop();

        let results = results?;
        let batch: HashMap<NodeId, Subpixel> = results.into_iter().collect();
        let my_value = batch.get(&node).copied();

        // The batch produced fresh values for *every* item, but only the
        // triggering `node` is being resolved right now — the other items'
        // imperative entries still hold their previous per-item values and read
        // this shared `batch_cache` directly, so a change to their distribution
        // would go unnoticed. Mark them dirty so they re-read the fresh batch
        // (cutting off if their value is unchanged).
        let others: Vec<NodeId> = batch.keys().copied().filter(|&n| n != node).collect();
        self.batch_cache.insert(bkey, batch);
        for item in others {
            self.mark_dirty((item, imp_ptr));
        }
        my_value
    }

    /// Compute the available inline width from the containing block.
    ///
    /// Walks up from the node to find the nearest block-level ancestor
    /// (the containing block per CSS 2.2 §10.1), then computes its
    /// content width (explicit width minus padding and border).
    /// Falls back to viewport width if no block ancestor is found.
    fn containing_block_width(&self, styler: &dyn StylerAccess) -> f32 {
        let mut current = styler.related(SingleRelationship::Parent);
        loop {
            // Check if this ancestor has a Display property.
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
                // No Display property or non-Display property — treat as block.
                _ => true,
            };

            if is_block {
                let raw_width = current
                    .get_property(&PropertyId::Width)
                    .unwrap_or_else(|| Subpixel::from_px(self.viewport_width as i32));
                let padding_left = current
                    .get_property(&PropertyId::PaddingLeft)
                    .unwrap_or(Subpixel::ZERO);
                let padding_right = current
                    .get_property(&PropertyId::PaddingRight)
                    .unwrap_or(Subpixel::ZERO);
                let border_left = current
                    .get_property(&PropertyId::BorderLeftWidth)
                    .unwrap_or(Subpixel::ZERO);
                let border_right = current
                    .get_property(&PropertyId::BorderRightWidth)
                    .unwrap_or(Subpixel::ZERO);
                return (raw_width - padding_left - padding_right - border_left - border_right)
                    .max(Subpixel::ZERO)
                    .to_f32();
            }

            let parent = current.related(SingleRelationship::Parent);
            if parent.node_id() == current.node_id() {
                // Reached the root without finding a block ancestor.
                return self.viewport_width as f32;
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
        &mut self,
        formula: &'static Formula,
        axis: MeasureAxis,
        mode: MeasureMode,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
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
                MeasureMode::FitAvailable => Some(self.containing_block_width(styler)),
                MeasureMode::MinContent => Some(0.0), // height at narrowest
                MeasureMode::MaxContent | MeasureMode::Baseline => None,
            };

            let m = styler.measure_text(&text, max_width)?;

            return Some(Subpixel::from_f32(match (axis, mode) {
                (MeasureAxis::Width, _) => m.width,
                (MeasureAxis::Height, MeasureMode::Baseline) => m.ascent,
                (MeasureAxis::Height, _) => m.height,
            }));
        }

        // Inline element (e.g. <span>): recurse into children.
        let children = styler.related_iter(MultiRelationship::Children);
        if children.is_empty() {
            return None;
        }

        // Recurse through `resolve()` so each child's measurement is memoized
        // per `(child, formula)` and records a dependency edge — instead of
        // recomputing the whole subtree on every parent measurement.
        match axis {
            MeasureAxis::Width => {
                // Sum children's widths (inline elements flow horizontally).
                let mut total = Subpixel::ZERO;
                for child in &children {
                    if let Some(val) = self.resolve(formula, child.node_id(), child.as_ref()) {
                        total = total + val;
                    }
                }
                Some(total)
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
        &mut self,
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

        let targets = styler.related_iter(*rel);

        // Standard aggregation: resolve each formula and aggregate.
        let mut values = Vec::new();
        for target in &targets {
            if let Some(formula) = query_fn(target.as_ref()) {
                if let Some(val) = self.resolve_for_node(formula, target.as_ref()) {
                    values.push(val);
                }
            }
        }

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
        &mut self,
        parent_node: NodeId,
        parent_styler: &dyn StylerAccess,
        children: &[Box<dyn StylerAccess>],
        item_main_size: QueryFn,
        available_main: &'static Formula,
        gap: &'static Formula,
    ) -> Vec<Vec<usize>> {
        let line_key = LineCacheKey {
            parent: parent_node,
            main_size_fn: item_main_size as usize,
            available_ptr: from_ref::<Formula>(available_main) as usize,
            gap_ptr: from_ref::<Formula>(gap) as usize,
        };

        // The caller (an item's line/offset formula) depends on this parent's
        // line assignment. Anchor that on `(parent, LINE_SENTINEL)` so a
        // change to the inputs (child sizes / gap / width, recorded below)
        // invalidates the caller and clears this side-cache together.
        self.deps.borrow_mut().record((parent_node, LINE_SENTINEL));

        if let Some(cached) = self.line_cache.get(&line_key) {
            return cached.lines.clone();
        }

        // Compute under the line-assignment reader so every input read (child
        // main-sizes, available width, gap) anchors on `(parent, LINE_SENTINEL)`.
        self.deps
            .borrow_mut()
            .reader_stack
            .push((parent_node, LINE_SENTINEL));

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
        }

        // Remove trailing empty line (from block-item flush).
        if lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            lines.push(Vec::new());
        }

        self.line_cache.insert(
            line_key,
            LineAssignment {
                lines: lines.clone(),
            },
        );

        self.deps.borrow_mut().reader_stack.pop();

        lines
    }

    /// Resolve a `LineAggregate` formula.
    ///
    /// Groups children into lines, aggregates values within each line
    /// using `within_line_agg`, then aggregates across lines using `line_agg`.
    fn resolve_line_aggregate(
        &mut self,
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

            let line_val = aggregate_values(params.within_line_agg, &item_values);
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
        &mut self,
        params: &LineItemAggregateParams,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        // Get the parent to compute line assignments.
        let parent = styler.related(SingleRelationship::Parent);
        let parent_node = parent.node_id();
        self.deps
            .borrow_mut()
            .record((parent_node, CHILDREN_SENTINEL));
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
        &mut self,
        params: &PrevLinesAggregateParams,
        node: NodeId,
        styler: &dyn StylerAccess,
    ) -> Option<Subpixel> {
        let parent = styler.related(SingleRelationship::Parent);
        let parent_node = parent.node_id();
        self.deps
            .borrow_mut()
            .record((parent_node, CHILDREN_SENTINEL));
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
            let line_val = aggregate_values(params.within_line_agg, &item_values);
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
