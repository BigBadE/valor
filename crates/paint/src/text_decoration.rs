//! `text-decoration` line painting (CSS Text Decoration Level 3): underline,
//! overline, line-through, with color/style/thickness.
//!
//! The layout/paint pass rasterizes glyphs; this draws the decoration lines
//! over the same run. Positions come from font metrics approximations relative
//! to the run's baseline (which the text box places at `top + ascent`).

use crate::{Canvas, Clip, Rgba};
use lightningcss::properties::Property;
use lightningcss::properties::PropertyId;
use lightningcss::properties::text::{TextDecorationLine, TextDecorationStyle, TextDecorationThickness};
use rewrite_core::{Database, NodeId};

/// Resolved decoration to paint for a text run.
pub(crate) struct Decoration {
    pub line: TextDecorationLine,
    pub style: TextDecorationStyle,
    pub color: Rgba,
    pub thickness: f32,
}

/// Read `text-decoration-*` from the element the text inherits from. Returns
/// `None` if no lines are set.
pub(crate) fn resolve(
    db: &Database,
    node: NodeId,
    font_size: f32,
    text_color: Rgba,
) -> Option<Decoration> {
    let line = match db.get_property(node, &PropertyId::TextDecorationLine(Default::default())) {
        Some(Property::TextDecorationLine(l, _)) => l,
        _ => TextDecorationLine::empty(),
    };
    if line.is_empty()
        || (!line.contains(TextDecorationLine::Underline)
            && !line.contains(TextDecorationLine::Overline)
            && !line.contains(TextDecorationLine::LineThrough))
    {
        return None;
    }
    let style = match db.get_property(node, &PropertyId::TextDecorationStyle(Default::default())) {
        Some(Property::TextDecorationStyle(s, _)) => s,
        _ => TextDecorationStyle::Solid,
    };
    let color = match db.get_property(node, &PropertyId::TextDecorationColor(Default::default())) {
        Some(Property::TextDecorationColor(c, _)) => {
            crate::css_rgba(&c, Some(text_color)).unwrap_or(text_color)
        }
        _ => text_color,
    };
    let thickness = match db.get_property(node, &PropertyId::TextDecorationThickness) {
        Some(Property::TextDecorationThickness(TextDecorationThickness::LengthPercentage(lp))) => {
            crate::lp_px(&lp, font_size)
        }
        // auto / from-font: ~1/16 of font size, min 1px (matches Chrome's ~7.5%).
        _ => (font_size / 16.0).max(1.0),
    };
    Some(Decoration {
        line,
        style,
        color,
        thickness,
    })
}

/// Paint the decoration lines across `[x0, x1]` for a run whose baseline is at
/// `baseline` (device y), with `ascent`/`descent`/`font_size` metrics.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint(
    canvas: &mut Canvas,
    dec: &Decoration,
    x0: f32,
    x1: f32,
    baseline: f32,
    ascent: f32,
    font_size: f32,
    clip: Option<&Clip>,
) {
    if x1 <= x0 {
        return;
    }
    let t = dec.thickness.max(1.0);
    if dec.line.contains(TextDecorationLine::Underline) {
        // ~1 thickness below baseline.
        let y = baseline + (font_size * 0.12).max(t);
        line(canvas, dec, x0, x1, y, t, clip);
    }
    if dec.line.contains(TextDecorationLine::Overline) {
        let y = baseline - ascent + t * 0.5;
        line(canvas, dec, x0, x1, y, t, clip);
    }
    if dec.line.contains(TextDecorationLine::LineThrough) {
        // Center of the x-height region: roughly 0.29·ascent above baseline.
        let y = baseline - ascent * 0.29;
        line(canvas, dec, x0, x1, y, t, clip);
    }
}

fn blend_px(canvas: &mut Canvas, x: i32, y: i32, c: Rgba, cov: f32, clip: Option<&Clip>) {
    let mut a = c.3 * cov;
    if a <= 0.0 {
        return;
    }
    if let Some(cl) = clip {
        a *= cl.coverage(x as f32 + 0.5, y as f32 + 0.5);
        if a <= 0.0 {
            return;
        }
    }
    canvas.blend(x, y, c.0, c.1, c.2, a);
}

/// Draw one decoration line centered vertically at `yc`, thickness `t`.
fn line(canvas: &mut Canvas, dec: &Decoration, x0: f32, x1: f32, yc: f32, t: f32, clip: Option<&Clip>) {
    use TextDecorationStyle::*;
    let xa = x0.round() as i32;
    let xb = x1.round() as i32;
    match dec.style {
        Solid => solid_band(canvas, dec.color, xa, xb, yc, t, clip),
        Double => {
            // Two bands, each ~t/2, separated by ~t.
            let ht = (t / 2.0).max(1.0);
            solid_band(canvas, dec.color, xa, xb, yc - t, ht, clip);
            solid_band(canvas, dec.color, xa, xb, yc + t, ht, clip);
        }
        Dotted => dashed(canvas, dec.color, xa, xb, yc, t, t.max(1.0), t.max(1.0), clip),
        Dashed => {
            let dash = (t * 3.0).max(3.0);
            dashed(canvas, dec.color, xa, xb, yc, t, dash, dash, clip);
        }
        Wavy => wavy(canvas, dec.color, xa, xb, yc, t, clip),
    }
}

fn solid_band(canvas: &mut Canvas, c: Rgba, xa: i32, xb: i32, yc: f32, t: f32, clip: Option<&Clip>) {
    let top = yc - t * 0.5;
    let bot = yc + t * 0.5;
    let ya = top.floor() as i32;
    let yb = bot.ceil() as i32;
    for y in ya..yb {
        // Vertical coverage of this pixel row within [top, bot].
        let cov = ((y as f32 + 1.0).min(bot) - (y as f32).max(top)).clamp(0.0, 1.0);
        if cov <= 0.0 {
            continue;
        }
        for x in xa..xb {
            blend_px(canvas, x, y, c, cov, clip);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dashed(
    canvas: &mut Canvas,
    c: Rgba,
    xa: i32,
    xb: i32,
    yc: f32,
    t: f32,
    on: f32,
    off: f32,
    clip: Option<&Clip>,
) {
    let period = on + off;
    let top = (yc - t * 0.5).floor() as i32;
    let bot = (yc + t * 0.5).ceil() as i32;
    for x in xa..xb {
        let phase = ((x - xa) as f32) % period;
        if phase < on {
            for y in top..bot {
                blend_px(canvas, x, y, c, 1.0, clip);
            }
        }
    }
}

fn wavy(canvas: &mut Canvas, c: Rgba, xa: i32, xb: i32, yc: f32, t: f32, clip: Option<&Clip>) {
    let amp = (t * 1.5).max(2.0);
    let wavelength = (amp * 4.0).max(6.0);
    for x in xa..xb {
        let phase = (x - xa) as f32 / wavelength * std::f32::consts::TAU;
        let cy = yc + phase.sin() * amp * 0.5;
        let top = (cy - t * 0.5).floor() as i32;
        let bot = (cy + t * 0.5).ceil() as i32;
        for y in top..bot {
            blend_px(canvas, x, y, c, 1.0, clip);
        }
    }
}
