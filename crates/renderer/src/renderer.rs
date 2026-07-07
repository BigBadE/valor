//! Main renderer.

use lightningcss::properties::position::ZIndex;
use lightningcss::properties::{Property, PropertyId};
use rewrite_core::{
    Axis, Database, DomBroadcast, NodeId, PropertyGroup, ResolveContext, StylerFactory, Subpixel,
    Subscriber, classify_property,
};
use rewrite_css::{NodeStylerContext, Styler};
use rewrite_layout::{
    available_inline_width_formula, offset_query, property_query, size_query,
};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// Computed layout box values for a single node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ComputedBox {
    pub width: Option<Subpixel>,
    pub height: Option<Subpixel>,
    pub x: Option<Subpixel>,
    pub y: Option<Subpixel>,
}

/// Create a `NodeStylerContext` from shared state.
fn make_ctx(
    styler: &Arc<Styler>,
    db: &Arc<Database>,
    node: NodeId,
    vw: u32,
    vh: u32,
    scroll: Subpixel,
) -> NodeStylerContext {
    NodeStylerContext::new(styler.clone(), db.clone(), node, vw, vh).with_scroll(scroll)
}

/// Persistent layout state that owns a `ResolveContext`. Layout is fully
/// demand-driven: values are pulled (and memoized) on read; a property change
/// only bumps the resolver's revision, and the next read revalidates.
pub struct LayoutState {
    ctx: ResolveContext,
    styler: Arc<Styler>,
    db: Arc<Database>,
    /// Live viewport dimensions shared with the resolver's styler factory, so a
    /// factory-built styler (used by validation-time recompute) always reads the
    /// CURRENT viewport — not the value captured when the factory was created.
    /// Updated by `resize`/`resize_delta` alongside the resolver's own fields.
    factory_vw: Arc<AtomicU32>,
    factory_vh: Arc<AtomicU32>,
    /// Live viewport block-axis scroll offset (raw subpixels, bit-cast), shared
    /// with the styler factory so `position: fixed`/`sticky` offsets see the
    /// current scroll. 0 = top of document (the default static render).
    factory_scroll: Arc<AtomicU32>,
    /// Nodes created during parsing, deferred until `finalize`, where the whole
    /// tree is pulled once. Deferring avoids resolving against partial sibling/
    /// descendant info while styles are still streaming in. Behind a `Mutex` so
    /// every method can take `&self` (see below) — only locked on the cold
    /// parse/finalize path, never during the parallel restyle hot path.
    deferred: Mutex<Vec<(NodeId, NodeId)>>,
    /// Set once `finalize` has run. Until then, property changes are ignored
    /// (the initial pull at `finalize` resolves everything from final state).
    /// Atomic so the invalidation path is `&self` and lock-free: the resolver's
    /// `invalidate_inputs` is already lock-free, so making every `LayoutState`
    /// method `&self` lets a subscriber hold `Arc<LayoutState>` (no mutex) and
    /// invalidate concurrently from a parallel restyle. The genuinely-mutating
    /// `resize` path stays `&mut` (window events, never concurrent with restyle).
    finalized: AtomicBool,
}

impl LayoutState {
    /// Create a new layout state.
    pub fn new(
        styler: Arc<Styler>,
        db: Arc<Database>,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Self {
        // The resolver builds stylers for arbitrary nodes (during validation)
        // via this factory over the shared styler/db. The factory reads the live
        // viewport from shared atomics so a resize is reflected in recomputes.
        let factory_vw = Arc::new(AtomicU32::new(viewport_width));
        let factory_vh = Arc::new(AtomicU32::new(viewport_height));
        let factory_scroll = Arc::new(AtomicU32::new(0));
        let factory_styler = styler.clone();
        let factory_db = db.clone();
        let f_vw = factory_vw.clone();
        let f_vh = factory_vh.clone();
        let f_scroll = factory_scroll.clone();
        let factory: StylerFactory = Box::new(move |node| {
            Box::new(
                NodeStylerContext::new(
                    factory_styler.clone(),
                    factory_db.clone(),
                    node,
                    f_vw.load(Ordering::Relaxed),
                    f_vh.load(Ordering::Relaxed),
                )
                .with_scroll(Subpixel::raw(f_scroll.load(Ordering::Relaxed) as i32)),
            )
        });
        Self {
            ctx: ResolveContext::new(viewport_width, viewport_height, factory)
                .with_avail_inline_width(available_inline_width_formula()),
            styler,
            db,
            factory_vw,
            factory_vh,
            factory_scroll,
            deferred: Mutex::new(Vec::new()),
            finalized: AtomicBool::new(false),
        }
    }

    /// Number of materialized resolver cache entries (working-set profiling).
    pub fn entry_count(&self) -> usize {
        self.ctx.entry_count()
    }

    /// Cache-entry histogram by `Formula` variant (working-set profiling).
    pub fn entry_histogram(&self) -> Vec<(&'static str, usize)> {
        self.ctx.entry_histogram()
    }

    /// Read a node's layout values from the cache.
    ///
    /// Values are maintained eagerly: every property/DOM change immediately
    /// invalidates and re-resolves the affected nodes, so reads are pure
    /// cache lookups with no computation.
    pub fn get_node(&self, node: NodeId) -> ComputedBox {
        // Ensure the dense cache covers every current tree node before resolving.
        // JS can `createElement` detached nodes (which grow the tree but never
        // broadcast a `CreateNode`, so the cache wasn't grown for them); a read
        // that recurses into such a node would otherwise index an ungrown boxcar
        // slot and panic. Growth is `&self`-safe and a no-op once at capacity.
        self.ctx.ensure_capacity(self.styler.tree().nodes.count());
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(
            &self.styler,
            &self.db,
            node,
            vw,
            vh,
            Subpixel::raw(self.factory_scroll.load(Ordering::Relaxed) as i32),
        );
        let mut result = ComputedBox::default();

        // Demand-driven read: `resolve` validates each value against the current
        // revision (reusing it when unchanged, recomputing only what a prior
        // mutation actually moved). Re-selecting the formula here (size_query/
        // offset_query) also picks up display/position changes for free.
        // Used width/height are never negative (CSS sizes have a 0 floor); a
        // formula can underflow to a small negative via box-model subtraction
        // (e.g. percentage size against a collapsed parent). Clamp the committed
        // box so nothing paints or serializes a negative rect.
        if let Some(formula) = size_query(&query_ctx, Axis::Horizontal) {
            result.width = self
                .ctx
                .resolve(formula, node, &query_ctx)
                .map(|w| w.max(Subpixel::ZERO));
        }
        if let Some(formula) = size_query(&query_ctx, Axis::Vertical) {
            result.height = self
                .ctx
                .resolve(formula, node, &query_ctx)
                .map(|h| h.max(Subpixel::ZERO));
        }
        if let Some(formula) = offset_query(&query_ctx, Axis::Horizontal) {
            result.x = self.ctx.resolve(formula, node, &query_ctx);
        }
        if let Some(formula) = offset_query(&query_ctx, Axis::Vertical) {
            result.y = self.ctx.resolve(formula, node, &query_ctx);
        }

        result
    }

    /// Resolve a single box-model property (`margin-*`, `padding-*`,
    /// `border-*-width`) to its *used* px value, matching the same resolver
    /// layout consumes. Returns `None` for properties that have no box-model
    /// used value (the caller then falls back to the cascaded value). This backs
    /// `getComputedStyle`'s resolved-value view for layout properties.
    pub fn used_property(&self, node: NodeId, prop_id: &PropertyId<'static>) -> Option<Subpixel> {
        self.ctx.ensure_capacity(self.styler.tree().nodes.count());
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(
            &self.styler,
            &self.db,
            node,
            vw,
            vh,
            Subpixel::raw(self.factory_scroll.load(Ordering::Relaxed) as i32),
        );
        let formula = property_query(&query_ctx, prop_id)?;
        self.ctx
            .resolve(formula, node, &query_ctx)
            .map(|value| value.max(Subpixel::ZERO))
    }

    /// Diagnostic dump of a node's resolved layout inputs, computed box, and
    /// containing-block state — for tracing live-page collapses where a subtree
    /// loses its box. Reads the same query context layout consumes, so it
    /// reflects the actual post-JS resolved state. Not used in production paths.
    pub fn debug_node(&self, node: NodeId) -> String {
        use rewrite_core::{SingleRelationship, StylerAccess};
        self.ctx.ensure_capacity(self.styler.tree().nodes.count());
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let ctx = make_ctx(
            &self.styler,
            &self.db,
            node,
            vw,
            vh,
            Subpixel::raw(self.factory_scroll.load(Ordering::Relaxed) as i32),
        );
        let css = |p: PropertyId<'static>| {
            ctx.get_css_property(&p)
                .map_or_else(|| "-".to_owned(), |v| format!("{v:?}"))
        };
        let cb = ctx.related(SingleRelationship::BlockContainer);
        let cb_id = cb.node_id();
        let cb_box = self.get_node(cb_id);
        let b = self.get_node(node);
        format!(
            "box(w={:?} h={:?}) disp={} pos={} w={} h={} minw={} maxw={} | CB=#{} CBbox(w={:?} h={:?})",
            b.width,
            b.height,
            css(PropertyId::Display),
            css(PropertyId::Position),
            css(PropertyId::Width),
            css(PropertyId::Height),
            css(PropertyId::MinWidth),
            css(PropertyId::MaxWidth),
            cb_id.0,
            cb_box.width,
            cb_box.height,
        )
    }

    /// Hit-test a viewport point: return the topmost node whose computed box
    /// contains `(x, y)`, in CSS pixels. "Topmost" follows stacking order
    /// (see [`Self::paints_above`]): `z-index` is scoped to the nearest common
    /// ancestor's stacking context, so a deep high-`z-index` node does not escape
    /// its branch. Nodes without a resolved box, and removed nodes, are skipped.
    /// Returns `None` when nothing contains the point.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        let tree = self.styler.tree();
        let mut hit: Option<NodeId> = None;
        for idx in 0..tree.nodes.count() as u32 {
            let node = NodeId(idx);
            if tree.is_removed(node) {
                continue;
            }
            let bbox = self.get_node(node);
            let (Some(bx), Some(by), Some(bw), Some(bh)) =
                (bbox.x, bbox.y, bbox.width, bbox.height)
            else {
                continue;
            };
            let (left, top) = (bx.to_f32(), by.to_f32());
            let (right, bottom) = ((bx + bw).to_f32(), (by + bh).to_f32());
            if x >= left && x < right && y >= top && y < bottom {
                if hit.is_none_or(|current| self.paints_above(node, current)) {
                    hit = Some(node);
                }
            }
        }
        hit
    }

    /// Whether node `over` paints above node `under` in stacking order.
    ///
    /// Compares at the nearest common ancestor: if one is an ancestor of the
    /// other, the descendant paints on top; otherwise the two diverging branch
    /// roots are ranked by `z-index` (higher wins), with document order as the
    /// tiebreaker. This scopes `z-index` to its branch — an approximation of CSS
    /// stacking contexts that handles nesting correctly, without modeling the
    /// finer negative-z / block / float / inline paint tiers.
    fn paints_above(&self, over: NodeId, under: NodeId) -> bool {
        if over == under {
            return false;
        }
        let path_over = self.ancestor_path(over);
        let path_under = self.ancestor_path(under);
        let mut shared = 0;
        while shared < path_over.len()
            && shared < path_under.len()
            && path_over[shared] == path_under[shared]
        {
            shared += 1;
        }
        // One is an ancestor of the other → the descendant paints on top.
        if shared == path_over.len() {
            return false;
        }
        if shared == path_under.len() {
            return true;
        }
        // Diverging branch roots (siblings under the common ancestor).
        let branch_over = path_over[shared];
        let branch_under = path_under[shared];
        let (z_over, z_under) = (self.z_index(branch_over), self.z_index(branch_under));
        if z_over != z_under {
            return z_over > z_under;
        }
        branch_over.0 > branch_under.0
    }

    /// Document-order path from the root to `node` (inclusive).
    fn ancestor_path(&self, node: NodeId) -> Vec<NodeId> {
        let tree = self.styler.tree();
        let mut path = vec![node];
        let mut cursor = tree.parent(node);
        while let Some(parent) = cursor {
            path.push(parent);
            cursor = tree.parent(parent);
        }
        path.reverse();
        path
    }

    /// The node's `z-index` as an integer (`auto` / unset → 0).
    fn z_index(&self, node: NodeId) -> i32 {
        match self.db.get_property(node, &PropertyId::ZIndex) {
            Some(Property::ZIndex(ZIndex::Integer(value))) => value,
            _ => 0,
        }
    }

    /// The active layout formulas for a node: width, height, x, y. These are the
    /// only formulas the finalize pull needs to materialize — box-model
    /// properties are leaf CSS reads (resolved inline, no cache entry) that the
    /// size/offset computes already consume internally, and that serialization
    /// (`get_property`) resolves on demand. Pulling them here would just repeat
    /// those reads and discard the results.

    // ========================================================================
    // Event handlers
    // ========================================================================

    /// Whether a property can affect any layout geometry (size, offset, or
    /// box-model) under the current formula model. Purely visual properties
    /// (colors, backgrounds, opacity, text-align, etc.) never feed a layout
    /// formula, so notifications for them can skip the incremental relayout
    /// entirely — avoiding the ~20 cascade queries the slow path performs.
    fn affects_layout(prop_id: &PropertyId<'static>) -> bool {
        use PropertyId::{
            BorderBottomStyle, BorderLeftStyle, BorderRightStyle, BorderStyle, BorderTopStyle,
            Font, FontFamily, FontSize, FontStyle, FontWeight, LineHeight,
        };
        match prop_id {
            // Font + line-height feed text measurement (InlineMeasure) and are
            // inherited, so descendants' text-dependent formulas need them.
            FontSize | FontFamily | FontWeight | FontStyle | Font | LineHeight => true,
            // border-style gates border-width: CSS computes border-width to 0
            // when the corresponding border-style is `none` (see Database).
            BorderTopStyle | BorderRightStyle | BorderBottomStyle | BorderLeftStyle
            | BorderStyle => true,
            // Box model, layout mode, and positioning groups drive geometry.
            _ => matches!(
                classify_property(prop_id),
                Some(PropertyGroup::BoxModel | PropertyGroup::Layout | PropertyGroup::Position)
            ),
        }
    }

    /// Whether a property is inherited (so a change flows to descendants).
    /// Only the layout-affecting inherited properties — fonts and
    /// line-height, which feed text measurement and `em` lengths.
    fn is_inherited(prop_id: &PropertyId<'static>) -> bool {
        matches!(
            prop_id,
            PropertyId::FontSize
                | PropertyId::FontFamily
                | PropertyId::FontWeight
                | PropertyId::FontStyle
                | PropertyId::Font
                | PropertyId::LineHeight
        )
    }

    /// Collect `node` and all DOM descendants into `out`.
    fn collect_subtree(&self, node: NodeId, out: &mut Vec<NodeId>) {
        out.push(node);
        for child in self.db.dom_children(node) {
            self.collect_subtree(child, out);
        }
    }

    /// Handle a CSS property change on a node.
    ///
    /// Seeds the property's dependency anchor `(node, sentinel(prop))` and
    /// propagates the change through the dependency graph with an equality
    /// cutoff: each entry that read this property is recomputed, and only those
    /// whose value actually changes propagate to their own readers. This
    /// touches exactly the formulas and measurements that the change moves —
    /// including reads hidden in query functions (display/position) and the
    /// value resolver (em/rem/%) — and stops the moment a change is absorbed.
    pub fn on_property_change(&self, node: NodeId, property: &Property<'static>) {
        // Demand-driven invalidation: bump the resolver's revision and stamp the
        // changed input anchor(s). Nothing recomputes now — the next read
        // revalidates and recomputes only what actually moved.
        if let Some(anchors) = self.layout_anchors(node, property) {
            self.ctx.invalidate_inputs(&anchors);
        }
    }

    /// Build the input anchors a property change invalidates, or `None` if the
    /// change can't affect layout (pre-finalize, non-layout property, detached
    /// node). Inherited properties also feed descendants' text/`em` reads, so
    /// each descendant gets the same anchor.
    fn layout_anchors(
        &self,
        node: NodeId,
        property: &Property<'static>,
    ) -> Option<Vec<(NodeId, usize)>> {
        self.layout_anchors_for_prop(node, &property.property_id())
    }

    /// As [`Self::layout_anchors`] but from a bare `PropertyId` — used by
    /// [`Self::on_property_removed`], where there is no `Property` value.
    fn layout_anchors_for_prop(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
    ) -> Option<Vec<(NodeId, usize)>> {
        // During parsing nothing is resolved (every node is deferred); the
        // initial pull at `finalize` resolves the whole tree from final state.
        if !self.finalized.load(Ordering::Acquire) {
            return None;
        }
        // Fast gate: purely visual properties never feed a layout formula.
        if !Self::affects_layout(prop_id) {
            return None;
        }
        // Skip nodes not yet attached to the DOM.
        if self.db.dom_parent(node).is_none() {
            return None;
        }
        let mut anchors = vec![ResolveContext::css_key(node, prop_id)];
        if Self::is_inherited(prop_id) {
            let mut subtree = Vec::new();
            self.collect_subtree(node, &mut subtree);
            anchors.extend(
                subtree
                    .into_iter()
                    .map(|d| ResolveContext::css_key(d, prop_id)),
            );
        }
        Some(anchors)
    }

    /// Handle a CSS property being *removed* from a node (incremental restyle
    /// dropped a rule). Invalidates the same anchors as a change, so the next
    /// read recomputes against the reverted (inherited / initial) value.
    pub fn on_property_removed(&self, node: NodeId, prop_id: &PropertyId<'static>) {
        if let Some(anchors) = self.layout_anchors_for_prop(node, prop_id) {
            self.ctx.invalidate_inputs(&anchors);
        }
    }

    /// Eager-push variant of [`Self::on_property_change`]: invalidate the change
    /// and immediately recompute its dependents via the reverse-dependency
    /// closure, returning the nodes whose layout actually moved. Lets a caller
    /// (e.g. a JS `style.width` write) get the damaged set without re-pulling the
    /// whole tree. Returns an empty vec when the change can't affect layout.
    pub fn push_property_change(
        &mut self,
        node: NodeId,
        property: &Property<'static>,
    ) -> Vec<NodeId> {
        match self.layout_anchors(node, property) {
            Some(anchors) => self.ctx.push_recompute(&anchors),
            None => Vec::new(),
        }
    }

    /// Change the viewport and invalidate exactly the viewport-dependent
    /// formulas (root sizing, `vw`/`vh`, fixed offsets, containing-block
    /// fallback). The next read revalidates only those.
    pub fn resize(&mut self, viewport_width: u32, viewport_height: u32) {
        self.factory_vw.store(viewport_width, Ordering::Relaxed);
        self.factory_vh.store(viewport_height, Ordering::Relaxed);
        // Re-evaluate `@media` gating first: a resize can turn media-gated rules
        // on/off, which re-cascades the affected nodes and notifies changed
        // properties (invalidating the layout entries that read them) *before*
        // the viewport input itself is bumped below. Cheap when the document has
        // no `@media` rules.
        self.styler
            .reevaluate_media(viewport_width, viewport_height);
        self.ctx.resize(viewport_width, viewport_height);
    }

    /// Advance the animation/transition clock to `now_ms` (elapsed document
    /// time): tick the styler's animator (which recomputes every in-flight
    /// transition/animation and writes the interpolated values into the
    /// database's override overlay), invalidate the layout entries that read
    /// any value that moved, and bump the resolver's clock input for
    /// `Formula::Clock` readers. Called once per frame by the app loop.
    /// Returns `true` while any transition/animation is still running (the
    /// caller keeps scheduling frames).
    pub fn advance_clock(&mut self, now_ms: f64) -> bool {
        let tick = self.styler.tick_animations(now_ms);
        for (node, property) in &tick.changed {
            self.on_property_change(*node, property);
        }
        for (node, prop_id) in &tick.removed {
            self.on_property_removed(*node, prop_id);
        }
        self.ctx.advance_clock(now_ms);
        tick.active
    }

    /// Set the viewport's block-axis scroll offset (used by `position: fixed`/
    /// `sticky` offsets) and invalidate the scroll dependency anchor, so the next
    /// read of any fixed/sticky offset recomputes against the new scroll. The
    /// stored value (raw subpixels) is what the styler factory hands to
    /// `viewport_scroll`. Cheap when nothing is fixed/sticky — only entries that
    /// recorded a scroll read are invalidated.
    pub fn set_scroll(&self, block_scroll: Subpixel) {
        self.factory_scroll
            .store(block_scroll.to_raw() as u32, Ordering::Relaxed);
        self.ctx
            .invalidate_inputs(&[rewrite_core::ResolveContext::scroll_key()]);
    }

    /// **Affine-delta resize.** Change the viewport width/height and propagate
    /// the change through the AFFINE FAST PATH: viewport-dependent entries whose
    /// value is a provable linear function of the viewport are bumped by
    /// `coefficient * delta` instead of recomputed; the rest fall back to a full
    /// validate. Returns the nodes whose layout actually moved (drained damage).
    ///
    /// The new viewport value is applied to the resolver *first* (so any
    /// fallback recompute reads it), then each axis is driven through
    /// [`ResolveContext::push_delta`].
    pub fn resize_delta(&mut self, new_w: u32, new_h: u32) -> Vec<NodeId> {
        let old_w = self.ctx.viewport_width;
        let old_h = self.ctx.viewport_height;
        // Apply the new viewport BEFORE the delta so fallback recomputes are
        // consistent with the affine updates. Update the factory atomics too so
        // a factory-built styler reads the new viewport.
        self.factory_vw.store(new_w, Ordering::Relaxed);
        self.factory_vh.store(new_h, Ordering::Relaxed);
        self.ctx.set_viewport_fields(new_w, new_h);

        let mut damaged: Vec<NodeId> = Vec::new();
        if new_w != old_w {
            let dw = f64::from(new_w) as f32 - f64::from(old_w) as f32;
            damaged.extend(
                self.ctx
                    .push_delta(ResolveContext::viewport_width_key(), dw),
            );
        }
        if new_h != old_h {
            let dh = f64::from(new_h) as f32 - f64::from(old_h) as f32;
            damaged.extend(
                self.ctx
                    .push_delta(ResolveContext::viewport_height_key(), dh),
            );
        }
        damaged
    }

    /// Drain the set of nodes whose layout changed since the last call, for
    /// damage-driven repaint. See [`ResolveContext::drain_damage`].
    pub fn drain_damage(&self) -> Vec<NodeId> {
        self.ctx.drain_damage()
    }

    /// Enable eager-push tracking (reverse edges + damage). Call before load if
    /// you intend to use [`Self::push_property_change`] / [`Self::drain_damage`].
    /// Off by default so the pull-only path pays nothing.
    pub fn enable_push_tracking(&self) {
        self.ctx.enable_dep_tracking();
    }

    /// Handle a new DOM node being attached to its parent. During parsing the
    /// node is simply deferred; `finalize` pulls the whole tree once. After
    /// finalize, a structural change bumps the parent's child-set anchor so the
    /// next read of child-set-dependent formulas revalidates.
    pub fn on_node_created(&self, node: NodeId, parent: NodeId) {
        if self.finalized.load(Ordering::Acquire) {
            // Pre-size the dense cache (single-threaded here) so a later parallel
            // pull can index the new node's slot.
            self.ctx.ensure_capacity(node.0 as usize + 1);
            self.ctx
                .invalidate_inputs(&[ResolveContext::children_key(parent)]);
            // Bring the new node's own entries into the graph on next read by
            // deferring an immediate pull; reads go through `get_node`/`resolve`.
            return;
        }
        self.deferred
            .lock()
            .expect("deferred lock")
            .push((node, parent));
    }

    /// Handle a DOM node being removed from its parent — the structural-axis
    /// counterpart to [`Self::on_node_created`]. Only meaningful post-finalize
    /// (before that, the node is simply never pulled). Drops the node's cached
    /// CSS state from the `Database`, purges its resolver cache entries, and
    /// invalidates the parent's child-set anchor so the next read of
    /// child-set-dependent formulas (sibling offsets, container sizes)
    /// revalidates without the removed node.
    pub fn on_node_removed(&self, node: NodeId, parent: NodeId) {
        if !self.finalized.load(Ordering::Acquire) {
            return;
        }
        // Clear the removed node's CSS properties from every sparse tree.
        self.db.clear_node(node);
        // Drop its resolver cache state (entries, input anchors, damage).
        self.ctx.purge_node(node);
        // Bump the parent's child-set anchor; child-set-dependent formulas
        // revalidate and the tombstoned node is filtered from the child list.
        self.ctx
            .invalidate_inputs(&[ResolveContext::children_key(parent)]);
    }

    /// Handle a DOM node being reparented (moved) from `old_parent` to
    /// `new_parent` — the structural-axis MOVE, mirroring
    /// [`Self::on_node_removed`]. Only meaningful post-finalize. Invalidates
    /// *both* parents' child-set anchors so child-set-dependent formulas
    /// (sibling offsets, container sizes) revalidate on each — `old_parent`
    /// shrinks (the node left its child list) and `new_parent` grows (it gained
    /// the node). Purges the moved node's resolver cache so its size/offset
    /// re-resolve against the new containing block on next read.
    pub fn on_node_moved(&self, node: NodeId, old_parent: NodeId, new_parent: NodeId) {
        if !self.finalized.load(Ordering::Acquire) {
            return;
        }
        // Drop the moved node's stale cache (its offset/containing-block-dependent
        // entries were resolved against the old parent).
        self.ctx.purge_node(node);
        // Bump both parents' child-set anchors so each revalidates without /
        // with the moved node respectively.
        self.ctx.invalidate_inputs(&[
            ResolveContext::children_key(old_parent),
            ResolveContext::children_key(new_parent),
        ]);
    }

    /// Drain deferred nodes once parsing is complete: pull every node's layout
    /// formulas once. This is a pure demand-driven pass — each formula
    /// recursively pulls and memoizes its inputs; there is no eager push.
    pub fn finalize(&self) {
        let deferred = std::mem::take(&mut *self.deferred.lock().expect("deferred lock"));
        // Pre-size the dense cache to cover every node id BEFORE the parallel
        // pull, so workers only ever index existing slots (growth is never
        // concurrent). Node ids are dense and a parent precedes its children, so
        // the max deferred id bounds them all.
        let max_id = deferred.iter().map(|(n, _)| n.0).max().unwrap_or(0);
        self.ctx.ensure_capacity(max_id as usize + 1);
        // Serial pull. Counter-intuitively this BEATS a rayon par_iter here:
        // resolving the first node warms the shared ancestor spine in the cache,
        // so later nodes are mostly cache hits. A parallel pull instead has every
        // worker race to recompute that shared spine (redundant work + per-node
        // write-lock contention), which measured ~40% SLOWER on deep block pages
        // (the realistic, real-website-like shape) and only marginally faster on
        // wide flex grids. Genuine parallelism would need per-formatting-context
        // scheduling (resolve a container once, then fan out its independent
        // subtrees) — a larger change the bidirectional width/height dependency
        // makes non-trivial. See `resolve_nodes_parallel` for the parallel tool.
        for (node, _) in &deferred {
            self.resolve_node(*node);
        }
        self.finalized.store(true, Ordering::Release);
    }

    /// Pull many nodes' layout boxes in parallel (rayon). Safe because the
    /// resolver is `&self` over a per-node-locked cache with per-thread
    /// dependency frames; used for a parallel relayout / display-list rebuild.
    pub fn resolve_nodes_parallel(&self, nodes: &[NodeId]) {
        // Pre-size single-threaded so the parallel pull only indexes existing
        // slots.
        if let Some(max) = nodes.iter().map(|n| n.0).max() {
            self.ctx.ensure_capacity(max as usize + 1);
        }
        rayon::prelude::ParallelIterator::for_each(
            rayon::prelude::IntoParallelRefIterator::par_iter(nodes),
            |&node| {
                let _ = self.get_node(node);
            },
        );
    }

    /// Resolve a single node's active layout formulas, populating the cache and
    /// its forward dependency edges.
    fn resolve_node(&self, node: NodeId) {
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(
            &self.styler,
            &self.db,
            node,
            vw,
            vh,
            Subpixel::raw(self.factory_scroll.load(Ordering::Relaxed) as i32),
        );
        // Pull the node's active size/offset formulas directly (no per-node Vec):
        // each recursively resolves and memoizes its inputs.
        for f in [
            size_query(&query_ctx, Axis::Horizontal),
            size_query(&query_ctx, Axis::Vertical),
            offset_query(&query_ctx, Axis::Horizontal),
            offset_query(&query_ctx, Axis::Vertical),
        ]
        .into_iter()
        .flatten()
        {
            self.ctx.resolve(f, node, &query_ctx);
        }
    }

    /// Read a box-model property value for a node, validated against the current
    /// revision (demand-driven, like [`Self::get_node`]).
    pub fn get_property(&self, node: NodeId, prop_id: &PropertyId<'static>) -> Option<Subpixel> {
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(
            &self.styler,
            &self.db,
            node,
            vw,
            vh,
            Subpixel::raw(self.factory_scroll.load(Ordering::Relaxed) as i32),
        );
        let formula = property_query(&query_ctx, prop_id)?;
        self.ctx.resolve(formula, node, &query_ctx)
    }
}

/// Renderer that receives property notifications and manages layout/GPU state.
pub struct Renderer {
    /// Persistent layout state with incremental resolution.
    layout: Mutex<LayoutState>,
    /// Viewport width in pixels.
    viewport_width: AtomicU32,
    /// Viewport height in pixels.
    viewport_height: AtomicU32,
}

impl Renderer {
    pub fn new(styler: Arc<Styler>, db: Arc<Database>) -> Self {
        Self {
            layout: Mutex::new(LayoutState::new(styler, db, 0, 0)),
            viewport_width: AtomicU32::new(0),
            viewport_height: AtomicU32::new(0),
        }
    }

    /// Set the viewport dimensions.
    pub fn set_viewport(&self, width: u32, height: u32) {
        self.viewport_width.store(width, Ordering::Relaxed);
        self.viewport_height.store(height, Ordering::Relaxed);
    }

    /// Get the current viewport width.
    pub fn viewport_width(&self) -> u32 {
        self.viewport_width.load(Ordering::Relaxed)
    }

    /// Get the current viewport height.
    pub fn viewport_height(&self) -> u32 {
        self.viewport_height.load(Ordering::Relaxed)
    }
}

impl Subscriber for Renderer {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        let mut layout = self.layout.lock().expect("lock poisoned");
        layout.on_property_change(node, property);
    }

    fn on_dom(&self, update: DomBroadcast) {
        match update {
            DomBroadcast::CreateNode { node, parent } => {
                let mut layout = self.layout.lock().expect("lock poisoned");
                layout.on_node_created(node, parent);
            }
            DomBroadcast::RemoveNode { node, parent } => {
                let mut layout = self.layout.lock().expect("lock poisoned");
                layout.on_node_removed(node, parent);
            }
            DomBroadcast::MoveNode {
                node,
                old_parent,
                new_parent,
            } => {
                let mut layout = self.layout.lock().expect("lock poisoned");
                layout.on_node_moved(node, old_parent, new_parent);
            }
        }
    }

    fn on_finalize(&self) {
        self.layout.lock().expect("lock poisoned").finalize();
    }
}
