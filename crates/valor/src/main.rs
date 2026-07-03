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
use rewrite_html::NodeData;
use rewrite_page::Browser;
use rewrite_renderer::LayoutState;
use url::Url;

mod window;

use rewrite_paint::svg::{SvgSource, SvgSources};

/// Fetch and decode every `<img>`'s source into a paint-ready image store.
/// `base` resolves relative `src` values; failures (missing/unsupported/404)
/// are skipped so one bad image never aborts the render.
fn collect_images(
    tree: &rewrite_html::DomTree,
    base: &Url,
    runtime: &tokio::runtime::Runtime,
    svg_srcs: &mut SvgSources,
) -> rewrite_paint::ImageStore {
    let mut store = rewrite_paint::ImageStore::new();
    for n in 0..tree.nodes.count() as u32 {
        let node = NodeId(n);
        let is_img = matches!(
            tree.get_node(node),
            Some(NodeData::Element { tag, .. }) if tree.interner.resolve(tag).eq_ignore_ascii_case("img")
        );
        if !is_img {
            continue;
        }
        let Some(src) = tree.node_attribute(node, "src") else {
            continue;
        };
        let Ok(url) = rewrite_net::resolve(base, &src) else {
            continue;
        };
        let Ok(bytes) = runtime.block_on(rewrite_net::fetch_bytes(&url)) else {
            continue;
        };
        let Ok(decoded) = image::load_from_memory(&bytes) else {
            // Not a raster format `image` understands — try SVG. The SVG is
            // rasterized at its natural size here; `blit_image` scales it to the
            // used box during paint (a later pass re-rasterizes at box size for
            // crispness — see `rasterize_svgs_at_box_size`).
            if let Some(svg) = rewrite_paint::svg::rasterize_svg(&bytes, None, None) {
                svg_srcs.insert(
                    node,
                    SvgSource {
                        bytes,
                        current_color: None,
                    },
                );
                store.insert(node, svg);
            }
            continue;
        };
        let rgba = decoded.to_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        store.insert(
            node,
            rewrite_paint::DecodedImage {
                width: w,
                height: h,
                rgba: rgba.into_raw(),
            },
        );
    }
    store
}

/// Fetch and decode every element's first `background-image: url(...)` into a
/// paint-ready store (gradients are handled in paint, not here).
fn collect_bg_images(
    tree: &rewrite_html::DomTree,
    db: &rewrite_core::Database,
    base: &Url,
    runtime: &tokio::runtime::Runtime,
    svg_srcs: &mut SvgSources,
) -> rewrite_paint::ImageStore {
    use lightningcss::properties::{Property, PropertyId};
    use lightningcss::values::image::Image;
    let mut store = rewrite_paint::ImageStore::new();
    for n in 0..tree.nodes.count() as u32 {
        let node = NodeId(n);
        if !matches!(tree.get_node(node), Some(NodeData::Element { .. })) {
            continue;
        }
        let url_str = match db.get_property(node, &PropertyId::BackgroundImage) {
            Some(Property::BackgroundImage(list)) => list.iter().find_map(|img| match img {
                Image::Url(u) => Some(u.url.to_string()),
                _ => None,
            }),
            _ => None,
        };
        let Some(src) = url_str else { continue };
        let Ok(url) = rewrite_net::resolve(base, &src) else {
            continue;
        };
        let Ok(bytes) = runtime.block_on(rewrite_net::fetch_bytes(&url)) else {
            continue;
        };
        let Ok(decoded) = image::load_from_memory(&bytes) else {
            if let Some(svg) = rewrite_paint::svg::rasterize_svg(&bytes, None, None) {
                svg_srcs.insert(
                    node,
                    SvgSource {
                        bytes,
                        current_color: None,
                    },
                );
                store.insert(node, svg);
            }
            continue;
        };
        let rgba = decoded.to_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        store.insert(
            node,
            rewrite_paint::DecodedImage {
                width: w,
                height: h,
                rgba: rgba.into_raw(),
            },
        );
    }
    store
}

/// Inject each decoded image's intrinsic dimensions into the style DB as
/// presentational hints (zero specificity, so author CSS still wins) and
/// re-resolve layout. Mirrors the `width`/`height`-attribute hints the styler
/// already applies, but sourced from the *decoded* image — so an attribute-less
/// `<img style="width:100%">` derives its height from the natural aspect ratio
/// (CSS Images §5.1) instead of collapsing to 0. Images that already carry a
/// `width`/`height` attribute are skipped (the styler handled those).
fn inject_image_intrinsics(
    tree: &rewrite_html::DomTree,
    db: &rewrite_core::Database,
    layout: &Mutex<LayoutState>,
    images: &rewrite_paint::ImageStore,
) {
    use lightningcss::properties::size::{AspectRatio, Size};
    use lightningcss::values::length::{LengthPercentage, LengthValue};
    use lightningcss::values::ratio::Ratio;
    use rewrite_core::Specificity;

    let px = |v: f32| -> Size {
        Size::LengthPercentage(LengthPercentage::Dimension(LengthValue::Px(v)))
    };

    let mut guard = layout.lock().expect("lock");
    let mut any = false;
    for (&node, img) in images {
        // Inline `<svg>` intrinsic sizing (viewBox ratio, 300×150 default) is owned
        // by the styler; only `<img>` (raster & svg) derives intrinsics here.
        let is_svg_el = matches!(
            tree.get_node(node),
            Some(NodeData::Element { tag, .. }) if tree.interner.resolve(tag).eq_ignore_ascii_case("svg")
        );
        if is_svg_el {
            continue;
        }
        if tree.node_attribute(node, "width").is_some()
            || tree.node_attribute(node, "height").is_some()
        {
            continue;
        }
        let (w, h) = (img.width as f32, img.height as f32);
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        // Inject the intrinsic width and the aspect ratio, but NOT a definite
        // height: the natural height is intrinsic, so it must yield to the ratio
        // when the width is constrained (`width:100%` → height = width / ratio),
        // exactly like a real replaced element. An auto-width image still gets
        // its natural width here, from which the ratio derives the height.
        let props = [
            Property::Width(px(w)),
            Property::AspectRatio(AspectRatio {
                auto: true,
                ratio: Some(Ratio(w, h)),
            }),
        ];
        for prop in props {
            db.set_property(node, prop.clone(), Specificity::ZERO);
            guard.on_property_change(node, &prop);
            any = true;
        }
    }
    if any {
        guard.finalize();
    }
}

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

    // `VALOR_SCROLL=N` renders the document as if scrolled N px down: `position:
    // fixed`/`sticky` elements reposition for that scroll offset. Set before load
    // so the initial layout pull uses it.
    let scroll_px = env_u32("VALOR_SCROLL", 0);
    if scroll_px > 0 {
        collector
            .layout
            .lock()
            .expect("lock")
            .set_scroll(rewrite_core::Subpixel::from_px(scroll_px as i32));
    }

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

    // Decode images for painting (relative `src` resolved against the page base).
    let base: Option<Url> = if target.starts_with("http://") || target.starts_with("https://") {
        rewrite_net::parse_base_url(&target).ok()
    } else {
        std::fs::canonicalize(&target)
            .ok()
            .and_then(|p| Url::from_file_path(p).ok())
    };
    let mut svg_srcs: SvgSources = SvgSources::new();
    let (mut images, bg_images) = match &base {
        Some(b) => (
            collect_images(&page.tree, b, browser.runtime(), &mut svg_srcs),
            collect_bg_images(&page.tree, &page.db, b, browser.runtime(), &mut svg_srcs),
        ),
        None => (
            rewrite_paint::ImageStore::new(),
            rewrite_paint::ImageStore::new(),
        ),
    };
    // Inline `<svg>` elements (rasterized from their serialized subtree) share the
    // `<img>` image store and paint path.
    for (node, img) in rewrite_paint::svg::collect_inline_svgs(&page.tree, &page.db, &mut svg_srcs)
    {
        images.insert(node, img);
    }

    // Feed decoded images' intrinsic size into layout, then re-resolve. A plain
    // `<img>` with no width/height attributes (the responsive pattern: `srcset`
    // or `width:100%`) otherwise has no height source and collapses to 0.
    inject_image_intrinsics(&page.tree, &page.db, &collector.layout, &images);

    // `VALOR_ANIM_T=ms` renders the document with the animation clock advanced
    // to the given time — a deterministic snapshot of CSS animations mid-flight
    // (headless twin of the live window's frame loop).
    if let Ok(t) = std::env::var("VALOR_ANIM_T")
        && let Ok(ms) = t.parse::<f64>()
    {
        collector.layout.lock().expect("lock").advance_clock(ms);
    }

    let layout = collector.layout.lock().expect("lock");

    // Now that boxes are sized, re-rasterize SVGs (inline `<svg>` and
    // `<img src=*.svg>`) at their used box size for crisp, non-blurry output.
    rewrite_paint::svg::rasterize_svgs_at_box_size(&svg_srcs, &layout, &mut images);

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

    // `VALOR_DUMP_NODE=1574,1575` prints every computed CSS property on the given
    // node ids — ground truth for diagnosing a collapsed box on a real page.
    if let Ok(ids) = std::env::var("VALOR_DUMP_NODE") {
        use lightningcss::printer::PrinterOptions;
        for id_str in ids.split(',') {
            let Ok(id) = id_str.trim().parse::<u32>() else {
                continue;
            };
            let node = NodeId(id);
            eprintln!("=== n{id} properties ===");
            let mut pids = page.db.property_ids(node);
            pids.sort_by_key(|p| format!("{p:?}"));
            for pid in pids {
                if let Some(prop) = page.db.get_property(node, &pid) {
                    let css = prop
                        .value_to_css_string(PrinterOptions::default())
                        .unwrap_or_else(|_| format!("{prop:?}"));
                    eprintln!("  {pid:?} = {css}");
                }
            }
        }
    }

    // `VALOR_DUMP=1` prints each element's tag/id and laid-out box — a quick way
    // to spot collapsed/mispositioned boxes on real pages.
    if std::env::var("VALOR_DUMP").is_ok() {
        for n in 0..node_count {
            let node = NodeId(n);
            let NodeData::Element { tag, .. } = page.tree.get_node(node).unwrap() else {
                continue;
            };
            let tag = page.tree.interner.resolve(tag);
            let id = page.tree.node_attribute(node, "id").unwrap_or_default();
            let b = layout.get_node(node);
            let f = |v: Option<rewrite_core::Subpixel>| {
                v.map_or("-".to_string(), |s| format!("{:.0}", s.to_f32()))
            };
            use lightningcss::properties::{Property as LProp, PropertyId as LId};
            let pos = match page.db.get_property(node, &LId::Position) {
                Some(LProp::Position(p)) => format!("{p:?}"),
                _ => "Static".to_string(),
            };
            let disp = match page.db.get_property(node, &LId::Display) {
                Some(LProp::Display(d)) => format!("{d:?}"),
                _ => "?".to_string(),
            };
            let xf = match page
                .db
                .get_property(node, &LId::Transform(Default::default()))
            {
                Some(LProp::Transform(t, _)) => format!("{t:?}"),
                _ => "none".to_string(),
            };
            let left = match page.db.get_property(node, &LId::Left) {
                Some(LProp::Left(l)) => format!("{l:?}"),
                _ => "auto".to_string(),
            };
            let top = match page.db.get_property(node, &LId::Top) {
                Some(LProp::Top(t)) => format!("{t:?}"),
                _ => "auto".to_string(),
            };
            let fb = match page.db.get_property(
                node,
                &LId::FlexBasis(lightningcss::vendor_prefix::VendorPrefix::None),
            ) {
                Some(LProp::FlexBasis(b, _)) => format!("{b:?}"),
                _ => "auto".to_string(),
            };
            let fs = match page.db.get_property(
                node,
                &LId::FlexShrink(lightningcss::vendor_prefix::VendorPrefix::None),
            ) {
                Some(LProp::FlexShrink(s, _)) => format!("{s}"),
                _ => "1".to_string(),
            };
            let mw = match page.db.get_property(node, &LId::MinWidth) {
                Some(LProp::MinWidth(m)) => format!("{m:?}"),
                _ => "auto".to_string(),
            };
            let ml = match page.db.get_property(node, &LId::MarginLeft) {
                Some(LProp::MarginLeft(m)) => format!("{m:?}"),
                _ => "0".to_string(),
            };
            let wid = match page.db.get_property(node, &LId::Width) {
                Some(LProp::Width(w)) => format!("{w:?}"),
                _ => "auto".to_string(),
            };
            let parent = page.tree.parent(node).map_or(0, |p| p.0);
            eprintln!(
                "n{n} p{parent} <{tag}{}> x={} y={} w={} h={} pos={pos} disp={disp} top={top} left={left} ml={ml} wid={wid} fb={fb} fs={fs} mw={mw} xf={xf}",
                if id.is_empty() {
                    String::new()
                } else {
                    format!(" #{id}")
                },
                f(b.x),
                f(b.y),
                f(b.width),
                f(b.height),
            );
        }
    }

    let canvas = rewrite_paint::paint_page(
        &page.tree,
        page.styler.clone(),
        page.db.clone(),
        &layout,
        &images,
        &bg_images,
        vw,
        img_h,
    );

    if window_mode {
        drop(layout);
        eprintln!(
            "opening window {vw}×{vh} (doc {img_h}px, {node_count} nodes) — arrows/PgUp/PgDn to scroll, Esc to quit"
        );
        // Everything both per-event closures (scroll repaint + animation
        // frames) need to re-paint the document.
        struct RenderCtx {
            tree: Arc<rewrite_html::DomTree>,
            styler: Arc<rewrite_css::Styler>,
            db: Arc<rewrite_core::Database>,
            collector: Arc<LayoutCollector>,
            images: rewrite_paint::ImageStore,
            bg_images: rewrite_paint::ImageStore,
            vw: u32,
            img_h: u32,
        }
        impl RenderCtx {
            fn paint(&self) -> rewrite_paint::Canvas {
                let layout = self.collector.layout.lock().expect("lock");
                rewrite_paint::paint_page(
                    &self.tree,
                    self.styler.clone(),
                    self.db.clone(),
                    &layout,
                    &self.images,
                    &self.bg_images,
                    self.vw,
                    self.img_h,
                )
            }
        }
        let ctx = std::rc::Rc::new(RenderCtx {
            tree: page.tree.clone(),
            styler: page.styler.clone(),
            db: page.db.clone(),
            collector,
            images,
            bg_images,
            vw,
            img_h,
        });
        // Re-lay-out + re-paint on each scroll so `position: fixed`/`sticky`
        // elements reposition live (the resolver only recomputes the
        // scroll-dependent offsets; everything else is a cache hit).
        let scroll_ctx = ctx.clone();
        let repaint: Box<dyn FnMut(u32) -> rewrite_paint::Canvas> = Box::new(move |scroll: u32| {
            scroll_ctx
                .collector
                .layout
                .lock()
                .expect("lock")
                .set_scroll(rewrite_core::Subpixel::from_px(scroll as i32));
            scroll_ctx.paint()
        });
        // CSS transitions/animations: each frame advances the animation clock
        // (interpolated values land in the style DB's override overlay and
        // invalidate exactly the layout entries that read them) and re-paints,
        // until nothing is running. Only wired when the page has any animation
        // state, so static pages pay nothing.
        let animate: Option<Box<dyn FnMut(f64) -> Option<rewrite_paint::Canvas>>> =
            if page.styler.animator().has_state() {
                let anim_ctx = ctx.clone();
                let mut was_active = true;
                Some(Box::new(move |now_ms: f64| {
                    let active = anim_ctx
                        .collector
                        .layout
                        .lock()
                        .expect("lock")
                        .advance_clock(now_ms);
                    // One final settle frame after the last animation ends.
                    if !active && !was_active {
                        return None;
                    }
                    was_active = active;
                    Some(anim_ctx.paint())
                }))
            } else {
                None
            };
        window::run_dynamic(canvas, vw, vh, repaint, animate);
    } else {
        eprintln!("painting {vw}×{img_h} ({node_count} nodes) → {out}");
        if let Err(e) = canvas.write_png(std::path::Path::new(&out)) {
            eprintln!("failed to write {out}: {e}");
            std::process::exit(1);
        }
        eprintln!("wrote {out}");
    }
}
