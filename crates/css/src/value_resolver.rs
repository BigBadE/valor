//! CSS length value resolution.
//!
//! Converts CSS `LengthValue` (px, em, rem, etc.) to `Subpixel` pixels.
//!
//! Two resolution modes:
//! - `resolve_length`: resolves relative units (em, rem, lh) against the
//!   current node's computed font-size / line-height. Used for most properties.
//! - `resolve_length_for_font_size`: resolves em/lh against the **parent's**
//!   computed values, per CSS spec (font-size: 2em means 2× the inherited
//!   font-size, not the element's own). Used when the property being resolved
//!   is `font-size` or `line-height` itself.

use lightningcss::properties::PropertyId;
use lightningcss::values::length::LengthValue;
use rewrite_core::{SingleRelationship, StylerAccess, Subpixel};

/// Resolve a CSS `LengthValue` to pixels, using the current node's
/// font-size and line-height for relative units.
pub fn resolve_length(value: &LengthValue, styler: &dyn StylerAccess) -> Subpixel {
    resolve_length_with_context(value, styler, styler)
}

/// Resolve a CSS `LengthValue` to pixels for the `font-size` property.
///
/// Per CSS spec, `em` units on `font-size` refer to the **inherited**
/// (parent's) font-size, not the element's own. This function uses the
/// parent's styler for font-relative units to avoid infinite recursion.
pub fn resolve_length_for_font_size(value: &LengthValue, styler: &dyn StylerAccess) -> Subpixel {
    use std::cell::Cell;

    // `em`/`lh` on `font-size` resolve against the *parent's* font-size, which
    // recursively resolves its own. The chain is normally finite (it reaches a
    // node with an absolute font-size, ultimately the root), but a degenerate
    // tree — the document node is its own parent, or a font-size that
    // transitively refers back to itself — would recurse until the stack
    // overflows. Bound the walk: at the root (no real parent) or past a generous
    // depth, resolve font-relative units against the initial 16px, since no
    // inherited font-size exists to scale against.
    thread_local! {
        static FS_DEPTH: Cell<u32> = const { Cell::new(0) };
    }
    struct DepthGuard;
    impl Drop for DepthGuard {
        fn drop(&mut self) {
            FS_DEPTH.with(|cell| cell.set(cell.get() - 1));
        }
    }
    let _guard = DepthGuard;
    let depth = FS_DEPTH.with(|cell| {
        let next = cell.get() + 1;
        cell.set(next);
        next
    });

    let parent = styler.related(SingleRelationship::Parent);
    if parent.node_id() == styler.node_id() || depth > 100 {
        return resolve_font_size_without_parent(value, styler);
    }
    resolve_length_with_context(value, styler, parent.as_ref())
}

/// Resolve a `font-size` length when there is no inherited font-size to scale
/// against (the root element, or a degenerate self-referential chain): font-
/// relative units fall back to the initial 16px; all other units resolve
/// normally against this node (which never recurses into font-size).
fn resolve_font_size_without_parent(value: &LengthValue, styler: &dyn StylerAccess) -> Subpixel {
    const INITIAL_FONT_PX: f32 = 16.0;
    match value {
        LengthValue::Em(v) | LengthValue::Rem(v) | LengthValue::Lh(v) | LengthValue::Rlh(v) => {
            Subpixel::from_f32(v * INITIAL_FONT_PX)
        }
        _ => resolve_length_with_context(value, styler, styler),
    }
}

/// Core resolution: `styler` provides viewport info, `font_ctx` provides
/// the font-size and line-height used to resolve relative units.
fn resolve_length_with_context(
    value: &LengthValue,
    styler: &dyn StylerAccess,
    font_ctx: &dyn StylerAccess,
) -> Subpixel {
    match value {
        // Absolute lengths — no context needed
        LengthValue::Px(v) => Subpixel::from_f32(*v),
        LengthValue::In(v) => Subpixel::from_f32(v * 96.0),
        LengthValue::Cm(v) => Subpixel::from_f32(v * 96.0 / 2.54),
        LengthValue::Mm(v) => Subpixel::from_f32(v * 96.0 / 25.4),
        LengthValue::Q(v) => Subpixel::from_f32(v * 96.0 / 101.6),
        LengthValue::Pt(v) => Subpixel::from_f32(v * 96.0 / 72.0),
        LengthValue::Pc(v) => Subpixel::from_f32(v * 96.0 / 6.0),

        // Font-relative lengths — resolved against font_ctx
        LengthValue::Em(v) => {
            let fs = query_font_size(font_ctx);
            Subpixel::from_f32(v * fs)
        }
        LengthValue::Rem(v) => {
            let fs = query_root_font_size(styler);
            Subpixel::from_f32(v * fs)
        }
        LengthValue::Lh(v) => {
            let lh = query_line_height(font_ctx);
            Subpixel::from_f32(v * lh)
        }
        LengthValue::Rlh(v) => {
            let lh = query_root_line_height(styler);
            Subpixel::from_f32(v * lh)
        }

        // Font-metric-dependent lengths (CSS Values §5.1.3). Resolving these to 0
        // (the old behavior) made `max-width: 50ch` — the ubiquitous readable-
        // measure cap on text columns — collapse to `max-width: 0`, zeroing the
        // element and its subtree. `ch` is the advance of the "0" glyph, measured
        // from the element's own font; the rest use the spec's em-based fallbacks
        // (`ch`/`ex` = 0.5em, `cap` ≈ 0.7em cap-height, `ic` = 1em) when a precise
        // metric isn't (yet) measured here.
        LengthValue::Ch(v) => {
            let fs = query_font_size(font_ctx);
            let adv = font_ctx
                .measure_text("0", None)
                .map(|m| m.width)
                .filter(|w| *w > 0.0)
                .unwrap_or(0.5 * fs);
            Subpixel::from_f32(v * adv)
        }
        LengthValue::Ex(v) => Subpixel::from_f32(v * 0.5 * query_font_size(font_ctx)),
        LengthValue::Cap(v) => Subpixel::from_f32(v * 0.7 * query_font_size(font_ctx)),
        LengthValue::Ic(v) => Subpixel::from_f32(v * query_font_size(font_ctx)),
        // Root-font-relative variants: em-based fallback against the root font
        // size (no root glyph measurement here).
        LengthValue::Rch(v) | LengthValue::Rex(v) => {
            Subpixel::from_f32(v * 0.5 * query_root_font_size(styler))
        }
        LengthValue::Rcap(v) => Subpixel::from_f32(v * 0.7 * query_root_font_size(styler)),
        LengthValue::Ric(v) => Subpixel::from_f32(v * query_root_font_size(styler)),

        // Viewport-relative lengths (1 unit = 1% of viewport dimension). Each
        // records a dependency on the viewport axis it reads, so a resize
        // invalidates exactly the values that used `vw`/`vh`/`vmin`/`vmax`.
        LengthValue::Vw(v) | LengthValue::Lvw(v) | LengthValue::Svw(v) | LengthValue::Dvw(v) => {
            rewrite_core::record_viewport_width_read();
            Subpixel::from_f32(v * styler.viewport_width() as f32 / 100.0)
        }
        LengthValue::Vh(v) | LengthValue::Lvh(v) | LengthValue::Svh(v) | LengthValue::Dvh(v) => {
            rewrite_core::record_viewport_height_read();
            Subpixel::from_f32(v * styler.viewport_height() as f32 / 100.0)
        }
        LengthValue::Vi(v) | LengthValue::Svi(v) | LengthValue::Lvi(v) | LengthValue::Dvi(v) => {
            rewrite_core::record_viewport_width_read();
            Subpixel::from_f32(v * styler.viewport_width() as f32 / 100.0)
        }
        LengthValue::Vb(v) | LengthValue::Svb(v) | LengthValue::Lvb(v) | LengthValue::Dvb(v) => {
            rewrite_core::record_viewport_height_read();
            Subpixel::from_f32(v * styler.viewport_height() as f32 / 100.0)
        }
        LengthValue::Vmin(v)
        | LengthValue::Svmin(v)
        | LengthValue::Lvmin(v)
        | LengthValue::Dvmin(v) => {
            rewrite_core::record_viewport_width_read();
            rewrite_core::record_viewport_height_read();
            let min = styler.viewport_width().min(styler.viewport_height());
            Subpixel::from_f32(v * min as f32 / 100.0)
        }
        LengthValue::Vmax(v)
        | LengthValue::Svmax(v)
        | LengthValue::Lvmax(v)
        | LengthValue::Dvmax(v) => {
            rewrite_core::record_viewport_width_read();
            rewrite_core::record_viewport_height_read();
            let max = styler.viewport_width().max(styler.viewport_height());
            Subpixel::from_f32(v * max as f32 / 100.0)
        }

        // Container query lengths — not yet implemented
        LengthValue::Cqw(_)
        | LengthValue::Cqh(_)
        | LengthValue::Cqi(_)
        | LengthValue::Cqb(_)
        | LengthValue::Cqmin(_)
        | LengthValue::Cqmax(_) => Subpixel::ZERO,
    }
}

/// Query the node's font-size in px. Defaults to 16.
fn query_font_size(styler: &dyn StylerAccess) -> f32 {
    styler
        .get_property(&PropertyId::FontSize)
        .map_or(16.0, |v| v.to_f32())
}

/// Query the root element's font-size in px. Defaults to 16.
fn query_root_font_size(styler: &dyn StylerAccess) -> f32 {
    let root = styler.root();
    root.get_property(&PropertyId::FontSize)
        .map_or(16.0, |v| v.to_f32())
}

/// Query the node's line-height in px.
/// Falls back to font-size if line-height is not set.
fn query_line_height(styler: &dyn StylerAccess) -> f32 {
    styler
        .get_property(&PropertyId::LineHeight)
        .map_or_else(|| query_font_size(styler), |v| v.to_f32())
}

/// Query the root element's line-height in px.
/// Falls back to root font-size if line-height is not set.
fn query_root_line_height(styler: &dyn StylerAccess) -> f32 {
    let root = styler.root();
    root.get_property(&PropertyId::LineHeight)
        .map_or_else(|| query_root_font_size(styler), |v| v.to_f32())
}
