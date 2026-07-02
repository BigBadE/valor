//! Shared browser infrastructure.

use crate::Page;
use lasso::ThreadedRodeo;
use rewrite_core::{Database, Subscriptions};
use rewrite_css::Styler;
use rewrite_html::DomTree;
use rewrite_renderer::Renderer;
use std::sync::Arc;
use tokio::runtime::Runtime;

/// Default viewport (CSS px) used for `@media` evaluation when none is set. This
/// matches the dimensions the fixture/benchmark harnesses lay out against, so
/// the cascade and layout agree out of the box.
const DEFAULT_VIEWPORT: (u32, u32) = (800, 600);

/// Shared browser infrastructure (reused across navigations).
pub struct Browser {
    interner: Arc<ThreadedRodeo>,
    runtime: Runtime,
    subscriptions: Arc<Subscriptions>,
    /// Viewport size (CSS px) handed to each page for `@media` evaluation.
    viewport: (u32, u32),
}

impl Default for Browser {
    fn default() -> Self {
        Self {
            interner: Arc::default(),
            runtime: Runtime::new().expect("failed to create tokio runtime"),
            subscriptions: Arc::new(Subscriptions::new()),
            viewport: DEFAULT_VIEWPORT,
        }
    }
}

impl Browser {
    /// Create a new browser with the given subscriptions.
    pub fn new(subscriptions: Arc<Subscriptions>) -> Self {
        Self {
            interner: Arc::default(),
            runtime: Runtime::new().expect("failed to create tokio runtime"),
            subscriptions,
            viewport: DEFAULT_VIEWPORT,
        }
    }

    /// Set the viewport (CSS px) used to evaluate `@media` queries during the
    /// cascade. Should match the layout viewport (the real window size, or the
    /// harness's fixed size) so media-conditioned rules and layout agree.
    pub fn set_viewport(&mut self, width: u32, height: u32) {
        self.viewport = (width, height);
    }

    /// Get the subscriptions for this browser.
    pub fn subscriptions(&self) -> &Arc<Subscriptions> {
        &self.subscriptions
    }

    /// Access the shared tokio runtime. Exposed so a caller that wants to fetch a
    /// resource itself (e.g. to time the document download separately) can do so
    /// on the *same* runtime the page uses for subresource fetches — fetching on
    /// a different (or short-lived) runtime strands the pooled HTTP connection on
    /// an unpolled reactor, which then hangs the next same-host request.
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Create a new page with its renderer.
    /// The renderer is automatically registered as a subscriber.
    pub fn new_page(&self) -> (Page<'_>, Arc<Renderer>) {
        let tree = Arc::new(DomTree::new(self.interner.clone()));
        let db = Arc::new(Database::new(tree.clone()));
        let styler = Arc::new(Styler::new(
            tree.clone(),
            db.clone(),
            self.subscriptions.clone(),
            self.viewport,
        ));
        let page = Page::new(
            &self.runtime,
            tree,
            db,
            styler,
            self.subscriptions.clone(),
            self.viewport,
        );

        let renderer = Arc::new(Renderer::new(page.styler.clone(), page.db.clone()));

        // Register renderer as subscriber
        self.subscriptions
            .add_subscriber(Box::new(RendererSubscriber(renderer.clone())));

        (page, renderer)
    }

    /// Create a new page without a renderer.
    /// The caller can register their own subscriber via `subscriptions()`.
    pub fn new_page_headless(&self) -> Page<'_> {
        let tree = Arc::new(DomTree::new(self.interner.clone()));
        let db = Arc::new(Database::new(tree.clone()));
        let styler = Arc::new(Styler::new(
            tree.clone(),
            db.clone(),
            self.subscriptions.clone(),
            self.viewport,
        ));
        Page::new(
            &self.runtime,
            tree,
            db,
            styler,
            self.subscriptions.clone(),
            self.viewport,
        )
    }
}

/// Wrapper to implement Subscriber for Arc<Renderer>.
struct RendererSubscriber(Arc<Renderer>);

impl rewrite_core::Subscriber for RendererSubscriber {
    fn on_property(&self, node: rewrite_core::NodeId, property: &rewrite_css::Property<'static>) {
        self.0.on_property(node, property);
    }

    fn on_dom(&self, update: rewrite_core::DomBroadcast) {
        self.0.on_dom(update);
    }
}
