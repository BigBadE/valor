//! `mix-blend-mode` compositing (CSS Compositing and Blending Level 1).
//!
//! An element with a non-`normal` `mix-blend-mode` is painted into an isolated
//! transparent layer (like `opacity`/`transform`), then blended onto the
//! backdrop with the separable/non-separable blend function `B(Cb, Cs)` per
//! the spec, using the source-over composite of the blended color.

use crate::Canvas;
use lightningcss::properties::Property;
use lightningcss::properties::PropertyId;
use lightningcss::properties::effects::BlendMode;
use rewrite_core::{Database, NodeId};

/// The element's `mix-blend-mode`, if set to something other than `normal`.
pub(crate) fn mix_blend_mode(db: &Database, node: NodeId) -> Option<BlendMode> {
    match db.get_property(node, &PropertyId::MixBlendMode) {
        Some(Property::MixBlendMode(m)) if !matches!(m, BlendMode::Normal) => Some(m),
        _ => None,
    }
}

/// Separable per-channel blend `B(cb, cs)` (all inputs 0..1).
fn separable(mode: BlendMode, cb: f32, cs: f32) -> f32 {
    match mode {
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => cb + cs - cb * cs,
        BlendMode::Overlay => hard_light(cs, cb),
        BlendMode::Darken => cb.min(cs),
        BlendMode::Lighten => cb.max(cs),
        BlendMode::ColorDodge => {
            if cb == 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs == 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::HardLight => hard_light(cb, cs),
        BlendMode::SoftLight => soft_light(cb, cs),
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => cb + cs - 2.0 * cb * cs,
        // Non-separable modes handled elsewhere; fall back to source.
        _ => cs,
    }
}

fn hard_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        cb * (2.0 * cs)
    } else {
        let cs2 = 2.0 * cs - 1.0;
        cb + cs2 - cb * cs2
    }
}

fn soft_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
    } else {
        let d = if cb <= 0.25 {
            ((16.0 * cb - 12.0) * cb + 4.0) * cb
        } else {
            cb.sqrt()
        };
        cb + (2.0 * cs - 1.0) * (d - cb)
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip_color(mut c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 {
        for v in &mut c {
            *v = l + (*v - l) * l / (l - n);
        }
    }
    if x > 1.0 {
        for v in &mut c {
            *v = l + (*v - l) * (1.0 - l) / (x - l);
        }
    }
    c
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    // Index min/mid/max.
    let mut idx = [0usize, 1, 2];
    idx.sort_by(|&a, &b| c[a].partial_cmp(&c[b]).unwrap());
    let (lo, mid, hi) = (idx[0], idx[1], idx[2]);
    let mut out = [0.0f32; 3];
    if c[hi] > c[lo] {
        out[mid] = (c[mid] - c[lo]) * s / (c[hi] - c[lo]);
        out[hi] = s;
    }
    out[lo] = 0.0;
    out
}

/// Non-separable blend for hue/saturation/color/luminosity.
fn non_separable(mode: BlendMode, cb: [f32; 3], cs: [f32; 3]) -> Option<[f32; 3]> {
    Some(match mode {
        BlendMode::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        BlendMode::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        BlendMode::Color => set_lum(cs, lum(cb)),
        BlendMode::Luminosity => set_lum(cb, lum(cs)),
        _ => return None,
    })
}

/// Composite an isolated `layer` (straight alpha) onto `dst` using `mode` and
/// `opacity`. Follows the general blend formula: the blended source color is
/// `(1 - ab)·Cs + ab·B(Cb, Cs)`, then source-over composited.
pub(crate) fn composite_blend(dst: &mut Canvas, layer: &Canvas, mode: BlendMode, opacity: f32) {
    if opacity <= 0.0 {
        return;
    }
    let n = (dst.width as usize) * (dst.height as usize);
    for i in 0..n {
        let sa = layer.data[i * 4 + 3] as f32 / 255.0 * opacity;
        if sa <= 0.0 {
            continue;
        }
        let da = dst.data[i * 4 + 3] as f32 / 255.0;
        let cb = [
            dst.data[i * 4] as f32 / 255.0,
            dst.data[i * 4 + 1] as f32 / 255.0,
            dst.data[i * 4 + 2] as f32 / 255.0,
        ];
        let cs = [
            layer.data[i * 4] as f32 / 255.0,
            layer.data[i * 4 + 1] as f32 / 255.0,
            layer.data[i * 4 + 2] as f32 / 255.0,
        ];
        let blended = if let Some(b) = non_separable(mode, cb, cs) {
            b
        } else {
            [
                separable(mode, cb[0], cs[0]),
                separable(mode, cb[1], cs[1]),
                separable(mode, cb[2], cs[2]),
            ]
        };
        // Mix backdrop with blended per backdrop alpha, then source-over.
        let mixed = [
            (1.0 - da) * cs[0] + da * blended[0],
            (1.0 - da) * cs[1] + da * blended[1],
            (1.0 - da) * cs[2] + da * blended[2],
        ];
        let (x, y) = ((i as u32 % dst.width) as i32, (i as u32 / dst.width) as i32);
        dst.blend(
            x,
            y,
            (mixed[0] * 255.0).round().clamp(0.0, 255.0) as u8,
            (mixed[1] * 255.0).round().clamp(0.0, 255.0) as u8,
            (mixed[2] * 255.0).round().clamp(0.0, 255.0) as u8,
            sa,
        );
    }
}
