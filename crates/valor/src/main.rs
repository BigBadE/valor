//! Valor: load a page, lay it out, and paint it to a PNG.
//!
//! ```text
//! valor <url-or-file> [output.png]
//! ```
//!
//! A URL (`http(s)://…`) is fetched; anything else is read as a local HTML
//! file. The page is parsed, styled, and laid out, then the paint pass
//! rasterizes it to an RGBA image written as PNG. Viewport size is 1280×900 by
//! default (override with `VALOR_VW` / `VALOR_VH`); the image height grows to
//! the document height so below-the-fold content is captured.

use std::sync::{Arc, Mutex};

use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subscriber};
use rewrite_css::Property;
use rewrite_page::Browser;
use rewrite_renderer::LayoutState;

mod window;

/// Drives a `LayoutState` from DOM/style broadcasts (mirrors the real renderer
/// wiring) and finalizes the deferred layout pass when parsing completes.
struct LayoutCollector {
    layout: Mutex<LayoutState>,
}

impl Subscriber for LayoutCollector {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        self.layout
            .lock()
            .expect("lock")
            .on_property_change(node, property);
    }

    fn on_dom(&self, update: DomBroadcast) {
        let mut layout = self.layout.lock().expect("lock");
        match update {
            DomBroadcast::CreateNode { node, parent } => layout.on_node_created(node, parent),
            DomBroadcast::RemoveNode { node, parent } => layout.on_node_removed(node, parent),
            DomBroadcast::MoveNode {
                node,
                old_parent,
                new_parent,
            } => layout.on_node_moved(node, old_parent, new_parent),
        }
    }

    fn on_finalize(&self) {
        self.layout.lock().expect("lock").finalize();
    }
}

struct CollectorSubscriber(Arc<LayoutCollector>);

impl Subscriber for CollectorSubscriber {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        self.0.on_property(node, property);
    }
    fn on_dom(&self, update: DomBroadcast) {
        self.0.on_dom(update);
    }
    fn on_finalize(&self) {
        self.0.on_finalize();
    }
}

fn env_u32(key: &str, default: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    // `--window` opens a live scrollable window; otherwise a PNG is written.
    let mut window_mode = false;
    let mut positional: Vec<String> = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--window" || arg == "-w" {
            window_mode = true;
        } else {
            positional.push(arg);
        }
    }
    let mut positional = positional.into_iter();
    let Some(target) = positional.next() else {
        eprintln!("usage: valor [--window] <url-or-file> [output.png]");
        std::process::exit(2);
    };
    let out = positional
        .next()
        .unwrap_or_else(|| "valor_render.png".to_string());

    let vw = env_u32("VALOR_VW", 1280);
    let vh = env_u32("VALOR_VH", 900);

    let mut browser = Browser::default();
    browser.set_viewport(vw, vh);
    let page = browser.new_page_headless();

    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            vw,
            vh,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));

    // Load: a URL is fetched (with subresources); anything else is a local file.
    if target.starts_with("http://") || target.starts_with("https://") {
        eprintln!("loading {target} …");
        if let Err(e) = page.load_url(&target) {
            eprintln!("failed to load {target}: {e}");
            std::process::exit(1);
        }
    } else {
        let html = std::fs::read_to_string(&target).unwrap_or_else(|e| {
            eprintln!("failed to read {target}: {e}");
            std::process::exit(1);
        });
        page.load_html(stream::iter(vec![html]));
    }

    let layout = collector.layout.lock().expect("lock");

    // Image height = the document's content height (clamped), so the render
    // captures content below the viewport fold.
    let node_count = page.tree.nodes.count() as u32;
    let mut doc_bottom = vh;
    for n in 0..node_count {
        let b = layout.get_node(NodeId(n));
        if let (Some(y), Some(h)) = (b.y, b.height) {
            let bottom = (y + h).to_f32().ceil() as u32;
            doc_bottom = doc_bottom.max(bottom);
        }
    }
    let img_h = doc_bottom.min(env_u32("VALOR_MAX_H", 8000));

    let canvas = rewrite_paint::paint_page(
        &page.tree,
        page.styler.clone(),
        page.db.clone(),
        &layout,
        vw,
        img_h,
    );

    if window_mode {
        drop(layout);
        eprintln!("opening window {vw}×{vh} (doc {img_h}px, {node_count} nodes) — arrows/PgUp/PgDn to scroll, Esc to quit");
        window::run(canvas, vw, vh);
    } else {
        eprintln!("painting {vw}×{img_h} ({node_count} nodes) → {out}");
        if let Err(e) = canvas.write_png(std::path::Path::new(&out)) {
            eprintln!("failed to write {out}: {e}");
            std::process::exit(1);
        }
        eprintln!("wrote {out}");
    }
}
