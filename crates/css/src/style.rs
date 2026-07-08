//! CSS style application - matches selectors against DOM and stores properties.

use crate::ParsedRule;
use crate::selectors::{
    BucketKey, PseudoKind, matches_pseudo, selector_list_attr_names,
    selector_list_descendant_keys, selector_list_keys, selector_pseudo_kind,
};
use dashmap::DashMap;
use lightningcss::declaration::DeclarationBlock;
use lightningcss::properties::custom::{Token, TokenList, TokenOrValue};
use lightningcss::properties::{Property, PropertyId};
use lightningcss::rules::CssRule;
use lightningcss::stylesheet::{ParserOptions, StyleSheet};
use lightningcss::traits::IntoOwned;
use rewrite_core::{Database, NodeId, Specificity, Subscriptions};
use rewrite_html::{ACTIVE, DomTree, FOCUS, HOVER, NodeData};
use rustc_hash::FxBuildHasher;
use smallvec::SmallVec;
use std::collections::HashMap;
use std::sync::Arc;

/// Lightweight, process-global counters for attributing the cost of the JS
/// phase: how much wall time (and how many node-restyles) the synchronous
/// per-mutation re-cascade burns. Always-compiled but only written when
/// `VALOR_JS_PROFILE` is set (so the non-profiling path pays nothing beyond a
/// cached bool check). Read by the JS host, which snapshots the deltas across
/// the script-execution region to isolate JS-induced restyle from parse-time.
pub mod prof {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Total nanoseconds spent inside re-cascade entry points.
    pub static RESTYLE_NS: AtomicU64 = AtomicU64::new(0);
    /// Total node-restyles performed (one per node visited).
    pub static RESTYLE_NODES: AtomicU64 = AtomicU64::new(0);
    /// Number of re-cascade entry-point calls (e.g. one per `setAttribute`).
    pub static RESTYLE_CALLS: AtomicU64 = AtomicU64::new(0);
    /// Total selector match() attempts across all restyles (candidate tests).
    pub static MATCH_ATTEMPTS: AtomicU64 = AtomicU64::new(0);

    /// Whether profiling counters should be written (cached env read).
    pub fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VALOR_JS_PROFILE").is_some())
    }

    /// Current (nanos, nodes, calls, match_attempts) totals.
    pub fn snapshot() -> (u64, u64, u64, u64) {
        (
            RESTYLE_NS.load(Ordering::Relaxed),
            RESTYLE_NODES.load(Ordering::Relaxed),
            RESTYLE_CALLS.load(Ordering::Relaxed),
            MATCH_ATTEMPTS.load(Ordering::Relaxed),
        )
    }

    /// Record one re-cascade entry-point call covering `nodes` node-restyles.
    pub fn record(elapsed_ns: u64, nodes: u64) {
        RESTYLE_NS.fetch_add(elapsed_ns, Ordering::Relaxed);
        RESTYLE_NODES.fetch_add(nodes, Ordering::Relaxed);
        RESTYLE_CALLS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Minimum specificity to be considered "confident" - at least one class or id.
const CONFIDENCE_THRESHOLD: Specificity = Specificity::new(0, 1, 0);

/// Candidate-count above which a rule's matching loop is run on rayon. Below
/// it, the rayon fork/join overhead outweighs the work, so we stay serial.
const PARALLEL_MATCH_THRESHOLD: usize = 256;

/// Node-set size above which `restyle_node_set` re-cascades in parallel. Now
/// that `restyle_one` is ~allocation-free (per-thread [`RestyleScratch`] + the
/// interned `BucketKey` so `node_bucket_keys` allocates nothing in steady
/// state), parallel is a net win on large batches; below this the rayon
/// fork/join overhead isn't worth it. Override with `VALOR_PAR_RESTYLE=<n>`.
/// (The parallel speedup is modest — ~3-4% on real-site batches — because
/// coalescing already shrank the work and per-node class matching is cheap; the
/// larger wins here are the work reduction and the now-allocation-free re-match.)
const PARALLEL_RESTYLE_THRESHOLD: usize = 512;

/// Per-thread reusable scratch for `restyle_one`, so a parallel subtree restyle
/// allocates ~nothing per node. The allocator (libmalloc) — not locks — was the
/// parallel bottleneck: a sample showed ~2248 allocator samples vs ~189 lock,
/// from ~5 short-lived `Vec`s allocated per node. Reusing them across nodes on a
/// thread (via rayon `for_each_init`) removes that contention.
#[derive(Default)]
struct RestyleScratch {
    candidates: Vec<usize>,
    matched: Vec<usize>,
    prop_ids: Vec<PropertyId<'static>>,
    now_set: Vec<PropertyId<'static>>,
    db_pids: Vec<PropertyId<'static>>,
}

/// Holds parsed CSS rules and applies them to the DOM.
///
/// Matching is driven by two inverted indexes keyed by the *subject*
/// (rightmost) compound of each selector — see [`crate::selectors`]. The rule
/// index lets a node test only the rules whose key it carries; the node index
/// lets a new rule touch only the nodes that could match it. Both replace the
/// former O(rules × nodes) scans with O(candidates).
pub struct Styler {
    rules: boxcar::Vec<ParsedRule>,
    /// Maps each node (by index) to indices of matching rules in `rules`.
    /// Kept in sync with DomTree - a new empty vec is added for each node in style_node.
    matched_rules: boxcar::Vec<boxcar::Vec<usize>>,
    /// Rule index: bucket key → indices of stylesheet rules whose subject
    /// compound carries that key.
    rule_index: DashMap<BucketKey, Vec<usize>, FxBuildHasher>,
    /// Rules whose subject compound has no indexable key (`*`, `[attr]`,
    /// `:hover`, …): tested against every node.
    universal_rules: boxcar::Vec<usize>,
    /// Node index: bucket key → nodes carrying that key. Lets a new rule find
    /// its candidate nodes without scanning the whole tree.
    node_index: DashMap<BucketKey, Vec<NodeId>, FxBuildHasher>,
    /// Every styled node, in id order — the candidate set for a universal rule.
    all_nodes: boxcar::Vec<NodeId>,
    /// Nodes whose `display` has been set by a *confident* rule (class/id/
    /// inline). Until a node's display is confident, its layout shouldn't be
    /// forced — a tentative `display` (a low-confidence UA `div{display:block}`)
    /// would just be re-laid-out once the real value lands, so layout defers.
    confident_display: dashmap::DashSet<NodeId, FxBuildHasher>,
    /// Indices of inline-`style=""` rules (one per node, no selector). They are
    /// applied directly in `style_node` and don't `match()` via the selector
    /// path, so incremental restyle must retain them explicitly rather than drop
    /// them when re-deriving a node's matched set.
    inline_rules: dashmap::DashSet<usize, FxBuildHasher>,
    /// The *current* inline-style rule index for each node. A node can accrue
    /// several inline rules over its lifetime (each `element.style` mutation from
    /// script pushes a fresh one with the full serialized declaration); only the
    /// latest is live. Restyle keeps this one and drops superseded inline rules,
    /// so setting and clearing inline properties both diff correctly.
    current_inline_rule: DashMap<NodeId, usize, FxBuildHasher>,
    /// Set once all stylesheets are parsed and the cascade is final. From then
    /// on every value is confident, so layout for all remaining nodes is forced.
    parse_done: std::sync::atomic::AtomicBool,
    /// Whether any rule seen so far has a combinator selector. A node only needs
    /// re-matching after it gains its parent (`restyle_node`) if some rule's
    /// match depends on ancestors/siblings; when every rule is subject-only, the
    /// `style_node` pass already decided everything and `restyle_node` is a no-op.
    has_combinator_rules: std::sync::atomic::AtomicBool,
    tree: Arc<DomTree>,
    db: Arc<Database>,
    subscriptions: Arc<Subscriptions>,
    /// Connected nodes queued for re-cascade, coalesced across a JS task instead
    /// of re-cascading synchronously on every mutation. Frameworks commit to the
    /// *connected* tree repeatedly (className then attrs then more children),
    /// re-cascading overlapping subtrees each time — on cnn that was ~96k
    /// node-restyles for ~31k nodes (3×). Queuing + flushing once (deduped, and
    /// skipping any node an ancestor in the batch already covers) collapses that
    /// to ~1× per node. Flushed before any layout/style read and at end of the
    /// JS phase. `Mutex` because the styler is shared (`Arc`) with layout threads,
    /// though only the single JS thread ever queues.
    pending_restyle: std::sync::Mutex<Vec<NodeId>>,
    /// Nodes queued for a *self-only* re-cascade (no subtree expansion): a
    /// class/id/attr change the styler proved cannot affect any descendant's
    /// match (see [`Self::class_change_affects_descendants`]). Kept apart from
    /// `pending_restyle` so the flush restyles exactly these nodes, not their
    /// subtrees. On sites that toggle state classes on containers, this is the
    /// difference between re-matching one node and re-matching its whole subtree.
    pending_restyle_self: std::sync::Mutex<Vec<NodeId>>,
    /// Lowercased attribute names any selector references via an `[attr]`
    /// condition (collected as rules are added). An attribute write whose name is
    /// not here — and is not `class`/`id`/`style` — cannot change any selector's
    /// match, so its restyle is skipped (see [`Self::attribute_affects_style`]).
    /// The safe form of incremental matching: no work for a write that provably
    /// can't affect style (the framework `data-`/`aria-*` churn pattern).
    referenced_attrs: dashmap::DashSet<Box<str>, FxBuildHasher>,
    /// Decoded intrinsic size (natural `w`, `h` px) of each raster/SVG `<img>`,
    /// recorded by [`Self::apply_image_intrinsic`]. Kept so the presentational
    /// aspect-ratio/width hints can be *re-applied* after JS runs: framework
    /// hydration re-cascades the SSR'd `<img>` subtree, dropping the zero-spec
    /// hints from the initial load. Re-injected alongside the attribute hints in
    /// [`Self::apply_replaced_size_hints_all`].
    image_intrinsics: DashMap<NodeId, (f32, f32), FxBuildHasher>,
    /// Class names that appear in a *non-subject* (ancestor/sibling) compound of
    /// some combinator rule. Changing such a class on a node can flip a
    /// *descendant/later-sibling's* match, so it needs a subtree re-cascade; a
    /// class absent here only ever gates the subject element itself, so changing
    /// it restyles just that one node. Collected as rules are added.
    descendant_affecting_classes: dashmap::DashSet<Box<str>, FxBuildHasher>,
    /// As [`Self::descendant_affecting_classes`], but for ids.
    descendant_affecting_ids: dashmap::DashSet<Box<str>, FxBuildHasher>,
    /// Set once any rule uses a functional pseudo (`:is/:where/:not/:has`) whose
    /// inner combinators we don't statically analyze. While true, a class/id
    /// change conservatively restyles the whole subtree (the safe default),
    /// disabling the self-only fast path. Zero real sites are all-simple, but the
    /// flag keeps the optimization sound where it can't prove locality.
    has_opaque_combinator_pseudo: std::sync::atomic::AtomicBool,
    /// Current viewport `(width, height)` in CSS px, packed as `(w << 32) | h`.
    /// Drives `@media` gating: a rule nested in `@media` contributes to a node's
    /// cascade only while its query matches this viewport. Updated on resize by
    /// [`Self::reevaluate_media`], which then re-cascades the affected nodes.
    viewport: std::sync::atomic::AtomicU64,
    /// CSS transitions + animations engine: `@keyframes` registry, in-flight
    /// transition/animation state, and the tick that writes interpolated values
    /// into the database's override overlay. See [`crate::animation`].
    animator: crate::animation::Animator,
}

impl Styler {
    /// Create a new Styler with the given tree, database, and subscriptions.
    ///
    /// `viewport` is the initial `(width, height)` in CSS px used to evaluate
    /// `@media` gating for the first cascade; a resize updates it via
    /// [`Self::reevaluate_media`].
    pub fn new(
        tree: Arc<DomTree>,
        db: Arc<Database>,
        subscriptions: Arc<Subscriptions>,
        viewport: (u32, u32),
    ) -> Self {
        let packed = (u64::from(viewport.0) << 32) | u64::from(viewport.1);
        Self {
            rules: boxcar::Vec::new(),
            matched_rules: boxcar::Vec::new(),
            rule_index: DashMap::with_hasher(FxBuildHasher),
            universal_rules: boxcar::Vec::new(),
            node_index: DashMap::with_hasher(FxBuildHasher),
            all_nodes: boxcar::Vec::new(),
            confident_display: dashmap::DashSet::with_hasher(FxBuildHasher),
            inline_rules: dashmap::DashSet::with_hasher(FxBuildHasher),
            current_inline_rule: DashMap::with_hasher(FxBuildHasher),
            parse_done: std::sync::atomic::AtomicBool::new(false),
            has_combinator_rules: std::sync::atomic::AtomicBool::new(false),
            tree,
            db,
            subscriptions,
            pending_restyle: std::sync::Mutex::new(Vec::new()),
            pending_restyle_self: std::sync::Mutex::new(Vec::new()),
            referenced_attrs: dashmap::DashSet::with_hasher(FxBuildHasher),
            image_intrinsics: DashMap::with_hasher(FxBuildHasher),
            descendant_affecting_classes: dashmap::DashSet::with_hasher(FxBuildHasher),
            descendant_affecting_ids: dashmap::DashSet::with_hasher(FxBuildHasher),
            has_opaque_combinator_pseudo: std::sync::atomic::AtomicBool::new(false),
            viewport: std::sync::atomic::AtomicU64::new(packed),
            animator: crate::animation::Animator::default(),
        }
    }

    /// The page's animation/transition engine (`@keyframes` registry + running
    /// state). Exposed for the frame loop (`tick_animations`) and tests.
    #[must_use]
    pub fn animator(&self) -> &crate::animation::Animator {
        &self.animator
    }

    /// Advance the animation clock to `now_ms` (elapsed document time in ms):
    /// recompute every in-flight transition/animation and write the
    /// interpolated values into the database overlay. Returns the tick result —
    /// the caller invalidates layout for the changed/removed properties and
    /// keeps scheduling frames while `active`.
    pub fn tick_animations(&self, now_ms: f64) -> crate::animation::TickResult {
        self.animator.tick(now_ms, &self.db)
    }

    /// The current viewport `(width, height)` in CSS px used for `@media` gating.
    #[must_use]
    pub fn viewport(&self) -> (u32, u32) {
        let packed = self.viewport.load(std::sync::atomic::Ordering::Relaxed);
        #[allow(clippy::cast_possible_truncation)]
        (((packed >> 32) as u32), (packed & 0xFFFF_FFFF) as u32)
    }

    /// Whether stylesheet rule `idx`'s `@media` gate matches the current
    /// viewport. Unconditional rules (no `@media`) are always active. Fast path:
    /// if no `@media` rules have ever been seen, this is a single load + branch.
    #[must_use]
    fn media_active(&self, idx: usize) -> bool {
        let (w, h) = self.viewport();
        self.rules[idx].media_matches(w, h)
    }

    /// Selector-match AND media-gate for rule `idx` against `node`. Every place
    /// that decides whether a stylesheet rule contributes to a node's cascade
    /// funnels through here so `@media` gating is applied uniformly.
    #[must_use]
    fn rule_active(&self, idx: usize, node: NodeId) -> bool {
        self.media_active(idx) && self.rules[idx].matches(node, &self.tree)
    }

    /// Re-evaluate `@media` gating for a new viewport and re-cascade any node
    /// whose set of active rules changes. Called by the app/renderer on resize
    /// *before* laying out at the new size, so the cascade (and thus layout)
    /// reflects the media rules that apply at the new viewport. Zero-cost when
    /// the document has no `@media` rules, and only touches nodes that are
    /// candidates of a media-gated rule whose match actually flipped.
    pub fn reevaluate_media(&self, viewport_width: u32, viewport_height: u32) {
        let old = self.viewport();
        let new = (viewport_width, viewport_height);
        if old == new {
            return;
        }
        // Collect the candidate nodes of every media-gated rule whose match
        // state differs between the old and new viewport. Those are exactly the
        // nodes whose active-rule set can change; re-cascade them.
        let mut affected: Vec<NodeId> = Vec::new();
        for (_idx, rule) in self.rules.iter() {
            let Some(list) = rule.media() else { continue };
            let was = crate::media::media_list_matches(list, old.0, old.1);
            let now = crate::media::media_list_matches(list, new.0, new.1);
            if was == now {
                continue;
            }
            // This rule turns on or off — every node it could match is affected.
            if let ParsedRule::Stylesheet { selectors, .. } = rule {
                let keys = selector_list_keys(selectors, &self.tree.interner);
                for node in self.candidate_nodes(&keys) {
                    affected.push(node);
                }
            }
        }
        // Publish the new viewport before re-cascading so `rule_active` /
        // `cascade_winner` see the new gating.
        let packed = (u64::from(new.0) << 32) | u64::from(new.1);
        self.viewport
            .store(packed, std::sync::atomic::Ordering::Relaxed);
        if affected.is_empty() {
            return;
        }
        affected.sort_unstable_by_key(|n| n.0);
        affected.dedup();
        self.restyle_node_set(&affected);
    }

    /// Queue `node` for a coalesced re-cascade (see [`Self::flush_pending_restyles`]).
    /// The JS DOM path calls this instead of [`Self::restyle_subtree`] for
    /// connected mutations, so a burst of commits to the same nodes collapses to
    /// one restyle pass at the next flush.
    pub fn queue_restyle(&self, node: NodeId) {
        self.pending_restyle
            .lock()
            .expect("pending_restyle lock")
            .push(node);
    }

    /// Queue `node` for a coalesced *self-only* re-cascade (no subtree): used
    /// when the styler proved the mutation can't affect descendants (see
    /// [`Self::class_change_affects_descendants`]).
    pub fn queue_restyle_self(&self, node: NodeId) {
        self.pending_restyle_self
            .lock()
            .expect("pending_restyle_self lock")
            .push(node);
    }

    /// Whether a class/id change on a node must re-cascade its *descendants*
    /// (subtree restyle), or can be confined to the node itself (self restyle).
    ///
    /// A subtree restyle is only needed when a class/id that changed appears in a
    /// *non-subject* (ancestor/sibling) compound of some combinator rule — only
    /// then can toggling it on this node flip a descendant's or later-sibling's
    /// match. `changed` is the set of class/id names that were added *or* removed
    /// by the mutation (the caller diffs old vs new). If none of them gate a
    /// related element — the overwhelmingly common case, where a component toggles
    /// a state class only its own rules key on — the descendants are unaffected
    /// and re-matching them would be wasted work. Falls back to `true` (safe) when
    /// any rule uses a functional pseudo we don't statically analyze.
    ///
    /// Correctness rests entirely on the collection in `add_rule`: every class/id
    /// that could gate another element via a combinator is recorded, so a `false`
    /// here provably means no other element's match depends on `changed`.
    #[must_use]
    pub fn class_change_affects_descendants(&self, changed: &[&str]) -> bool {
        if self
            .has_opaque_combinator_pseudo
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return true;
        }
        changed.iter().any(|name| {
            self.descendant_affecting_classes.contains(*name)
                || self.descendant_affecting_ids.contains(*name)
        })
    }

    /// Whether writing attribute `name` could change any selector's match (and
    /// so needs a re-cascade). `class`/`id` drive the bucket index and `style`
    /// the inline cascade, so they always do; any other attribute matters only
    /// if some selector references it via `[attr]` (incl. UA rules like
    /// `[hidden]`). A write to an attribute no rule mentions — the common
    /// `data-`/`aria-*` framework churn — is skipped. Presentational attributes
    /// (`width`/`colspan`/…) aren't re-applied by the JS restyle path anyway, so
    /// skipping them is behavior-preserving.
    pub fn attribute_affects_style(&self, name: &str) -> bool {
        if name.eq_ignore_ascii_case("class")
            || name.eq_ignore_ascii_case("id")
            || name.eq_ignore_ascii_case("style")
        {
            return true;
        }
        if name.bytes().any(|b| b.is_ascii_uppercase()) {
            self.referenced_attrs
                .contains(name.to_ascii_lowercase().as_str())
        } else {
            self.referenced_attrs.contains(name)
        }
    }

    /// Re-cascade everything queued since the last flush, deduplicated: each node
    /// once, and skipping any node whose ancestor is also queued (restyling the
    /// ancestor's subtree already covers it). Called before any layout/style read
    /// and at the end of the JS phase, so reads always see current style.
    pub fn flush_pending_restyles(&self) {
        let queued = {
            let mut guard = self.pending_restyle.lock().expect("pending_restyle lock");
            std::mem::take(&mut *guard)
        };
        let self_only = {
            let mut guard = self
                .pending_restyle_self
                .lock()
                .expect("pending_restyle_self lock");
            std::mem::take(&mut *guard)
        };
        if queued.is_empty() && self_only.is_empty() {
            return;
        }
        // Gather the union of all non-ancestor-covered queued subtrees into one
        // node list, then re-cascade it in a SINGLE (parallelizable) pass — a
        // whole JS task's mutations restyle together rather than as many small
        // serial subtree calls that never reach the parallel threshold.
        let mut all = Vec::new();
        if !queued.is_empty() {
            let mut queued = queued;
            // Dedup exact duplicates (same node mutated several times this batch).
            queued.sort_unstable_by_key(|n| n.0);
            queued.dedup();
            let pending: rustc_hash::FxHashSet<NodeId> = queued.iter().copied().collect();
            for &node in &queued {
                if !self.has_pending_ancestor(node, &pending) {
                    self.collect_subtree_nodes(node, &mut all);
                }
            }
        }
        // Self-only nodes: add just the node itself (no subtree). A node here that
        // is already covered by a subtree above is harmlessly deduped out below.
        all.extend_from_slice(&self_only);
        // Subtrees can overlap (a queued node under another non-covered root via
        // a gap in the ancestor walk); dedup so each node restyles once.
        all.sort_unstable_by_key(|n| n.0);
        all.dedup();
        self.restyle_node_set(&all);
    }

    /// Whether any ancestor of `node` is in `pending` (bounded walk to root).
    fn has_pending_ancestor(&self, node: NodeId, pending: &rustc_hash::FxHashSet<NodeId>) -> bool {
        let mut cursor = self.tree.parent(node);
        let mut guard = self.tree.nodes.count() + 1;
        while let Some(current) = cursor {
            if pending.contains(&current) {
                return true;
            }
            if guard == 0 {
                break;
            }
            guard -= 1;
            cursor = self.tree.parent(current);
        }
        false
    }

    /// Whether `node`'s layout may be forced yet: true once its `display` is
    /// confidently known (a class/id/inline rule set it) or once parsing is
    /// complete. Layout subscribers gate on this to avoid relayout churn on
    /// tentative values.
    pub fn is_layout_ready(&self, node: NodeId) -> bool {
        self.parse_done.load(std::sync::atomic::Ordering::Acquire)
            || self.confident_display.contains(&node)
    }

    /// Diagnostic: dump every matched rule that declares `prop_name` for `node`,
    /// with the rule's specificity and the declared value. Reveals whether a
    /// rule (e.g. `display:inline-flex`) MATCHED at all, and which value won.
    /// Also reports the total rule-table size (a small count means a stylesheet
    /// was dropped during fetch/parse).
    pub fn debug_prop_rules(&self, node: NodeId, prop_name: &str) -> String {
        use lightningcss::traits::ToCss;
        let mut out = format!("(rules_total={}) ", self.rules.count());
        let Some(node_rules) = self.matched_rules.get(node.0 as usize) else {
            return out + "<no matched_rules slot>";
        };
        for (_, &idx) in node_rules.iter() {
            let rule = &self.rules[idx];
            let props = rule.properties();
            for p in props.normal.iter().chain(props.important.iter()) {
                let pid = format!("{:?}", p.property_id());
                if pid.to_ascii_lowercase().contains(&prop_name.to_ascii_lowercase()) {
                    let val = p
                        .value_to_css_string(lightningcss::printer::PrinterOptions::default())
                        .unwrap_or_default();
                    out.push_str(&format!("[spec={:?} {pid}={val}] ", rule.specificity()));
                }
            }
        }
        out
    }

    /// The bucket keys a node carries: its tag (lowercased), each class, its id.
    fn node_bucket_keys(&self, node: NodeId) -> SmallVec<[BucketKey; 4]> {
        let mut keys = SmallVec::new();
        let NodeData::Element { tag, .. } = &self.tree.nodes[node.0 as usize] else {
            return keys;
        };
        let interner = &self.tree.interner;
        // Tag bucket: HTML tags are interned lowercased on creation, so the
        // node's tag `Spur` is already the lowercased key — reuse it with no
        // allocation. A rare mixed-case stored tag is lowercased + interned.
        let tag_str = interner.resolve(tag);
        let tag_key = if tag_str.bytes().any(|b| b.is_ascii_uppercase()) {
            interner.get_or_intern(tag_str.to_ascii_lowercase())
        } else {
            *tag
        };
        keys.push(BucketKey::Tag(tag_key));
        // Class/id keys: intern to the symbol. `get_or_intern` is allocation-free
        // once the string is interned (the steady state on the hot restyle path —
        // rules interned their classes at parse), and only allocates on a class's
        // first-ever sighting. It must be intern, not `get`: nodes are indexed
        // (`index_node_with_keys`) *before* author CSS is parsed, so a node has to
        // be bucketed under every class it carries — not just ones already seen —
        // for a later-added rule to find it via `node_index`. Read through the
        // override-aware borrow so a post-parse `set_class` surfaces.
        let tree = &self.tree;
        tree.with_node_attribute(node, "class", |classes| {
            for c in classes.split_whitespace() {
                keys.push(BucketKey::Class(interner.get_or_intern(c)));
            }
        });
        tree.with_node_attribute(node, "id", |id| {
            keys.push(BucketKey::Id(interner.get_or_intern(id)));
        });
        keys
    }

    /// Record a node in the node index (for rule→node candidate lookup).
    /// Record a node in the node index under each of its bucket keys (reused
    /// from the `style_node` hot path so they're built once for indexing +
    /// candidate lookup rather than recomputed with fresh string allocs).
    fn index_node_with_keys(&self, node: NodeId, keys: &[BucketKey]) {
        self.all_nodes.push(node);
        for key in keys {
            self.node_index.entry(key.clone()).or_default().push(node);
        }
    }

    /// Record a rule in the rule index under each of its selectors' keys.
    fn index_rule(&self, rule_idx: usize, keys: &[Option<BucketKey>]) {
        for key in keys {
            match key {
                Some(k) => {
                    self.rule_index.entry(k.clone()).or_default().push(rule_idx);
                }
                None => {
                    self.universal_rules.push(rule_idx);
                }
            }
        }
    }

    /// Candidate rule indices for a node: rules keyed by the node's tag/class/id
    /// plus the universal bucket, in ascending (source) order, deduplicated.
    fn candidate_rules(&self, node: NodeId) -> Vec<usize> {
        let keys = self.node_bucket_keys(node);
        self.candidate_rules_from_keys(&keys)
    }

    /// As [`Self::candidate_rules`], but reusing already-computed bucket keys.
    fn candidate_rules_from_keys(&self, keys: &[BucketKey]) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        for key in keys {
            if let Some(bucket) = self.rule_index.get(key) {
                out.extend(bucket.iter().copied());
            }
        }
        for (_, &idx) in self.universal_rules.iter() {
            out.push(idx);
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Allocation-reusing variant of [`Self::candidate_rules`]: fills `out`
    /// (cleared first) with the node's candidate rule indices. The hot restyle
    /// path calls this with a per-thread buffer so a parallel subtree restyle
    /// doesn't allocate a fresh `Vec` per node.
    fn candidate_rules_into(&self, node: NodeId, out: &mut Vec<usize>) {
        let keys = self.node_bucket_keys(node);
        out.clear();
        for key in &keys {
            if let Some(bucket) = self.rule_index.get(key) {
                out.extend(bucket.iter().copied());
            }
        }
        for (_, &idx) in self.universal_rules.iter() {
            out.push(idx);
        }
        out.sort_unstable();
        out.dedup();
    }

    /// Candidate nodes for a rule with the given per-selector keys: nodes
    /// carrying any of the keys (or all nodes if any selector is universal).
    fn candidate_nodes(&self, keys: &[Option<BucketKey>]) -> Vec<NodeId> {
        if keys.iter().any(Option::is_none) {
            return self.all_nodes.iter().map(|(_, &n)| n).collect();
        }
        let mut out: Vec<NodeId> = Vec::new();
        for key in keys.iter().flatten() {
            if let Some(bucket) = self.node_index.get(key) {
                out.extend(bucket.iter().copied());
            }
        }
        out.sort_unstable_by_key(|n| n.0);
        out.dedup();
        out
    }

    /// Apply a winning property: write it to the database and only broadcast
    /// to layout subscribers if the stored value actually changed. The Styler
    /// has already resolved the cascade, so the value passed here is the
    /// authoritative winner — stored with `INLINE` specificity so it always
    /// overwrites. `set_property` returns `false` when the value is unchanged
    /// (or unclassified), letting us skip the expensive incremental relayout.
    fn notify_if_changed(&self, node: NodeId, property: &Property<'static>) {
        // Transition trigger: once the cascade is final (post-parse dynamic
        // changes only), capture the outgoing computed value of an animatable
        // property BEFORE overwriting it, so a covering `transition-*` config
        // can interpolate from it. Cheap gate: never reads for non-animatable
        // properties or during initial parse.
        let prop_id = property.property_id();
        let old = if self.parse_done.load(std::sync::atomic::Ordering::Acquire)
            && crate::animation::is_animatable(&prop_id)
        {
            self.db.get_property_base(node, &prop_id)
        } else {
            None
        };
        if self
            .db
            .set_property(node, property.clone(), Specificity::INLINE)
        {
            if let Some(old_value) = old {
                self.animator
                    .maybe_start_transition(node, &old_value, property, &self.db);
            }
            // Register/rebuild animations when `animation-*` longhands land.
            self.animator.observe_property(node, property, &self.db);
            self.subscriptions.notify_property(node, property);
        }
    }

    /// Add a stylesheet rule and apply it to its candidate nodes.
    ///
    /// The rule is indexed by its subject-compound key(s); only nodes carrying
    /// one of those keys (or every node, for a universal selector) are tested.
    pub fn add_rule(&self, rule: ParsedRule) {
        // `@keyframes` rules feed the animator's registry, not the cascade:
        // they never match a node and carry no cascading declarations.
        if let ParsedRule::Keyframes { name, frames } = rule {
            self.animator.add_keyframes(name, frames);
            return;
        }
        let rule_idx = self.rules.count();
        let keys = match &rule {
            ParsedRule::Stylesheet { selectors, .. } => {
                // Record any attribute names this rule's selectors reference, so a
                // JS attribute write can tell whether it could change a match.
                for name in selector_list_attr_names(selectors) {
                    self.referenced_attrs.insert(name.into_boxed_str());
                }
                // Record class/id names that gate a *related* element (appear in
                // an ancestor/sibling compound), so a JS class/id change knows
                // whether it must re-cascade descendants or just the node.
                let mut anc_classes = Vec::new();
                let mut anc_ids = Vec::new();
                let mut functional = false;
                selector_list_descendant_keys(
                    selectors,
                    &mut anc_classes,
                    &mut anc_ids,
                    &mut functional,
                );
                for c in anc_classes {
                    self.descendant_affecting_classes.insert(c.into_boxed_str());
                }
                for i in anc_ids {
                    self.descendant_affecting_ids.insert(i.into_boxed_str());
                }
                if functional {
                    self.has_opaque_combinator_pseudo
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Some(selector_list_keys(selectors, &self.tree.interner))
            }
            ParsedRule::Inline { .. } => None,
            // Handled (and returned) above; never stored in the rule table.
            ParsedRule::Keyframes { .. } => unreachable!("keyframes intercepted above"),
        };
        self.rules.push(rule);

        // Track whether any combinator rule exists, so `restyle_node` can skip
        // the post-parent re-match when no rule depends on ancestors/siblings.
        if self.rules[rule_idx].has_combinator() {
            self.has_combinator_rules
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }

        let Some(keys) = keys else {
            // Inline rules target a specific node and are applied directly in
            // `style_node`; they are never added through this path.
            return;
        };
        self.index_rule(rule_idx, &keys);

        // Match the rule against its candidate nodes. Each candidate is tested
        // independently — `matches` reads only the immutable rule/DOM tables,
        // and `apply_rule` touches only that node's own `matched_rules` entry
        // and its own (now concurrency-safe) DB rows — so for rules with many
        // candidates (a common class, the universal bucket) the loop fans out
        // across rayon. The per-node results are independent of order, so the
        // final matched set and cascade are identical to the serial loop.
        //
        // Selector matching inside `add_rule` is the dominant cost of loading a
        // page with a real stylesheet (each rule × its candidates), so this is
        // where the parallelism pays.
        let candidates = self.candidate_nodes(&keys);
        if candidates.len() >= PARALLEL_MATCH_THRESHOLD {
            use rayon::prelude::*;
            candidates.into_par_iter().for_each(|node_id| {
                if self.rule_active(rule_idx, node_id) {
                    self.apply_rule(node_id, rule_idx);
                }
            });
        } else {
            for node_id in candidates {
                if self.rule_active(rule_idx, node_id) {
                    self.apply_rule(node_id, rule_idx);
                }
            }
        }
    }

    /// Register a freshly-created node for styling *without* running the cascade:
    /// allocate its `matched_rules` slot and add it to the node index, but defer
    /// selector matching until the node is connected and a `restyle_subtree`
    /// runs over it.
    ///
    /// The JS DOM-build path creates many nodes detached and attaches whole
    /// subtrees at once. Matching at creation time is thrown away by the
    /// re-match on attach (descendant/sibling combinators need the ancestor
    /// context the node doesn't have yet), so doing it here is pure waste — on
    /// real pages it doubled the per-node match count. Registering (index only)
    /// keeps the node discoverable by later-added rules while letting the first
    /// connected restyle do the one and only cascade. Mirrors how a browser
    /// styles elements when they enter the document, not at creation.
    pub fn register_node(&self, node_id: NodeId) {
        while self.matched_rules.count() <= node_id.0 as usize {
            self.matched_rules.push(boxcar::Vec::new());
        }
        let keys = self.node_bucket_keys(node_id);
        self.index_node_with_keys(node_id, &keys);
    }

    /// Apply matching rules to a newly added node, including its inline styles.
    /// Called during CreateNode — the node may not have a parent yet.
    pub fn style_node(&self, node_id: NodeId) {
        let timer = prof::on().then(std::time::Instant::now);
        // Ensure storage exists for this node.
        while self.matched_rules.count() <= node_id.0 as usize {
            self.matched_rules.push(boxcar::Vec::new());
        }
        // Build the node's bucket keys once and reuse them for both indexing and
        // candidate lookup (each previously rebuilt them + their string allocs).
        let keys = self.node_bucket_keys(node_id);
        self.index_node_with_keys(node_id, &keys);

        // Apply candidate stylesheet rules in source order.
        for idx in self.candidate_rules_from_keys(&keys) {
            if self.rule_active(idx, node_id) {
                self.apply_rule(node_id, idx);
            }
        }

        // Presentational hints (e.g. <img width=…>) cascade below author rules.
        self.apply_dimension_hints(node_id);

        // Parse and add inline styles as a rule (applied directly to this node).
        if let Some(rule) = parse_inline_styles(node_id, &self.tree) {
            let rule_idx = self.rules.count();
            self.rules.push(rule);
            self.inline_rules.insert(rule_idx);
            self.current_inline_rule.insert(node_id, rule_idx);
            self.apply_rule(node_id, rule_idx);
        }
        if let Some(timer) = timer {
            prof::record(timer.elapsed().as_nanos() as u64, 1);
        }
    }

    /// Generate `::before` / `::after` boxes (CSS generated content).
    ///
    /// For each element matching a `::before`/`::after` rule whose cascaded
    /// `content` resolves to a string (not `none`/`normal`, and not an
    /// unsupported `url()`/`counter()`/`attr()`), synthesize an anonymous inline
    /// element — tag `::before`/`::after`, a marker that matches no selector and
    /// (carrying no `display`) defaults to `display:inline` — holding the content
    /// text, inserted as the element's first/last child and styled with the
    /// pseudo rule's declarations. Inheritance (color/font) flows from the
    /// originating element automatically, since the pseudo is a real child.
    ///
    /// Run ONCE after the cascade has flushed and before layout. Chrome exposes
    /// no pseudo node through `childNodes`, so the synthetic nodes are excluded
    /// from the test serialization — the verified behavior is that generated
    /// content correctly occupies space and shifts the surrounding real content.
    pub fn inject_pseudo_elements(&self) {
        // Collect the (usually few) `::before`/`::after` rules ONCE via a
        // node-free scan of the rule list. Most pages have none → return before
        // touching any node; the rest test only these rules per element instead
        // of re-gathering and scanning every element's full candidate-rule set
        // (which was O(elements × all-matching-rules) — seconds on a big page
        // with a large stylesheet like Wikipedia).
        // Rule-centric (like `add_rule`): for each generated-content rule, test
        // only its candidate elements (those carrying the rule's subject bucket
        // key), not every element. This is O(Σ candidates) rather than
        // O(elements × pseudo-rules) — the latter cost seconds on a large page
        // with many `::before`/`::after` rules (e.g. Wikipedia's skin).
        //
        // Collect, per (origin, kind), the matching pseudo-rule indices.
        let mut hits: HashMap<(NodeId, PseudoKind), Vec<usize>> = HashMap::new();
        for idx in 0..self.rules.count() {
            let ParsedRule::Stylesheet { selectors, .. } = &self.rules[idx] else {
                continue;
            };
            if !selectors
                .0
                .iter()
                .any(|s| selector_pseudo_kind(s).is_some())
            {
                continue;
            }
            let keys = selector_list_keys(selectors, &self.tree.interner);
            for node in self.candidate_nodes(&keys) {
                for sel in &selectors.0 {
                    if let Some(kind) = matches_pseudo(&self.tree, node, sel) {
                        hits.entry((node, kind)).or_default().push(idx);
                    }
                }
            }
        }
        if hits.is_empty() {
            return;
        }

        for ((node, kind), mut rule_idxs) in hits {
            rule_idxs.sort_unstable();
            rule_idxs.dedup();
            if let Some((decls, content)) = self.cascade_pseudo(&rule_idxs) {
                self.create_pseudo(node, kind, &decls, &content);
            }
        }
    }

    /// Cascade every rule matching `node`'s `kind` pseudo-element and return its
    /// `(winning declarations sans content, content string)`, or `None` when no
    /// rule matches or `content` is absent / `none` / `normal` / unsupported (all
    /// of which generate no box).
    fn cascade_pseudo(&self, rule_idxs: &[usize]) -> Option<(Vec<Property<'static>>, String)> {
        // `rule_idxs` are the pseudo rules already known to match this
        // (origin, kind). Cascade them by (specificity, source order).
        let mut matched: Vec<(Specificity, usize)> = rule_idxs
            .iter()
            .map(|&idx| (self.rules[idx].specificity(), idx))
            .collect();
        if matched.is_empty() {
            return None;
        }
        // Ascending cascade order so a later/higher rule overwrites an earlier.
        matched.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

        let mut winning: Vec<Property<'static>> = Vec::new();
        let mut content: Option<String> = None;
        // Normal declarations first, then important (important always wins).
        for important in [false, true] {
            for (_, idx) in &matched {
                let props = self.rules[*idx].properties();
                let list = if important {
                    &props.important
                } else {
                    &props.normal
                };
                for prop in list {
                    if is_content_property(prop) {
                        // Re-evaluate content at this cascade step: a higher rule
                        // setting `content:none` correctly suppresses the box.
                        content = extract_content_string(prop);
                        continue;
                    }
                    let id = prop.property_id();
                    winning.retain(|q| q.property_id() != id);
                    winning.push(prop.clone());
                }
            }
        }
        Some((winning, content?))
    }

    /// Create one synthetic pseudo-element box for `origin` and notify layout.
    fn create_pseudo(
        &self,
        origin: NodeId,
        kind: PseudoKind,
        decls: &[Property<'static>],
        content: &str,
    ) {
        let tag_name = match kind {
            PseudoKind::Before => "::before",
            PseudoKind::After => "::after",
        };
        let tag = self.tree.interner.get_or_intern(tag_name);
        let pseudo =
            self.tree
                .apply_update(rewrite_html::DomUpdate::CreateNode(NodeData::Element {
                    tag,
                    attributes: HashMap::new(),
                }));
        self.ensure_matched_slot(pseudo);

        // The generated text is a real child so it measures with the pseudo's
        // (inherited) font. An empty string still makes a box, just no text.
        let text_node = if content.is_empty() {
            None
        } else {
            let t = self
                .tree
                .apply_update(rewrite_html::DomUpdate::CreateNode(NodeData::Text(
                    content.into(),
                )));
            self.ensure_matched_slot(t);
            self.tree.insert_before(pseudo, t, None);
            Some(t)
        };

        for prop in decls {
            self.db
                .set_property(pseudo, prop.clone(), Specificity::INLINE);
        }

        // ::before → DOM-first child (insert before the current first child);
        // ::after → DOM-last child (append).
        let reference = match kind {
            PseudoKind::Before => self.tree.children(origin).last(),
            PseudoKind::After => None,
        };
        self.tree.insert_before(origin, pseudo, reference);

        self.subscriptions
            .notify_dom(rewrite_core::DomBroadcast::CreateNode {
                node: pseudo,
                parent: origin,
            });
        if let Some(t) = text_node {
            self.subscriptions
                .notify_dom(rewrite_core::DomBroadcast::CreateNode {
                    node: t,
                    parent: pseudo,
                });
        }
    }

    /// Apply HTML presentational size hints: `width`/`height` attributes on
    /// replaced elements (`<img>`, `<canvas>`, `<video>`, …) map to `width`/
    /// `height` properties at zero specificity, so any author CSS overrides them.
    /// This gives replaced elements an intrinsic box size without an image
    /// decoder. (Written directly to the DB; a later explicit `restyle_subtree`
    /// of the element would drop the hint — acceptable for static content.)
    /// Apply HTML presentational size hints to a replaced element.
    ///
    /// `notify` controls whether each set property is broadcast to subscribers
    /// (layout). During initial styling the following `finalize` lays everything
    /// out, so `false` is enough; for the post-JS rescan (`apply_replaced_size_hints_all`)
    /// the element already has a (wrong, e.g. 0) cached box, so `true` invalidates
    /// it. Returns whether this node is a replaced element (so callers can skip
    /// the rest).
    fn apply_dimension_hints(&self, node_id: NodeId) {
        self.apply_dimension_hints_inner(node_id, false);
    }

    /// Rescan every element and (re)apply replaced-element size hints, notifying
    /// layout. JS-created `<img>`/`<svg>` set their `width`/`height`/`viewBox`
    /// *after* the node is styled, so the parse-time hint pass missed them; this
    /// runs once after JS quiesces. A `finalize` must follow (the caller's).
    pub fn apply_replaced_size_hints_all(&self) {
        for n in 0..self.tree.nodes.count() as u32 {
            self.apply_dimension_hints_inner(NodeId(n), true);
        }
        // Re-apply decoded `<img>` intrinsics (aspect-ratio / natural width): JS
        // hydration re-cascaded the SSR'd image subtrees between the initial load
        // (when these were first injected) and now, dropping the zero-spec hints.
        // Snapshot the keys first — `apply_image_intrinsic` re-inserts into the
        // same map.
        let recorded: Vec<(NodeId, f32, f32)> = self
            .image_intrinsics
            .iter()
            .map(|e| (*e.key(), e.value().0, e.value().1))
            .collect();
        for (node, w, h) in recorded {
            self.apply_image_intrinsic(node, w, h, true);
        }
    }

    fn apply_dimension_hints_inner(&self, node_id: NodeId, notify: bool) {
        let Some(NodeData::Element { tag, .. }) = self.tree.nodes.get(node_id.0 as usize) else {
            return;
        };
        let tag = self.tree.interner.resolve(tag);
        if !matches!(
            tag,
            "img" | "canvas" | "video" | "embed" | "iframe" | "object" | "svg"
        ) {
            return;
        }
        // Set a presentational hint at ZERO specificity, optionally broadcasting
        // the change to layout (see `notify` on the wrapper above).
        let set = |node: NodeId, prop: Property<'static>| {
            if self.db.set_property(node, prop.clone(), Specificity::ZERO) && notify {
                self.subscriptions.notify_property(node, &prop);
            }
        };
        let mut has = [false, false];
        let mut dims = [0.0f32, 0.0f32];
        for (i, attr) in ["width", "height"].into_iter().enumerate() {
            if let Some(raw) = self.tree.node_attribute(node_id, attr) {
                if let Some(property) = dimension_property(attr, &raw) {
                    set(node_id, property);
                    has[i] = true;
                }
                if let Ok(v) = raw.trim().trim_end_matches("px").parse::<f32>() {
                    dims[i] = v;
                }
            }
        }
        use lightningcss::properties::size::AspectRatio;
        use lightningcss::values::ratio::Ratio;

        // `<svg>` is a replaced element whose intrinsic ASPECT RATIO can come from
        // its `viewBox` (`min-x min-y width height`) even when no `width`/`height`
        // attribute is set — the ubiquitous icon pattern `<svg viewBox=… >` sized
        // by CSS `height`. Parse it so a single definite dimension derives the
        // other (and a fully-auto svg gets a ratio for the layout's aspect path).
        let view_box: Option<(f32, f32)> = if tag == "svg" {
            self.tree.node_attribute(node_id, "viewBox").and_then(|vb| {
                let nums: Vec<f32> = vb
                    .split([' ', ','])
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| s.parse::<f32>().ok())
                    .collect();
                match nums.as_slice() {
                    [_, _, w, h] if *w > 0.0 && *h > 0.0 => Some((*w, *h)),
                    _ => None,
                }
            })
        } else {
            None
        };

        // Implicit aspect-ratio (CSS Images §5.1): from BOTH dimension attributes
        // (ratio width/height) — the responsive-image pattern — else, for `<svg>`,
        // from the `viewBox`. Specificity ZERO so an author `aspect-ratio` wins.
        let ratio = if has[0] && has[1] && dims[0] > 0.0 && dims[1] > 0.0 {
            Some((dims[0], dims[1]))
        } else {
            view_box
        };
        if let Some((rw, rh)) = ratio {
            set(
                node_id,
                Property::AspectRatio(AspectRatio {
                    auto: true,
                    ratio: Some(Ratio(rw, rh)),
                }),
            );
        }

        if tag == "svg" {
            // UA default: `svg { overflow: hidden }` (the SVG UA stylesheet).
            if let Ok(sheet) = StyleSheet::parse("s{overflow:hidden}", ParserOptions::default()) {
                if let Some(CssRule::Style(rule)) = sheet.rules.0.into_iter().next() {
                    let props: crate::Properties = rule.declarations.into();
                    for prop in props.normal {
                        set(node_id, prop.into_owned());
                    }
                }
            }
            // Spec default intrinsic size 300×150 (CSS Images / SVG sizing) ONLY
            // when there is no intrinsic ratio: with a `viewBox` (or both attrs)
            // the ratio lets a definite/auto dimension drive sizing, so forcing a
            // default would block that derivation (e.g. `height:16` + a 16×16
            // viewBox must give width 16, not 300).
            if ratio.is_none() {
                for (i, (attr, fallback)) in [("width", "300"), ("height", "150")]
                    .into_iter()
                    .enumerate()
                {
                    if !has[i]
                        && let Some(property) = dimension_property(attr, fallback)
                    {
                        set(node_id, property);
                    }
                }
            }
        }
    }

    /// Inject a raster `<img>`'s *decoded* intrinsic size as presentational hints
    /// (CSS Images §5.1), all at zero specificity so any author CSS still wins:
    ///
    /// * the intrinsic **aspect-ratio** (`w / h`) — always, so whichever axis is
    ///   definite (from a CSS length or a dimension attribute) derives the other,
    ///   exactly like a real replaced element (`height:32` → `width = 32×ratio`);
    /// * a definite natural **width** — ONLY when the element has neither a
    ///   `width` nor a `height` attribute, i.e. it is otherwise fully auto-sized.
    ///   With a dimension attribute present, that axis is already fixed and the
    ///   ratio derives the other, so injecting a definite width would wrongly
    ///   pin it to the natural size (a `height:32` logo would render at its full
    ///   source width instead of `32×ratio`).
    ///
    /// Skipped entirely when BOTH dimension attributes are present (the styler's
    /// attribute-hint path already set both sizes and the ratio) or when a
    /// decoded dimension is degenerate.
    ///
    /// `notify` broadcasts each change to layout — pass `true` when a box may
    /// already be cached (post-parse image loads) so it invalidates.
    pub fn apply_image_intrinsic(&self, node: NodeId, w: f32, h: f32, notify: bool) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        // Remember the decoded size so the hints can be re-applied after JS
        // hydration re-cascades this subtree (see field doc + the re-apply in
        // `apply_replaced_size_hints_all`).
        self.image_intrinsics.insert(node, (w, h));
        let has_w = self.tree.node_attribute(node, "width").is_some();
        let has_h = self.tree.node_attribute(node, "height").is_some();
        if has_w && has_h {
            return;
        }
        use lightningcss::properties::size::{AspectRatio, Size};
        use lightningcss::values::length::{LengthPercentage, LengthValue};
        use lightningcss::values::ratio::Ratio;
        let mut props = vec![Property::AspectRatio(AspectRatio {
            auto: true,
            ratio: Some(Ratio(w, h)),
        })];
        // Fully auto (no dimension attribute): give it its natural width; the
        // ratio then yields the natural height. With an attribute present, the
        // fixed axis + ratio already determine both, so we add only the ratio.
        if !has_w && !has_h {
            props.push(Property::Width(Size::LengthPercentage(
                LengthPercentage::Dimension(LengthValue::Px(w)),
            )));
        }
        for prop in props {
            if self.db.set_property(node, prop.clone(), Specificity::ZERO) && notify {
                self.subscriptions.notify_property(node, &prop);
            }
        }
    }

    /// Re-match candidate rules after the node has been placed in the tree.
    /// Called during AppendChild — ancestor-dependent selectors (e.g. `div > p`)
    /// can now match because the node has a parent.
    /// Ensure `node` has a `matched_rules` slot, growing the dense vec with empty
    /// entries. `style_node` grows it for parser-created nodes, but JS can reach
    /// `restyle_node`/`restyle_one` for a node that never went through
    /// `style_node` (a `createTextNode`/fragment node), so the per-node restyle
    /// paths must not assume the slot exists.
    fn ensure_matched_slot(&self, node: NodeId) {
        while self.matched_rules.count() <= node.0 as usize {
            self.matched_rules.push(boxcar::Vec::new());
        }
    }

    pub fn restyle_node(&self, node_id: NodeId) {
        // Subject-only stylesheets (no descendant/child/sibling combinators)
        // are fully resolved by `style_node`; gaining a parent can't newly match
        // anything, so skip the whole second pass (and its candidate rebuild).
        if !self
            .has_combinator_rules
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }

        self.ensure_matched_slot(node_id);
        let node_rules = &self.matched_rules[node_id.0 as usize];

        for idx in self.candidate_rules(node_id) {
            // Skip rules already matched for this node.
            if node_rules.iter().any(|(_, &i)| i == idx) {
                continue;
            }
            if self.rule_active(idx, node_id) {
                self.apply_rule(node_id, idx);
            }
        }
    }

    /// Apply a rule to a node: record the match and notify for winning properties.
    /// Only notifies if the rule is confident (high specificity).
    fn apply_rule(&self, node_id: NodeId, rule_idx: usize) {
        let rule = &self.rules[rule_idx];
        let rule_specificity = rule.specificity();
        let props = rule.properties();
        let node_rules = &self.matched_rules[node_id.0 as usize];
        let is_confident = rule_specificity >= CONFIDENCE_THRESHOLD;

        // Check each normal property - notify if confident and not dominated
        for prop in &props.normal {
            let prop_id = prop.property_id();
            if is_confident && !self.is_dominated(node_rules, &prop_id, rule_specificity, false) {
                self.mark_if_display(node_id, &prop_id);
                self.notify_if_changed(node_id, prop);
            }
        }

        // Check each important property - notify if confident and not dominated
        for prop in &props.important {
            let prop_id = prop.property_id();
            if is_confident && !self.is_dominated(node_rules, &prop_id, rule_specificity, true) {
                self.mark_if_display(node_id, &prop_id);
                self.notify_if_changed(node_id, prop);
            }
        }

        // Record the match
        self.matched_rules[node_id.0 as usize].push(rule_idx);
    }

    /// Mark a node's display as confident before notifying it, so a layout
    /// subscriber processing that notification sees the node as ready.
    fn mark_if_display(&self, node_id: NodeId, prop_id: &PropertyId<'static>) {
        if matches!(prop_id, PropertyId::Display) {
            self.confident_display.insert(node_id);
        }
    }

    /// Check if there's an existing rule with higher specificity for this property.
    fn is_dominated(
        &self,
        node_rules: &boxcar::Vec<usize>,
        prop_id: &PropertyId<'static>,
        specificity: Specificity,
        is_important: bool,
    ) -> bool {
        node_rules.iter().any(|(_, &idx)| {
            let existing = &self.rules[idx];
            let existing_props = existing.properties();
            let existing_spec = existing.specificity();

            if is_important {
                // Important property: only dominated by higher-specificity important
                existing_props.has_important(prop_id)
                    && existing_spec.with_important(true) > specificity.with_important(true)
            } else {
                // Normal property: dominated by higher-specificity normal OR any important
                (existing_props.has_property(prop_id) && existing_spec > specificity)
                    || existing_props.has_important(prop_id)
            }
        })
    }

    /// Check if a property is dominated by a confident rule for this node.
    fn is_dominated_by_confident(
        &self,
        node_rules: &boxcar::Vec<usize>,
        prop_id: &PropertyId<'static>,
        is_important: bool,
    ) -> bool {
        node_rules.iter().any(|(_, &idx)| {
            let existing = &self.rules[idx];
            let existing_props = existing.properties();
            let existing_spec = existing.specificity();

            // Must be confident to dominate
            if existing_spec < CONFIDENCE_THRESHOLD {
                return false;
            }

            if is_important {
                existing_props.has_important(prop_id)
            } else {
                existing_props.has_property(prop_id) || existing_props.has_important(prop_id)
            }
        })
    }

    /// Get a reference to the DOM tree.
    pub fn tree(&self) -> &DomTree {
        &self.tree
    }

    /// Resolve the cascade for a single property on a node.
    ///
    /// Returns the winning (highest-specificity) property from matched rules,
    /// without inheritance or unit resolution. Used internally by `flush()`
    /// and `apply_rule()`.
    fn cascade_winner(
        &self,
        node_id: NodeId,
        prop_id: &PropertyId<'static>,
    ) -> Option<&Property<'static>> {
        let node_rules = &self.matched_rules[node_id.0 as usize];
        let mut winner: Option<&Property<'static>> = None;
        let mut best_spec = Specificity::ZERO;

        for (_, &rule_idx) in node_rules.iter() {
            // A media-gated rule contributes only while its query matches the
            // current viewport (a resize can turn it off without rebuilding
            // `matched_rules`).
            if !self.media_active(rule_idx) {
                continue;
            }
            let rule = &self.rules[rule_idx];
            let spec = rule.specificity();
            let props = rule.properties();

            // Check important properties first (they always win over normal)
            for prop in &props.important {
                if prop.property_id() == *prop_id {
                    let important_spec = spec.with_important(true);
                    if important_spec >= best_spec {
                        winner = Some(prop);
                        best_spec = important_spec;
                    }
                }
            }

            // Check normal properties (only if no important winner yet)
            if !best_spec.important {
                for prop in &props.normal {
                    if prop.property_id() == *prop_id {
                        if spec >= best_spec {
                            winner = Some(prop);
                            best_spec = spec;
                        }
                    }
                }
            }
        }

        winner
    }

    /// Like [`Self::cascade_winner`] but over an explicit matched-rule set rather
    /// than the node's stored (append-only) `matched_rules`. Used by incremental
    /// restyle, which re-derives a node's matched set from scratch.
    fn cascade_winner_over<'rules>(
        &'rules self,
        matched: &[usize],
        prop_id: &PropertyId<'static>,
    ) -> Option<&'rules Property<'static>> {
        let mut winner: Option<&Property<'static>> = None;
        let mut best_spec = Specificity::ZERO;
        for &rule_idx in matched {
            let rule = &self.rules[rule_idx];
            let spec = rule.specificity();
            let props = rule.properties();
            for prop in &props.important {
                if prop.property_id() == *prop_id {
                    let important_spec = spec.with_important(true);
                    if important_spec >= best_spec {
                        winner = Some(prop);
                        best_spec = important_spec;
                    }
                }
            }
            if !best_spec.important {
                for prop in &props.normal {
                    if prop.property_id() == *prop_id && spec >= best_spec {
                        winner = Some(prop);
                        best_spec = spec;
                    }
                }
            }
        }
        winner
    }

    /// Incrementally re-style a node and its whole subtree after a class /
    /// attribute change (the framework "toggle a className" case). For each node
    /// it re-derives the matched-rule set from the current (possibly overridden)
    /// attributes, recomputes the winning value of every property any matched
    /// rule sets, and diffs against the database — notifying a property change
    /// for values that moved and removing (reverting to the inherited / initial
    /// value) properties no longer set by any rule. Those notifications flow
    /// through the existing property-change pipeline into incremental relayout.
    ///
    /// The whole subtree is re-styled because descendant / sibling combinators
    /// (`.a .b`, `.a ~ .b`) mean a class change on one element can change which
    /// rules match its descendants and following siblings.
    pub fn restyle_subtree(&self, node: NodeId) {
        let mut nodes = Vec::new();
        self.collect_subtree_nodes(node, &mut nodes);
        self.restyle_node_set(&nodes);
    }

    /// Append `node` and all its descendants to `out` (pre-order DFS).
    fn collect_subtree_nodes(&self, node: NodeId, out: &mut Vec<NodeId>) {
        let mut stack = vec![node];
        while let Some(current) = stack.pop() {
            out.push(current);
            for child in self.db.dom_children(current) {
                stack.push(child);
            }
        }
    }

    /// Re-cascade a flat set of nodes, in parallel above a threshold. The unit of
    /// parallel work is `restyle_one_into` with per-thread reused scratch, so the
    /// re-match allocates ~nothing (the measured parallel bottleneck was the
    /// allocator, not locks). This is what the coalesced JS flush feeds, so a
    /// whole task's worth of mutations re-cascades in ONE parallel pass rather
    /// than many small serial subtree calls (which never hit the threshold).
    pub fn restyle_node_set(&self, nodes: &[NodeId]) {
        let timer = prof::on().then(std::time::Instant::now);
        let threshold = std::env::var("VALOR_PAR_RESTYLE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(PARALLEL_RESTYLE_THRESHOLD);
        if nodes.len() >= threshold {
            use rayon::prelude::*;
            // Pre-grow matched-rules storage so no worker grows it mid-flight.
            if let Some(max) = nodes.iter().map(|n| n.0 as usize).max() {
                while self.matched_rules.count() <= max {
                    self.matched_rules.push(boxcar::Vec::new());
                }
            }
            nodes
                .par_iter()
                .for_each_init(RestyleScratch::default, |scratch, &n| {
                    self.restyle_one_into(n, scratch);
                });
        } else {
            let mut scratch = RestyleScratch::default();
            for &n in nodes {
                self.restyle_one_into(n, &mut scratch);
            }
        }
        if let Some(timer) = timer {
            prof::record(timer.elapsed().as_nanos() as u64, nodes.len() as u64);
        }
    }

    /// Set or clear a dynamic interaction-state bit (`HOVER`/`ACTIVE`/`FOCUS`)
    /// on a node and re-cascade its subtree so dynamic pseudo-class rules
    /// (`:hover`, `:active`, `:focus`, and descendant combinations like
    /// `.menu:hover .item`) apply or revert. A no-op when the state is unchanged.
    ///
    /// Note: only the node's own subtree is restyled, so sibling-combinator
    /// dynamic rules (`.a:hover + .b`) are not yet covered.
    pub fn set_dynamic_state(&self, node: NodeId, bits: u8, on: bool) {
        if self.tree.set_dynamic_state(node, bits, on) {
            self.restyle_subtree(node);
        }
    }

    /// Convenience: set/clear `:hover` on a node (see [`Self::set_dynamic_state`]).
    pub fn set_hover(&self, node: NodeId, on: bool) {
        self.set_dynamic_state(node, HOVER, on);
    }

    /// Convenience: set/clear `:active` on a node (see [`Self::set_dynamic_state`]).
    pub fn set_active(&self, node: NodeId, on: bool) {
        self.set_dynamic_state(node, ACTIVE, on);
    }

    /// Convenience: set/clear `:focus` on a node (see [`Self::set_dynamic_state`]).
    pub fn set_focus(&self, node: NodeId, on: bool) {
        self.set_dynamic_state(node, FOCUS, on);
    }

    /// Serialize a node's cascaded computed value for the CSS property `name`
    /// (e.g. `display`, `background-color`) to a CSS string, backing
    /// `getComputedStyle`. Returns `None` when `name` is unknown/custom or the
    /// node has no stored value (the caller treats that as the empty string —
    /// matching a property left at its initial value). Note: this is the
    /// *cascaded* value, not a used value, so length-valued layout properties
    /// (e.g. `width`) read as their specified form, not resolved pixels.
    pub fn computed_property_css(&self, node: NodeId, name: &str) -> Option<String> {
        use lightningcss::printer::PrinterOptions;
        let prop_id = PropertyId::from(name).into_owned();
        if matches!(prop_id, PropertyId::Custom(_)) {
            return None;
        }
        let property = self.computed_value(node, &prop_id, name)?;
        property.value_to_css_string(PrinterOptions::default()).ok()
    }

    /// The computed value of `prop_id` on `node`: the DB's resolved value for
    /// layout properties, else the cascade winner recomputed from the node's
    /// matched rules (for paint properties the layout DB does not store), else —
    /// for an inherited property with no own declaration — the nearest
    /// ancestor's value. Backs [`Self::computed_property_css`].
    fn computed_value(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
        name: &str,
    ) -> Option<Property<'static>> {
        if let Some(property) = self.db.get_property(node, prop_id) {
            return Some(property);
        }
        // Paint properties aren't stored in the layout DB — recompute the
        // single-property cascade winner from the node's matched rules.
        if node.0 as usize >= self.matched_rules.count() {
            return None;
        }
        if let Some(property) = self.cascade_winner(node, prop_id) {
            return Some(property.clone());
        }
        if is_inherited_property(name) {
            let mut cursor = self.tree.parent(node);
            let mut guard = self.tree.nodes.count() + 1;
            while let Some(ancestor) = cursor {
                if let Some(property) = self.db.get_property(ancestor, prop_id) {
                    return Some(property);
                }
                if (ancestor.0 as usize) < self.matched_rules.count()
                    && let Some(property) = self.cascade_winner(ancestor, prop_id)
                {
                    return Some(property.clone());
                }
                if guard == 0 {
                    break;
                }
                guard -= 1;
                cursor = self.tree.parent(ancestor);
            }
        }
        None
    }

    /// Replace a node's inline `style` declaration with `css_text` and re-cascade.
    ///
    /// This is the `element.style.* = …` seam for scripting: it parses the full
    /// serialized declaration, registers it as the node's current inline rule
    /// (at inline specificity), and runs the standard single-node restyle diff so
    /// newly-set properties notify and cleared ones are removed. Passing an empty
    /// string clears all inline styles.
    pub fn set_inline_style(&self, node: NodeId, css_text: &str) {
        let options = ParserOptions {
            error_recovery: true,
            ..Default::default()
        };
        let Ok(decls) = DeclarationBlock::parse_string(css_text, options) else {
            return;
        };
        let rule = ParsedRule::Inline {
            node_id: node,
            properties: decls.into(),
        };
        let rule_idx = self.rules.count();
        self.rules.push(rule);
        self.inline_rules.insert(rule_idx);
        self.current_inline_rule.insert(node, rule_idx);

        // Ensure the node has a matched-rules slot, then attach the new inline
        // rule so the restyle diff considers it.
        while self.matched_rules.count() <= node.0 as usize {
            self.matched_rules.push(boxcar::Vec::new());
        }
        self.matched_rules[node.0 as usize].push(rule_idx);

        let timer = prof::on().then(std::time::Instant::now);
        self.restyle_one(node);
        if let Some(timer) = timer {
            prof::record(timer.elapsed().as_nanos() as u64, 1);
        }
    }

    /// Re-style a single node: re-match, re-cascade, diff against the DB. Thin
    /// wrapper that allocates a one-shot scratch; the hot/parallel path calls
    /// [`Self::restyle_one_into`] with a reused per-thread scratch instead.
    fn restyle_one(&self, node: NodeId) {
        let mut scratch = RestyleScratch::default();
        self.restyle_one_into(node, &mut scratch);
    }

    /// Re-style a single node, reusing `s`'s buffers (cleared per call) so the
    /// per-node `Vec` allocations don't dominate a parallel subtree restyle.
    fn restyle_one_into(&self, node: NodeId, s: &mut RestyleScratch) {
        if !matches!(
            self.tree.nodes.get(node.0 as usize),
            Some(NodeData::Element { .. })
        ) {
            return;
        }

        // Re-derive the matched set from current attributes. Start from the
        // stylesheet candidates that match now, then retain any previously
        // matched rule that *still* matches (covers ancestor-dependent matches)
        // plus this node's inline-style rule (which has no selector to match).
        self.candidate_rules_into(node, &mut s.candidates);
        if prof::on() {
            prof::MATCH_ATTEMPTS.fetch_add(
                s.candidates.len() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        s.matched.clear();
        for i in 0..s.candidates.len() {
            let idx = s.candidates[i];
            if self.rule_active(idx, node) {
                s.matched.push(idx);
            }
        }
        self.ensure_matched_slot(node);
        let current_inline = self.current_inline_rule.get(&node).map(|cur| *cur);
        for (_, &idx) in self.matched_rules[node.0 as usize].iter() {
            // Keep an inline rule only if it is this node's *current* one
            // (superseded inline rules from earlier `element.style` writes are
            // dropped); keep a stylesheet rule if it still matches.
            let keep = if self.inline_rules.contains(&idx) {
                current_inline == Some(idx)
            } else {
                self.rule_active(idx, node)
            };
            if keep && !s.matched.contains(&idx) {
                s.matched.push(idx);
            }
        }

        // Every property any matched rule sets.
        s.prop_ids.clear();
        for i in 0..s.matched.len() {
            let props = self.rules[s.matched[i]].properties();
            for prop in props.normal.iter().chain(props.important.iter()) {
                let pid = prop.property_id();
                if !s.prop_ids.contains(&pid) {
                    s.prop_ids.push(pid);
                }
            }
        }

        // Notify the new winner for each; track which props are now set.
        s.now_set.clear();
        for i in 0..s.prop_ids.len() {
            let pid = s.prop_ids[i].clone();
            if let Some(winner) = self.cascade_winner_over(&s.matched, &pid) {
                self.notify_if_changed(node, winner);
                s.now_set.push(pid);
            }
        }

        // Any property still in the DB but no longer won by a rule was set by a
        // rule that no longer matches: remove it (reads revert to the inherited
        // / initial value) and notify so layout that read it recomputes.
        self.db.property_ids_into(node, &mut s.db_pids);
        for i in 0..s.db_pids.len() {
            let pid = s.db_pids[i].clone();
            if !s.now_set.contains(&pid) && self.db.remove_property(node, &pid) {
                // `animation-name` going away cancels the node's animations and
                // drops their overrides (reads revert to the cascade).
                if matches!(pid, PropertyId::AnimationName(..)) {
                    for cleared in self.animator.clear_node_animations(node, &self.db) {
                        self.subscriptions.notify_property_removed(node, &cleared);
                    }
                }
                self.subscriptions.notify_property_removed(node, &pid);
            }
        }

        // Re-resolve any `var()` values for this node (a class/state/inline
        // change may have altered the winning value or a custom property).
        self.resolve_variables_for(node);
    }

    /// Flush all low-confidence rules: resolve the cascade for each property
    /// and notify only the winning value.
    /// Call this after stylesheet parsing is complete.
    ///
    /// Both phases run in parallel across rayon:
    ///
    /// - **Phase 1 (resolve)** is embarrassingly parallel: each node reads only
    ///   its own matched rules and the immutable rule table, with no cross-node
    ///   dependencies (inheritance is resolved later, on demand, during layout).
    ///   It collects each node's winning properties as borrows into the rule
    ///   table (no clones).
    /// - **Phase 2 (apply)** writes the winners to the sparse-tree DB. This is
    ///   now safe to parallelize: the DB is order-independent and concurrency-
    ///   safe (no relationship links to wire up — inheritance walks DOM
    ///   ancestors on read), and each `(node, property)` winner is distinct, so
    ///   the concurrent writes never collide.
    ///
    /// Subscriber notification is done sequentially *after* the parallel writes:
    /// during flush every subscriber is still gated (layout forcing waits for
    /// the `finalize` broadcast), so the per-property notify is effectively a
    /// no-op here — running it serially just avoids pointless contention on the
    /// subscribers' mutex from every rayon worker.
    pub fn flush(&self) {
        use rayon::prelude::*;

        let count = self.matched_rules.count();

        // Style sharing: a node's cascade winners are a pure function of its
        // matched-rule sequence (see `node_winners` — it reads nothing
        // node-specific), so nodes with identical sequences resolve to identical
        // winners. We compute a per-node signature, resolve the cascade ONCE per
        // distinct signature, and reuse it for every node that shares it. On a
        // page of repeated components (a grid of cells, a list, bare divs) this
        // collapses the cascade resolution from O(nodes) to O(distinct-styles).

        // Phase 1a (parallel): each node's signature = its matched rule indices,
        // in stored order (order matters for same-specificity tie-breaks).
        let signatures: Vec<Box<[usize]>> = (0..count)
            .into_par_iter()
            .map(|i| {
                self.matched_rules[i]
                    .iter()
                    .map(|(_, &r)| r)
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            })
            .collect();

        // Phase 1b (sequential, cheap): map each distinct signature to a
        // representative node, and resolve that representative's winners once.
        let mut rep: HashMap<&[usize], NodeId> = HashMap::new();
        for (i, sig) in signatures.iter().enumerate() {
            rep.entry(sig).or_insert(NodeId(i as u32));
        }
        let winners_by_rep: HashMap<NodeId, Vec<&Property<'static>>> = rep
            .values()
            .copied()
            .collect::<Vec<_>>()
            .into_par_iter()
            .map(|node| (node, self.node_winners(node)))
            .collect();

        // Phase 2 (parallel): apply each node's (shared) winners to the DB.
        // Winners equal to their box-model initial (zero margin/padding) are
        // *not* stored: a later read returns the same zero via the sparse
        // default, so skipping keeps the node's box-model group absent — cheaper
        // reads (the sparse-default fast path fires) and less storage — with
        // identical layout/serialization. (A reset `* { margin:0; padding:0 }`
        // otherwise writes a zero to every node.)
        let changed: Vec<(NodeId, &Property<'static>)> = (0..count)
            .into_par_iter()
            .flat_map_iter(|i| {
                let node_id = NodeId(i as u32);
                let rep_node = rep[signatures[i].as_ref()];
                winners_by_rep[&rep_node].iter().map(move |&w| (node_id, w))
            })
            .filter(|&(node_id, winner)| {
                if is_zero_box_default(winner) {
                    return false;
                }
                self.db
                    .set_property(node_id, winner.clone(), Specificity::INLINE)
            })
            .collect();

        // Notify changed properties sequentially (gated no-op during flush).
        // Animation registration also happens here (the parallel apply wrote
        // every `animation-*` longhand already, so the config reads are
        // complete) — applying each animation's t=0 state before finalize, so
        // the initial layout pull sees it.
        for (node_id, winner) in changed {
            self.animator.observe_property(node_id, winner, &self.db);
            self.subscriptions.notify_property(node_id, winner);
        }

        // Substitute `var()` now that the full cascade (incl. custom properties)
        // is known, overwriting any unparsed placeholders with concrete values.
        self.resolve_variables();

        // All stylesheets parsed: the cascade is now final, so every node's
        // layout may be forced.
        self.parse_done
            .store(true, std::sync::atomic::Ordering::Release);
        self.subscriptions.notify_finalize();
    }

    /// Resolve the cascade winners for a single node's low-confidence
    /// properties, returned as borrows into the rule table. The unit of
    /// parallel work in [`Self::flush`]; performs no DB mutation.
    fn node_winners(&self, node_id: NodeId) -> Vec<&Property<'static>> {
        let node_rules = &self.matched_rules[node_id.0 as usize];

        // Single pass over all matched rules: per property, track the cascade
        // winner (highest *effective* specificity — important folded in via the
        // Ord, later rule wins on a tie) and whether any LOW-confidence rule set
        // it. Replaces the old O(props × rules) two-step (collect low-conf prop
        // ids, then re-scan all rules per id via `cascade_winner`).
        let mut winners: HashMap<PropertyId<'static>, (Specificity, &Property<'static>, bool)> =
            HashMap::new();
        for (_, &rule_idx) in node_rules.iter() {
            let rule = &self.rules[rule_idx];
            let spec = rule.specificity();
            let low = spec < CONFIDENCE_THRESHOLD;
            let props = rule.properties();
            for (prop, eff) in props.normal.iter().map(|prop| (prop, spec)).chain(
                props
                    .important
                    .iter()
                    .map(|prop| (prop, spec.with_important(true))),
            ) {
                let entry = winners
                    .entry(prop.property_id())
                    .or_insert((eff, prop, false));
                if eff >= entry.0 {
                    entry.0 = eff;
                    entry.1 = prop;
                }
                entry.2 |= low;
            }
        }

        // Flush only owns properties a low-confidence rule set; confident rules
        // already notified during parse (and re-notifying is a no-op anyway).
        winners
            .into_values()
            .filter_map(|(_, prop, low)| low.then_some(prop))
            .collect()
    }

    /// Resolve `var()` references across the whole tree, after the main cascade.
    ///
    /// Custom properties aren't stored in the database (they have no layout
    /// group), so any winning declaration whose value still contains `var()`
    /// arrives here as an [`Property::Unparsed`]. For each such node we build its
    /// cascaded custom-property map (own declarations plus inherited ones, via a
    /// DOM-ancestor walk), substitute, and store the concrete result — expanding
    /// shorthands as needed. Embarrassingly parallel: each node reads only the
    /// immutable rule tables and writes its own concurrency-safe DB rows.
    pub fn resolve_variables(&self) {
        use rayon::prelude::*;
        let count = self.matched_rules.count();
        (0..count)
            .into_par_iter()
            .for_each(|i| self.resolve_variables_for(NodeId(i as u32)));
    }

    /// Resolve `var()` in a single node's winning declarations (see
    /// [`Self::resolve_variables`]). A no-op for nodes with no `var()` values.
    fn resolve_variables_for(&self, node: NodeId) {
        if !matches!(
            self.tree.nodes.get(node.0 as usize),
            Some(NodeData::Element { .. })
        ) {
            return;
        }

        // Distinct property ids that have an unparsed (`var()`-bearing)
        // declaration among this node's matched rules.
        let node_rules = &self.matched_rules[node.0 as usize];
        let mut unparsed_ids: Vec<PropertyId<'static>> = Vec::new();
        for (_, &rule_idx) in node_rules.iter() {
            let props = self.rules[rule_idx].properties();
            for prop in props.normal.iter().chain(props.important.iter()) {
                if matches!(prop, Property::Unparsed(_)) {
                    let prop_id = prop.property_id();
                    if !unparsed_ids.contains(&prop_id) {
                        unparsed_ids.push(prop_id);
                    }
                }
            }
        }
        if unparsed_ids.is_empty() {
            return;
        }

        // The node's resolved custom properties (own + inherited). Borrowed into
        // the `&str -> TokenList` shape `substitute_variables` expects.
        let custom = self.custom_property_map(node);
        let vars: HashMap<&str, TokenList<'static>> = custom
            .iter()
            .map(|(name, tokens)| (name.as_str(), tokens.clone()))
            .collect();

        for prop_id in unparsed_ids {
            // Only resolve when the unparsed value actually wins the cascade for
            // this property (a concrete higher-specificity value would win
            // instead, and is already stored).
            let Some(Property::Unparsed(unparsed)) = self.cascade_winner(node, &prop_id) else {
                continue;
            };
            let Ok(resolved) = unparsed.clone().substitute_variables(&vars) else {
                continue;
            };
            // Substitution that resolved nothing (undefined var, no fallback)
            // stays unparsed — leave it unset so reads fall back to inherit/initial.
            if matches!(resolved, Property::Unparsed(_)) {
                continue;
            }
            self.store_resolved(node, resolved);
        }
    }

    /// Store a resolved property, expanding a shorthand into its longhands (the
    /// database is keyed by longhand), and notify any change.
    fn store_resolved(&self, node: NodeId, property: Property<'static>) {
        if let Some(longhands) = property.property_id().longhands() {
            for longhand_id in &longhands {
                if let Some(longhand) = property.longhand(longhand_id) {
                    self.notify_if_changed(node, &longhand.into_owned());
                }
            }
        } else {
            self.notify_if_changed(node, &property);
        }
    }

    /// Build a node's cascaded custom-property map: each `--name` mapped to its
    /// winning token list, resolved up the DOM (custom properties inherit, so the
    /// nearest ancestor that sets a name wins). Keys include the leading `--`.
    fn custom_property_map(&self, node: NodeId) -> HashMap<String, TokenList<'static>> {
        let mut map: HashMap<String, TokenList<'static>> = HashMap::new();
        let mut current = Some(node);
        while let Some(ancestor) = current {
            // Winning value of each custom property declared on this ancestor,
            // by effective specificity (later rule wins on a tie).
            let mut best: HashMap<String, (Specificity, &TokenList<'static>)> = HashMap::new();
            if let Some(rules) = self.matched_rules.get(ancestor.0 as usize) {
                for (_, &rule_idx) in rules.iter() {
                    let rule = &self.rules[rule_idx];
                    let spec = rule.specificity();
                    let props = rule.properties();
                    let scored = props.normal.iter().map(|prop| (prop, spec)).chain(
                        props
                            .important
                            .iter()
                            .map(|prop| (prop, spec.with_important(true))),
                    );
                    for (prop, eff) in scored {
                        let Property::Custom(custom) = prop else {
                            continue;
                        };
                        let name = custom.name.as_ref();
                        if !name.starts_with("--") {
                            continue; // skip unknown (non-dashed) names
                        }
                        match best.get(name) {
                            Some((existing, _)) if eff < *existing => {}
                            _ => {
                                best.insert(name.to_owned(), (eff, &custom.value));
                            }
                        }
                    }
                }
            }
            // Nearer ancestors are visited first, so only insert names not yet seen.
            for (name, (_, tokens)) in best {
                map.entry(name).or_insert_with(|| tokens.clone());
            }
            current = self.db.dom_parent(ancestor);
        }
        map
    }
}

/// Whether `property` is a box-model margin/padding equal to its initial value
/// (zero in any unit, or `0%`). Such a value need not be stored: reads fall back
/// to the same zero default. `auto`/`calc()` are never treated as zero.
fn is_zero_box_default(property: &Property<'static>) -> bool {
    use lightningcss::values::length::LengthPercentageOrAuto as Lpa;
    use lightningcss::values::length::LengthValue;
    use lightningcss::values::percentage::DimensionPercentage;

    fn length_value_is_zero(lv: &LengthValue) -> bool {
        use LengthValue::{Cm, Em, In, Lh, Mm, Pc, Pt, Px, Q, Rem, Rlh};
        // A zero length is 0px in every unit. Listed units cover authored
        // zeros (notably unitless `0`, which parses to `Px(0.0)`); other,
        // rarer units conservatively fall through to `false` (still correct,
        // just not skipped).
        matches!(
            lv,
            Px(v) | In(v) | Cm(v) | Mm(v) | Q(v) | Pt(v) | Pc(v) | Em(v) | Rem(v) | Lh(v) | Rlh(v)
            if *v == 0.0
        )
    }

    fn lpa_is_zero(v: &Lpa) -> bool {
        match v {
            Lpa::Auto => false,
            Lpa::LengthPercentage(lp) => match lp {
                DimensionPercentage::Dimension(lv) => length_value_is_zero(lv),
                DimensionPercentage::Percentage(p) => p.0 == 0.0,
                DimensionPercentage::Calc(_) => false,
            },
        }
    }

    match property {
        Property::MarginTop(v)
        | Property::MarginRight(v)
        | Property::MarginBottom(v)
        | Property::MarginLeft(v)
        | Property::PaddingTop(v)
        | Property::PaddingRight(v)
        | Property::PaddingBottom(v)
        | Property::PaddingLeft(v) => lpa_is_zero(v),
        _ => false,
    }
}

/// Build a `width`/`height` `Property` from an HTML dimension attribute value.
/// Bare numbers are pixels (`"100"` → `100px`); `"50%"` is a percentage. Returns
/// `None` for anything else.
/// Whether `prop` is the `content` property (parsed by lightningcss as an
/// unknown custom property in this version).
fn is_content_property(prop: &Property<'static>) -> bool {
    matches!(prop, Property::Custom(cp) if cp.name.as_ref().eq_ignore_ascii_case("content"))
}

/// Extract the generated-content string from a `content` declaration. Returns
/// `Some(text)` for one or more concatenated string tokens (`content:"a" "b"`),
/// or `None` for `none`/`normal`/`url()`/`counter()`/`attr()` and anything else
/// that should NOT produce a text box.
fn extract_content_string(prop: &Property<'static>) -> Option<String> {
    let Property::Custom(cp) = prop else {
        return None;
    };
    let mut out = String::new();
    let mut saw_string = false;
    for token in &cp.value.0 {
        match token {
            TokenOrValue::Token(Token::String(s)) => {
                out.push_str(s);
                saw_string = true;
            }
            // Inter-token whitespace between concatenated strings is not content.
            TokenOrValue::Token(Token::WhiteSpace(_)) => {}
            // `none`, `normal`, or any other ident / value: no string box.
            _ => return None,
        }
    }
    saw_string.then_some(out)
}

fn dimension_property(name: &str, raw: &str) -> Option<Property<'static>> {
    let raw = raw.trim();
    let value = if raw.ends_with('%') {
        raw.to_owned()
    } else if raw.parse::<f32>().is_ok() {
        format!("{raw}px")
    } else {
        return None;
    };
    let css = format!("hint {{ {name}: {value} }}");
    let stylesheet = StyleSheet::parse(&css, ParserOptions::default()).ok()?;
    stylesheet.rules.0.into_iter().find_map(|rule| match rule {
        CssRule::Style(style_rule) => {
            let properties: crate::Properties = style_rule.declarations.into();
            properties.normal.into_iter().next()
        }
        _ => None,
    })
}

/// Parse inline style attribute into a ParsedRule if present.
fn parse_inline_styles(node_id: NodeId, tree: &DomTree) -> Option<ParsedRule> {
    let NodeData::Element { attributes, .. } = &tree.nodes[node_id.0 as usize] else {
        return None;
    };

    let options = ParserOptions {
        error_recovery: true,
        ..Default::default()
    };

    tree.interner
        .get("style")
        .and_then(|key| attributes.get(&key))
        .and_then(|style| DeclarationBlock::parse_string(style, options).ok())
        .map(|decls| ParsedRule::Inline {
            node_id,
            properties: decls.into(),
        })
}

/// Whether a CSS property inherits by default, so `getComputedStyle` resolves it
/// from the nearest ancestor when a node has no own declaration. Covers the
/// common inherited properties (CSS 2.1 + text/list/font modules).
fn is_inherited_property(name: &str) -> bool {
    matches!(
        name,
        "color"
            | "cursor"
            | "direction"
            | "font"
            | "font-family"
            | "font-size"
            | "font-style"
            | "font-variant"
            | "font-weight"
            | "font-stretch"
            | "letter-spacing"
            | "line-height"
            | "list-style"
            | "list-style-image"
            | "list-style-position"
            | "list-style-type"
            | "quotes"
            | "tab-size"
            | "text-align"
            | "text-indent"
            | "text-justify"
            | "text-transform"
            | "text-shadow"
            | "visibility"
            | "white-space"
            | "word-break"
            | "word-spacing"
            | "caret-color"
            | "hyphens"
            | "orphans"
            | "widows"
    )
}
