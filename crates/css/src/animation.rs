//! CSS transitions and animations.
//!
//! The [`Animator`] owns all time-varying style state for a page:
//!
//! - **Transitions**: when a computed value changes on a node whose
//!   `transition-*` configuration covers the property, the styler calls
//!   [`Animator::maybe_start_transition`] with the old and new values. The
//!   animator interpolates from old to new over the configured duration.
//! - **Animations**: when `animation-name` lands on a node (initial cascade or
//!   a later restyle), the styler calls [`Animator::observe_property`], which
//!   registers the node's animations against the `@keyframes` rules collected
//!   at parse time.
//!
//! Interpolated values are written into the [`Database`]'s *override* overlay
//! ([`Database::set_override`]) each clock tick, so both layout (styler
//! context reads) and paint (direct db reads) see the animated value while the
//! cascade keeps the underlying target. The app frame loop drives
//! [`Animator::tick`] with the document clock (ms); the returned change set is
//! what the caller must invalidate.
//!
//! Determinism at t=0: the styler applies each animation's state *at the
//! current clock* the moment it is registered, so a static snapshot (the
//! fixture harness) reflects time zero — `animation-play-state: paused` and
//! `animation-fill-mode: backwards` states render identically to Chrome
//! without ever advancing the clock.

use lightningcss::properties::animation::{
    AnimationDirection, AnimationFillMode, AnimationIterationCount, AnimationName,
    AnimationPlayState,
};
use lightningcss::properties::border::BorderSideWidth;
use lightningcss::properties::size::{MaxSize, Size};
use lightningcss::properties::transform::{Transform, TransformList};
use lightningcss::properties::{Property, PropertyId};
use lightningcss::traits::ToCss;
use lightningcss::values::alpha::AlphaValue;
use lightningcss::values::angle::Angle;
use lightningcss::values::color::{CssColor, RGBA};
use lightningcss::values::length::{Length, LengthPercentageOrAuto, LengthValue};
use lightningcss::values::percentage::{DimensionPercentage, NumberOrPercentage, Percentage};
use lightningcss::values::time::Time;
use rewrite_core::{Database, NodeId};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Timing functions
// ─────────────────────────────────────────────────────────────────────────────

/// A resolved easing (timing) function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Timing {
    /// Straight line: output = input.
    Linear,
    /// A cubic Bézier with control points `(x1, y1)` and `(x2, y2)`.
    CubicBezier {
        /// x of the first control point (clamped to `[0, 1]`).
        x1: f32,
        /// y of the first control point.
        y1: f32,
        /// x of the second control point (clamped to `[0, 1]`).
        x2: f32,
        /// y of the second control point.
        y2: f32,
    },
    /// `steps(count)`: `jump_start` selects `jump-start` (rises at the start of
    /// each interval) vs the default `jump-end`.
    Steps {
        /// Number of intervals.
        count: i32,
        /// Whether the step rises at the start of each interval.
        jump_start: bool,
    },
}

impl Timing {
    /// The `ease` keyword: `cubic-bezier(0.25, 0.1, 0.25, 1)`.
    pub const EASE: Self = Self::CubicBezier {
        x1: 0.25,
        y1: 0.1,
        x2: 0.25,
        y2: 1.0,
    };

    /// Resolve a lightningcss [`EasingFunction`] to a [`Timing`].
    ///
    /// [`EasingFunction`]: lightningcss::values::easing::EasingFunction
    pub fn from_easing(easing: &lightningcss::values::easing::EasingFunction) -> Self {
        use lightningcss::values::easing::{EasingFunction as E, StepPosition};
        match easing {
            E::Linear => Self::Linear,
            E::Ease => Self::EASE,
            E::EaseIn => Self::CubicBezier {
                x1: 0.42,
                y1: 0.0,
                x2: 1.0,
                y2: 1.0,
            },
            E::EaseOut => Self::CubicBezier {
                x1: 0.0,
                y1: 0.0,
                x2: 0.58,
                y2: 1.0,
            },
            E::EaseInOut => Self::CubicBezier {
                x1: 0.42,
                y1: 0.0,
                x2: 0.58,
                y2: 1.0,
            },
            E::CubicBezier { x1, y1, x2, y2 } => Self::CubicBezier {
                x1: *x1,
                y1: *y1,
                x2: *x2,
                y2: *y2,
            },
            E::Steps { count, position } => Self::Steps {
                count: (*count).max(1),
                jump_start: matches!(position, StepPosition::Start),
            },
        }
    }

    /// Evaluate the timing function at input progress `x` (clamped to `[0,1]`).
    pub fn eval(self, x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        match self {
            Self::Linear => x,
            Self::CubicBezier { x1, y1, x2, y2 } => {
                if x <= 0.0 {
                    return 0.0;
                }
                if x >= 1.0 {
                    return 1.0;
                }
                let t = bezier_solve_t(x, x1.clamp(0.0, 1.0), x2.clamp(0.0, 1.0));
                bezier_sample(t, y1, y2)
            }
            Self::Steps { count, jump_start } => {
                #[allow(clippy::cast_precision_loss)]
                let n = count.max(1) as f32;
                let step = if jump_start {
                    (x * n).floor() + 1.0
                } else {
                    (x * n).floor()
                };
                if x >= 1.0 {
                    1.0
                } else {
                    (step / n).clamp(0.0, 1.0)
                }
            }
        }
    }
}

/// Sample one coordinate of the unit cubic Bézier `(0,0) (p1) (p2) (1,1)`.
fn bezier_sample(t: f32, p1: f32, p2: f32) -> f32 {
    // B(t) = 3(1-t)²t·p1 + 3(1-t)t²·p2 + t³
    let omt = 1.0 - t;
    3.0 * omt * omt * t * p1 + 3.0 * omt * t * t * p2 + t * t * t
}

/// Solve `x(t) = x` for `t` on the unit Bézier x-curve via Newton iterations
/// with a bisection fallback (the classic Chromium/Firefox approach).
fn bezier_solve_t(x: f32, x1: f32, x2: f32) -> f32 {
    // Newton–Raphson: fast for well-behaved curves.
    let mut t = x;
    for _ in 0..8 {
        let err = bezier_sample(t, x1, x2) - x;
        if err.abs() < 1e-6 {
            return t;
        }
        // dx/dt of the unit Bézier.
        let omt = 1.0 - t;
        let d = 3.0 * omt * omt * x1 + 6.0 * omt * t * (x2 - x1) + 3.0 * t * t * (1.0 - x2);
        if d.abs() < 1e-6 {
            break;
        }
        t -= err / d;
    }
    // Bisection fallback (guaranteed convergence: x(t) is monotone).
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    t = x;
    for _ in 0..32 {
        let sample = bezier_sample(t, x1, x2);
        if (sample - x).abs() < 1e-6 {
            break;
        }
        if sample < x {
            lo = t;
        } else {
            hi = t;
        }
        t = (lo + hi) / 2.0;
    }
    t
}

// ─────────────────────────────────────────────────────────────────────────────
// Value interpolation
// ─────────────────────────────────────────────────────────────────────────────

/// Whether a property is one this engine can animate (interpolate).
pub fn is_animatable(prop_id: &PropertyId<'static>) -> bool {
    matches!(
        prop_id,
        PropertyId::Opacity
            | PropertyId::Color
            | PropertyId::BackgroundColor
            | PropertyId::BorderTopColor
            | PropertyId::BorderRightColor
            | PropertyId::BorderBottomColor
            | PropertyId::BorderLeftColor
            | PropertyId::Width
            | PropertyId::Height
            | PropertyId::MinWidth
            | PropertyId::MinHeight
            | PropertyId::MaxWidth
            | PropertyId::MaxHeight
            | PropertyId::MarginTop
            | PropertyId::MarginRight
            | PropertyId::MarginBottom
            | PropertyId::MarginLeft
            | PropertyId::PaddingTop
            | PropertyId::PaddingRight
            | PropertyId::PaddingBottom
            | PropertyId::PaddingLeft
            | PropertyId::Top
            | PropertyId::Right
            | PropertyId::Bottom
            | PropertyId::Left
            | PropertyId::BorderTopWidth
            | PropertyId::BorderRightWidth
            | PropertyId::BorderBottomWidth
            | PropertyId::BorderLeftWidth
            | PropertyId::FontSize
            | PropertyId::Transform(_)
    )
}

/// Linear interpolation.
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Interpolate two `DimensionPercentage<LengthValue>`s when they share a unit
/// shape (both px dimensions or both percentages). `None` → not interpolable.
fn lerp_dim_pct(
    a: &DimensionPercentage<LengthValue>,
    b: &DimensionPercentage<LengthValue>,
    t: f32,
) -> Option<DimensionPercentage<LengthValue>> {
    match (a, b) {
        (DimensionPercentage::Dimension(la), DimensionPercentage::Dimension(lb)) => {
            let (pa, pb) = (la.to_px()?, lb.to_px()?);
            Some(DimensionPercentage::Dimension(LengthValue::Px(lerp(
                pa, pb, t,
            ))))
        }
        (DimensionPercentage::Percentage(pa), DimensionPercentage::Percentage(pb)) => Some(
            DimensionPercentage::Percentage(Percentage(lerp(pa.0, pb.0, t))),
        ),
        _ => None,
    }
}

/// Interpolate two `LengthPercentageOrAuto`s (auto is not interpolable).
fn lerp_lpa(
    a: &LengthPercentageOrAuto,
    b: &LengthPercentageOrAuto,
    t: f32,
) -> Option<LengthPercentageOrAuto> {
    match (a, b) {
        (
            LengthPercentageOrAuto::LengthPercentage(la),
            LengthPercentageOrAuto::LengthPercentage(lb),
        ) => Some(LengthPercentageOrAuto::LengthPercentage(lerp_dim_pct(
            la, lb, t,
        )?)),
        _ => None,
    }
}

/// Interpolate two `Size`s (only the length/percentage forms).
fn lerp_size(a: &Size, b: &Size, t: f32) -> Option<Size> {
    match (a, b) {
        (Size::LengthPercentage(la), Size::LengthPercentage(lb)) => {
            Some(Size::LengthPercentage(lerp_dim_pct(la, lb, t)?))
        }
        _ => None,
    }
}

/// Interpolate two colors in sRGB space with premultiplied alpha (matching
/// browser behavior for legacy sRGB colors). Only fully-resolved RGBA colors
/// interpolate; anything else falls back to discrete.
fn lerp_color(a: &CssColor, b: &CssColor, t: f32) -> Option<CssColor> {
    let (CssColor::RGBA(ca), CssColor::RGBA(cb)) = (a, b) else {
        return None;
    };
    let (aa, ab) = (ca.alpha_f32(), cb.alpha_f32());
    let alpha = lerp(aa, ab, t);
    let channel = |xa: u8, xb: u8| -> f32 {
        // Premultiply, lerp, un-premultiply.
        let pa = f32::from(xa) * aa;
        let pb = f32::from(xb) * ab;
        let p = lerp(pa, pb, t);
        if alpha <= f32::EPSILON {
            0.0
        } else {
            p / alpha
        }
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let quant = |v: f32| -> u8 { v.round().clamp(0.0, 255.0) as u8 };
    Some(CssColor::RGBA(RGBA::new(
        quant(channel(ca.red, cb.red)),
        quant(channel(ca.green, cb.green)),
        quant(channel(ca.blue, cb.blue)),
        alpha,
    )))
}

/// Interpolate two angles (degrees).
fn lerp_angle(a: &Angle, b: &Angle, t: f32) -> Angle {
    Angle::Deg(lerp(a.to_degrees(), b.to_degrees(), t))
}

/// Interpolate two `NumberOrPercentage`s as scale factors.
fn lerp_nop(a: &NumberOrPercentage, b: &NumberOrPercentage, t: f32) -> NumberOrPercentage {
    let num = |v: &NumberOrPercentage| match v {
        NumberOrPercentage::Number(n) => *n,
        NumberOrPercentage::Percentage(p) => p.0,
    };
    NumberOrPercentage::Number(lerp(num(a), num(b), t))
}

/// Interpolate two transform lists function-by-function. Lists interpolate
/// only when they pair the same function shapes positionally (per CSS
/// Transforms §12 without the matrix-decomposition fallback); otherwise `None`
/// (caller falls back to a discrete swap).
fn lerp_transform_list(a: &TransformList, b: &TransformList, t: f32) -> Option<TransformList> {
    if a.0.len() != b.0.len() {
        return None;
    }
    let mut out = Vec::with_capacity(a.0.len());
    for (fa, fb) in a.0.iter().zip(b.0.iter()) {
        let item = match (fa, fb) {
            (Transform::Translate(xa, ya), Transform::Translate(xb, yb)) => {
                Transform::Translate(lerp_dim_pct(xa, xb, t)?, lerp_dim_pct(ya, yb, t)?)
            }
            (Transform::TranslateX(xa), Transform::TranslateX(xb)) => {
                Transform::TranslateX(lerp_dim_pct(xa, xb, t)?)
            }
            (Transform::TranslateY(ya), Transform::TranslateY(yb)) => {
                Transform::TranslateY(lerp_dim_pct(ya, yb, t)?)
            }
            (Transform::Scale(xa, ya), Transform::Scale(xb, yb)) => {
                Transform::Scale(lerp_nop(xa, xb, t), lerp_nop(ya, yb, t))
            }
            (Transform::ScaleX(xa), Transform::ScaleX(xb)) => {
                Transform::ScaleX(lerp_nop(xa, xb, t))
            }
            (Transform::ScaleY(ya), Transform::ScaleY(yb)) => {
                Transform::ScaleY(lerp_nop(ya, yb, t))
            }
            (Transform::Rotate(aa), Transform::Rotate(ab)) => {
                Transform::Rotate(lerp_angle(aa, ab, t))
            }
            (Transform::RotateZ(aa), Transform::RotateZ(ab)) => {
                Transform::RotateZ(lerp_angle(aa, ab, t))
            }
            (Transform::Skew(xa, ya), Transform::Skew(xb, yb)) => {
                Transform::Skew(lerp_angle(xa, xb, t), lerp_angle(ya, yb, t))
            }
            (Transform::SkewX(aa), Transform::SkewX(ab)) => Transform::SkewX(lerp_angle(aa, ab, t)),
            (Transform::SkewY(aa), Transform::SkewY(ab)) => Transform::SkewY(lerp_angle(aa, ab, t)),
            _ => return None,
        };
        out.push(item);
    }
    Some(TransformList(out))
}

/// Interpolate two `BorderSideWidth`s (only explicit px lengths).
fn lerp_border_width(a: &BorderSideWidth, b: &BorderSideWidth, t: f32) -> Option<BorderSideWidth> {
    match (a, b) {
        (
            BorderSideWidth::Length(Length::Value(la)),
            BorderSideWidth::Length(Length::Value(lb)),
        ) => Some(BorderSideWidth::Length(Length::Value(LengthValue::Px(
            lerp(la.to_px()?, lb.to_px()?, t),
        )))),
        _ => None,
    }
}

/// Interpolate between two property values at eased progress `t` (`0` = from,
/// `1` = to). Values whose shapes can't interpolate numerically fall back to a
/// **discrete** swap at `t = 0.5`, per the CSS interpolation rules for
/// non-interpolable pairs. Returns `None` when the two properties are not the
/// same property, which callers treat as "no animated value".
pub fn interpolate_property(
    from: &Property<'static>,
    to: &Property<'static>,
    t: f32,
) -> Option<Property<'static>> {
    use Property as P;
    let discrete = || {
        if t < 0.5 {
            Some(from.clone())
        } else {
            Some(to.clone())
        }
    };
    if from.property_id() != to.property_id() {
        return None;
    }
    let out = match (from, to) {
        (P::Opacity(a), P::Opacity(b)) => {
            Some(P::Opacity(AlphaValue(lerp(a.0, b.0, t).clamp(0.0, 1.0))))
        }
        (P::Color(a), P::Color(b)) => lerp_color(a, b, t).map(P::Color),
        (P::BackgroundColor(a), P::BackgroundColor(b)) => {
            lerp_color(a, b, t).map(P::BackgroundColor)
        }
        (P::BorderTopColor(a), P::BorderTopColor(b)) => lerp_color(a, b, t).map(P::BorderTopColor),
        (P::BorderRightColor(a), P::BorderRightColor(b)) => {
            lerp_color(a, b, t).map(P::BorderRightColor)
        }
        (P::BorderBottomColor(a), P::BorderBottomColor(b)) => {
            lerp_color(a, b, t).map(P::BorderBottomColor)
        }
        (P::BorderLeftColor(a), P::BorderLeftColor(b)) => {
            lerp_color(a, b, t).map(P::BorderLeftColor)
        }
        (P::Width(a), P::Width(b)) => lerp_size(a, b, t).map(P::Width),
        (P::Height(a), P::Height(b)) => lerp_size(a, b, t).map(P::Height),
        (P::MinWidth(a), P::MinWidth(b)) => lerp_size(a, b, t).map(P::MinWidth),
        (P::MinHeight(a), P::MinHeight(b)) => lerp_size(a, b, t).map(P::MinHeight),
        (P::MaxWidth(MaxSize::LengthPercentage(a)), P::MaxWidth(MaxSize::LengthPercentage(b))) => {
            lerp_dim_pct(a, b, t).map(|v| P::MaxWidth(MaxSize::LengthPercentage(v)))
        }
        (
            P::MaxHeight(MaxSize::LengthPercentage(a)),
            P::MaxHeight(MaxSize::LengthPercentage(b)),
        ) => lerp_dim_pct(a, b, t).map(|v| P::MaxHeight(MaxSize::LengthPercentage(v))),
        (P::MarginTop(a), P::MarginTop(b)) => lerp_lpa(a, b, t).map(P::MarginTop),
        (P::MarginRight(a), P::MarginRight(b)) => lerp_lpa(a, b, t).map(P::MarginRight),
        (P::MarginBottom(a), P::MarginBottom(b)) => lerp_lpa(a, b, t).map(P::MarginBottom),
        (P::MarginLeft(a), P::MarginLeft(b)) => lerp_lpa(a, b, t).map(P::MarginLeft),
        (P::PaddingTop(a), P::PaddingTop(b)) => lerp_lpa(a, b, t).map(P::PaddingTop),
        (P::PaddingRight(a), P::PaddingRight(b)) => lerp_lpa(a, b, t).map(P::PaddingRight),
        (P::PaddingBottom(a), P::PaddingBottom(b)) => lerp_lpa(a, b, t).map(P::PaddingBottom),
        (P::PaddingLeft(a), P::PaddingLeft(b)) => lerp_lpa(a, b, t).map(P::PaddingLeft),
        (P::Top(a), P::Top(b)) => lerp_lpa(a, b, t).map(P::Top),
        (P::Right(a), P::Right(b)) => lerp_lpa(a, b, t).map(P::Right),
        (P::Bottom(a), P::Bottom(b)) => lerp_lpa(a, b, t).map(P::Bottom),
        (P::Left(a), P::Left(b)) => lerp_lpa(a, b, t).map(P::Left),
        (P::BorderTopWidth(a), P::BorderTopWidth(b)) => {
            lerp_border_width(a, b, t).map(P::BorderTopWidth)
        }
        (P::BorderRightWidth(a), P::BorderRightWidth(b)) => {
            lerp_border_width(a, b, t).map(P::BorderRightWidth)
        }
        (P::BorderBottomWidth(a), P::BorderBottomWidth(b)) => {
            lerp_border_width(a, b, t).map(P::BorderBottomWidth)
        }
        (P::BorderLeftWidth(a), P::BorderLeftWidth(b)) => {
            lerp_border_width(a, b, t).map(P::BorderLeftWidth)
        }
        (
            P::FontSize(lightningcss::properties::font::FontSize::Length(a)),
            P::FontSize(lightningcss::properties::font::FontSize::Length(b)),
        ) => lerp_dim_pct(a, b, t)
            .map(|v| P::FontSize(lightningcss::properties::font::FontSize::Length(v))),
        (P::Transform(a, vp), P::Transform(b, _)) => {
            lerp_transform_list(a, b, t).map(|list| P::Transform(list, *vp))
        }
        _ => None,
    };
    out.map_or_else(discrete, Some)
}

// ─────────────────────────────────────────────────────────────────────────────
// Keyframes
// ─────────────────────────────────────────────────────────────────────────────

/// One keyframe: an offset in `[0, 1]` and the properties it sets.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Position along the animation, `0.0` = `from`, `1.0` = `to`.
    pub offset: f32,
    /// The properties this keyframe sets (longhand-expanded).
    pub props: Vec<Property<'static>>,
}

/// A parsed `@keyframes` rule: frames sorted by offset.
#[derive(Debug, Clone, Default)]
pub struct Keyframes {
    /// The keyframes, sorted ascending by offset.
    pub frames: Vec<Frame>,
}

impl Keyframes {
    /// Every distinct animatable property id any frame sets.
    fn animated_prop_ids(&self) -> Vec<PropertyId<'static>> {
        let mut ids: Vec<PropertyId<'static>> = Vec::new();
        for frame in &self.frames {
            for prop in &frame.props {
                let pid = prop.property_id();
                if is_animatable(&pid) && !ids.contains(&pid) {
                    ids.push(pid);
                }
            }
        }
        ids
    }

    /// The value of `pid` at `offset`, if a frame at exactly that offset sets it.
    fn value_in_frame<'f>(
        frame: &'f Frame,
        pid: &PropertyId<'static>,
    ) -> Option<&'f Property<'static>> {
        frame.props.iter().find(|p| p.property_id() == *pid)
    }

    /// Sample property `pid` at progress `p` (`[0,1]`), easing each keyframe
    /// segment with `timing`. `base` is the underlying (non-animated) value,
    /// used for implicit 0%/100% frames that don't set the property.
    fn sample(
        &self,
        pid: &PropertyId<'static>,
        p: f32,
        timing: Timing,
        base: Option<&Property<'static>>,
    ) -> Option<Property<'static>> {
        // Collect the explicit (offset, value) stops for this property.
        let mut stops: Vec<(f32, &Property<'static>)> = Vec::new();
        for frame in &self.frames {
            if let Some(v) = Self::value_in_frame(frame, pid) {
                stops.push((frame.offset, v));
            }
        }
        if stops.is_empty() {
            return None;
        }
        // Build the effective stop list: implicit 0% / 100% frames come from
        // the underlying computed value (`base`) when the property has no
        // explicit stop there; without a usable base (e.g. `width: auto`),
        // clamp to the nearest explicit stop.
        let first = stops[0];
        let last = stops[stops.len() - 1];
        let mut eff: Vec<(f32, &Property<'static>)> = Vec::new();
        if first.0 > 0.0 {
            eff.push((0.0, base.unwrap_or(first.1)));
        }
        eff.extend(stops.iter().copied());
        if last.0 < 1.0 {
            eff.push((1.0, base.unwrap_or(last.1)));
        }
        // Find the bracketing segment.
        let p = p.clamp(0.0, 1.0);
        let mut seg = 0;
        for i in 0..eff.len() - 1 {
            if p >= eff[i].0 {
                seg = i;
            }
        }
        let (o1, v1) = eff[seg];
        let (o2, v2) = eff[(seg + 1).min(eff.len() - 1)];
        if o2 <= o1 {
            return Some(v2.clone());
        }
        let local = ((p - o1) / (o2 - o1)).clamp(0.0, 1.0);
        interpolate_property(v1, v2, timing.eval(local))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Running state
// ─────────────────────────────────────────────────────────────────────────────

/// A transition in flight on one `(node, property)`.
#[derive(Debug, Clone)]
struct RunningTransition {
    /// Clock time (ms) the triggering style change happened.
    start_ms: f64,
    /// `transition-delay` in ms.
    delay_ms: f64,
    /// `transition-duration` in ms.
    duration_ms: f64,
    /// Easing over the whole transition.
    timing: Timing,
    /// Value at the start (the pre-change computed value, or the mid-flight
    /// animated value when retargeted).
    from: Property<'static>,
    /// Target value (also stored in the cascade).
    to: Property<'static>,
}

/// One animation instance running on a node.
#[derive(Debug, Clone)]
struct RunningAnimation {
    /// `@keyframes` name.
    name: String,
    /// Clock time (ms) the animation was applied to the node.
    start_ms: f64,
    /// `animation-duration` in ms.
    duration_ms: f64,
    /// `animation-delay` in ms.
    delay_ms: f64,
    /// `animation-timing-function` (applied per keyframe segment).
    timing: Timing,
    /// `animation-iteration-count` (`None` = infinite).
    iterations: Option<f32>,
    direction: AnimationDirection,
    fill_mode: AnimationFillMode,
    /// `animation-play-state: paused` freezes the animation at its start.
    paused: bool,
}

impl RunningAnimation {
    /// The animation's progress within an iteration at clock `now`, already
    /// direction-mapped, or `None` when the animation currently has no effect
    /// (before delay without backwards fill / after the end without forwards
    /// fill). The bool is `true` while the animation is still running (so the
    /// caller keeps ticking).
    fn progress(&self, now_ms: f64) -> (Option<f32>, bool) {
        let elapsed = if self.paused {
            0.0
        } else {
            now_ms - self.start_ms - self.delay_ms
        };
        let fills_backwards = matches!(
            self.fill_mode,
            AnimationFillMode::Backwards | AnimationFillMode::Both
        );
        let fills_forwards = matches!(
            self.fill_mode,
            AnimationFillMode::Forwards | AnimationFillMode::Both
        );
        if self.paused {
            // Frozen at the start of the first iteration (pause-at-load).
            return (Some(self.map_direction(0, 0.0)), false);
        }
        if elapsed < 0.0 {
            // In the delay phase: backwards fill shows the first frame.
            let value = fills_backwards.then(|| self.map_direction(0, 0.0));
            return (value, true);
        }
        if self.duration_ms <= 0.0 {
            // Zero duration: instantly finished.
            let value = fills_forwards.then(|| self.end_progress());
            return (value, false);
        }
        let raw_iter = elapsed / self.duration_ms;
        if let Some(count) = self.iterations
            && raw_iter >= f64::from(count)
        {
            let value = fills_forwards.then(|| self.end_progress());
            return (value, false);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let iter_idx = raw_iter.floor() as u32;
        #[allow(clippy::cast_possible_truncation)]
        let frac = (raw_iter - raw_iter.floor()) as f32;
        (Some(self.map_direction(iter_idx, frac)), true)
    }

    /// The direction-mapped progress at the very end of the animation.
    fn end_progress(&self) -> f32 {
        let count = self.iterations.unwrap_or(1.0).max(0.0);
        // The last iteration index; a fractional count ends mid-iteration.
        let whole = count.ceil().max(1.0) - 1.0;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let iter_idx = whole as u32;
        let frac = count - whole;
        self.map_direction(iter_idx, frac.clamp(0.0, 1.0))
    }

    /// Map an in-iteration fraction through `animation-direction`.
    fn map_direction(&self, iter_idx: u32, frac: f32) -> f32 {
        let reversed = match self.direction {
            AnimationDirection::Normal => false,
            AnimationDirection::Reverse => true,
            AnimationDirection::Alternate => iter_idx % 2 == 1,
            AnimationDirection::AlternateReverse => iter_idx % 2 == 0,
        };
        if reversed { 1.0 - frac } else { frac }
    }
}

/// The outcome of one animation clock tick.
#[derive(Debug, Default)]
pub struct TickResult {
    /// `(node, property)` whose animated value changed this tick (override
    /// written); the caller invalidates layout for the layout-affecting ones.
    pub changed: Vec<(NodeId, Property<'static>)>,
    /// `(node, prop_id)` whose animated override ended this tick (value
    /// reverted to the cascade); the caller invalidates these too.
    pub removed: Vec<(NodeId, PropertyId<'static>)>,
    /// Whether any transition/animation is still running (the caller keeps
    /// scheduling frames while true).
    pub active: bool,
}

/// All animation/transition state for one page. Shared behind the `Styler`.
#[derive(Debug, Default)]
pub struct Animator {
    /// `@keyframes` rules by name (last definition wins, per CSS).
    keyframes: dashmap::DashMap<String, std::sync::Arc<Keyframes>>,
    /// In-flight transitions keyed by `(node, property name)`.
    transitions: Mutex<Vec<((u32, String), RunningTransition)>>,
    /// Running animations per node.
    animations: Mutex<Vec<(u32, Vec<RunningAnimation>)>>,
    /// Current document clock in ms (f64 bits), advanced by `tick`.
    clock_ms: AtomicU64,
    /// Fast gate: any animation/transition state ever created.
    any_state: AtomicBool,
}

impl Animator {
    /// The current animation clock (ms).
    pub fn clock_ms(&self) -> f64 {
        f64::from_bits(self.clock_ms.load(Ordering::Relaxed))
    }

    /// Whether the page currently has any animation/transition state.
    pub fn has_state(&self) -> bool {
        self.any_state.load(Ordering::Relaxed)
    }

    /// Register a `@keyframes` rule (from the CSS parser). Later definitions
    /// of the same name replace earlier ones.
    pub fn add_keyframes(&self, name: String, frames: Keyframes) {
        self.keyframes.insert(name, std::sync::Arc::new(frames));
    }

    /// Read a node's transition configuration from the cascade: the stored
    /// `transition-*` longhands, list-cycled per CSS. Returns
    /// `(property-or-all, duration_ms, delay_ms, timing)` tuples.
    #[allow(clippy::type_complexity)]
    fn transition_config(
        node: NodeId,
        db: &Database,
    ) -> Vec<(Option<PropertyId<'static>>, f64, f64, Timing)> {
        use lightningcss::vendor_prefix::VendorPrefix;
        let vp = VendorPrefix::None;
        let props = match db.get_property_base(node, &PropertyId::TransitionProperty(vp)) {
            Some(Property::TransitionProperty(list, _)) => list.iter().cloned().collect::<Vec<_>>(),
            _ => return Vec::new(),
        };
        let durations: Vec<f64> =
            match db.get_property_base(node, &PropertyId::TransitionDuration(vp)) {
                Some(Property::TransitionDuration(list, _)) => {
                    list.iter().map(|t| f64::from(t.to_ms())).collect()
                }
                _ => vec![0.0],
            };
        let delays: Vec<f64> = match db.get_property_base(node, &PropertyId::TransitionDelay(vp)) {
            Some(Property::TransitionDelay(list, _)) => {
                list.iter().map(|t| f64::from(t.to_ms())).collect()
            }
            _ => vec![0.0],
        };
        let timings: Vec<Timing> =
            match db.get_property_base(node, &PropertyId::TransitionTimingFunction(vp)) {
                Some(Property::TransitionTimingFunction(list, _)) => {
                    list.iter().map(Timing::from_easing).collect()
                }
                _ => vec![Timing::EASE],
            };
        let cycle =
            |v: &Vec<f64>, i: usize| -> f64 { if v.is_empty() { 0.0 } else { v[i % v.len()] } };
        props
            .into_iter()
            .enumerate()
            .map(|(i, pid)| {
                let pid = if matches!(pid, PropertyId::All) {
                    None
                } else {
                    Some(pid)
                };
                let timing = if timings.is_empty() {
                    Timing::EASE
                } else {
                    timings[i % timings.len()]
                };
                (pid, cycle(&durations, i), cycle(&delays, i), timing)
            })
            .collect()
    }

    /// Called by the styler when a computed value changed on `node` (after the
    /// cascade is final). Starts a transition when the node's `transition-*`
    /// configuration covers the property and both endpoints interpolate.
    pub fn maybe_start_transition(
        &self,
        node: NodeId,
        old: &Property<'static>,
        new: &Property<'static>,
        db: &Database,
    ) {
        let prop_id = new.property_id();
        if !is_animatable(&prop_id) || old == new {
            return;
        }
        let configs = Self::transition_config(node, db);
        let Some((_, duration_ms, delay_ms, timing)) = configs
            .into_iter()
            .find(|(pid, ..)| pid.as_ref().is_none_or(|p| *p == prop_id))
        else {
            return;
        };
        if duration_ms <= 0.0 && delay_ms <= 0.0 {
            return;
        }
        let key = (node.0, prop_name(&prop_id));
        let now = self.clock_ms();
        // Retarget: if a transition is already running on this property, start
        // from its current animated value instead of the (stale) cascade `old`.
        let from = db
            .get_property(node, &prop_id)
            .filter(|current| current != new)
            .unwrap_or_else(|| old.clone());
        let running = RunningTransition {
            start_ms: now,
            delay_ms,
            duration_ms,
            timing,
            from: from.clone(),
            to: new.clone(),
        };
        let mut transitions = self.transitions.lock().expect("transitions lock");
        transitions.retain(|(k, _)| *k != key);
        transitions.push((key, running));
        drop(transitions);
        self.any_state.store(true, Ordering::Relaxed);
        // Pin the starting value immediately so the first painted frame after
        // the change shows `from`, not a jump to `to`.
        db.set_override(node, from);
    }

    /// Observe a property landing in the cascade. `animation-name` (and the
    /// other `animation-*` longhands) rebuild the node's running animations;
    /// everything else is ignored. The state at the *current* clock is applied
    /// immediately so a static snapshot (t = 0) reflects the animation.
    pub fn observe_property(&self, node: NodeId, property: &Property<'static>, db: &Database) {
        if !matches!(
            property,
            Property::AnimationName(..)
                | Property::AnimationDuration(..)
                | Property::AnimationTimingFunction(..)
                | Property::AnimationIterationCount(..)
                | Property::AnimationDirection(..)
                | Property::AnimationPlayState(..)
                | Property::AnimationDelay(..)
                | Property::AnimationFillMode(..)
        ) {
            return;
        }
        self.rebuild_animations(node, db);
    }

    /// Re-derive `node`'s running animations from its stored `animation-*`
    /// longhands, preserving start times of animations that keep their name.
    fn rebuild_animations(&self, node: NodeId, db: &Database) {
        use lightningcss::vendor_prefix::VendorPrefix;
        let vp = VendorPrefix::None;
        let names: Vec<Option<String>> =
            match db.get_property_base(node, &PropertyId::AnimationName(vp)) {
                Some(Property::AnimationName(list, _)) => list
                    .iter()
                    .map(|n| match n {
                        AnimationName::None => None,
                        AnimationName::Ident(ident) => Some(ident.0.to_string()),
                        AnimationName::String(s) => Some(s.to_string()),
                    })
                    .collect(),
                _ => Vec::new(),
            };
        let durations: Vec<f64> =
            match db.get_property_base(node, &PropertyId::AnimationDuration(vp)) {
                Some(Property::AnimationDuration(list, _)) => {
                    list.iter().map(|t: &Time| f64::from(t.to_ms())).collect()
                }
                _ => vec![0.0],
            };
        let delays: Vec<f64> = match db.get_property_base(node, &PropertyId::AnimationDelay(vp)) {
            Some(Property::AnimationDelay(list, _)) => {
                list.iter().map(|t: &Time| f64::from(t.to_ms())).collect()
            }
            _ => vec![0.0],
        };
        let timings: Vec<Timing> =
            match db.get_property_base(node, &PropertyId::AnimationTimingFunction(vp)) {
                Some(Property::AnimationTimingFunction(list, _)) => {
                    list.iter().map(Timing::from_easing).collect()
                }
                _ => vec![Timing::EASE],
            };
        let iterations: Vec<Option<f32>> =
            match db.get_property_base(node, &PropertyId::AnimationIterationCount(vp)) {
                Some(Property::AnimationIterationCount(list, _)) => list
                    .iter()
                    .map(|c| match c {
                        AnimationIterationCount::Number(n) => Some(*n),
                        AnimationIterationCount::Infinite => None,
                    })
                    .collect(),
                _ => vec![Some(1.0)],
            };
        let directions: Vec<AnimationDirection> =
            match db.get_property_base(node, &PropertyId::AnimationDirection(vp)) {
                Some(Property::AnimationDirection(list, _)) => list.iter().copied().collect(),
                _ => vec![AnimationDirection::Normal],
            };
        let fills: Vec<AnimationFillMode> =
            match db.get_property_base(node, &PropertyId::AnimationFillMode(vp)) {
                Some(Property::AnimationFillMode(list, _)) => list.iter().copied().collect(),
                _ => vec![AnimationFillMode::None],
            };
        let plays: Vec<AnimationPlayState> =
            match db.get_property_base(node, &PropertyId::AnimationPlayState(vp)) {
                Some(Property::AnimationPlayState(list, _)) => list.iter().copied().collect(),
                _ => vec![AnimationPlayState::Running],
            };

        let now = self.clock_ms();
        let mut animations = self.animations.lock().expect("animations lock");
        let old: Vec<RunningAnimation> = animations
            .iter()
            .find(|(n, _)| *n == node.0)
            .map(|(_, list)| list.clone())
            .unwrap_or_default();
        let cyc = |v: &Vec<f64>, i: usize| if v.is_empty() { 0.0 } else { v[i % v.len()] };
        let mut fresh: Vec<RunningAnimation> = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let Some(name) = name else { continue };
            let start_ms = old
                .iter()
                .find(|a| a.name == *name)
                .map_or(now, |a| a.start_ms);
            fresh.push(RunningAnimation {
                name: name.clone(),
                start_ms,
                duration_ms: cyc(&durations, i),
                delay_ms: cyc(&delays, i),
                timing: if timings.is_empty() {
                    Timing::EASE
                } else {
                    timings[i % timings.len()]
                },
                iterations: if iterations.is_empty() {
                    Some(1.0)
                } else {
                    iterations[i % iterations.len()]
                },
                direction: if directions.is_empty() {
                    AnimationDirection::Normal
                } else {
                    directions[i % directions.len()]
                },
                fill_mode: if fills.is_empty() {
                    AnimationFillMode::None
                } else {
                    fills[i % fills.len()]
                },
                paused: if plays.is_empty() {
                    false
                } else {
                    matches!(plays[i % plays.len()], AnimationPlayState::Paused)
                },
            });
        }
        animations.retain(|(n, _)| *n != node.0);
        let has_fresh = !fresh.is_empty();
        if has_fresh {
            animations.push((node.0, fresh));
        }
        drop(animations);
        if has_fresh {
            self.any_state.store(true, Ordering::Relaxed);
            // Apply the state at the current clock immediately (deterministic
            // t = 0 snapshot); invalidation flows through the normal cascade
            // notifications that triggered this observe.
            let _ = self.tick_node_animations(node, now, db, &mut TickResult::default());
        }
    }

    /// Advance the clock to `now_ms`, recompute every in-flight transition and
    /// animation, write the interpolated values into the database overlay, and
    /// return what changed.
    pub fn tick(&self, now_ms: f64, db: &Database) -> TickResult {
        self.clock_ms.store(now_ms.to_bits(), Ordering::Relaxed);
        let mut result = TickResult::default();
        if !self.has_state() {
            return result;
        }

        // Transitions.
        let mut transitions = self.transitions.lock().expect("transitions lock");
        transitions.retain(|((node, _), tr)| {
            let node = NodeId(*node);
            let t_lin = if tr.duration_ms <= 0.0 {
                1.0
            } else {
                (now_ms - tr.start_ms - tr.delay_ms) / tr.duration_ms
            };
            if t_lin >= 1.0 {
                // Finished: drop the override; the cascade holds the target.
                let pid = tr.to.property_id();
                if db.remove_override(node, &pid) {
                    result.removed.push((node, pid));
                }
                return false;
            }
            result.active = true;
            #[allow(clippy::cast_possible_truncation)]
            let eased = tr.timing.eval(t_lin.max(0.0) as f32);
            if let Some(value) = interpolate_property(&tr.from, &tr.to, eased)
                && db.set_override(node, value.clone())
            {
                result.changed.push((node, value));
            }
            true
        });
        drop(transitions);

        // Animations.
        let nodes: Vec<u32> = {
            let animations = self.animations.lock().expect("animations lock");
            animations.iter().map(|(n, _)| *n).collect()
        };
        for n in nodes {
            let active = self.tick_node_animations(NodeId(n), now_ms, db, &mut result);
            result.active |= active;
        }
        result
    }

    /// Recompute one node's animated values at `now_ms`, writing overrides and
    /// recording changes into `result`. Returns whether any of the node's
    /// animations are still running.
    fn tick_node_animations(
        &self,
        node: NodeId,
        now_ms: f64,
        db: &Database,
        result: &mut TickResult,
    ) -> bool {
        let list: Vec<RunningAnimation> = {
            let animations = self.animations.lock().expect("animations lock");
            animations
                .iter()
                .find(|(n, _)| *n == node.0)
                .map(|(_, l)| l.clone())
                .unwrap_or_default()
        };
        let mut any_running = false;
        // Later animations in the list override earlier ones per CSS, so apply
        // in order and let later writes win.
        let mut written: Vec<PropertyId<'static>> = Vec::new();
        for anim in &list {
            let Some(frames) = self.keyframes.get(&anim.name).map(|k| k.clone()) else {
                continue;
            };
            let (progress, running) = anim.progress(now_ms);
            any_running |= running;
            let Some(p) = progress else { continue };
            for pid in frames.animated_prop_ids() {
                let base = db.get_property_base(node, &pid);
                if let Some(value) = frames.sample(&pid, p, anim.timing, base.as_ref()) {
                    if db.set_override(node, value.clone()) {
                        result.changed.push((node, value));
                    }
                    if !written.contains(&pid) {
                        written.push(pid);
                    }
                }
            }
        }
        // Remove overrides for animated properties no animation currently
        // fills (e.g. finished without forwards fill, or in-delay without
        // backwards fill).
        for anim in &list {
            let Some(frames) = self.keyframes.get(&anim.name).map(|k| k.clone()) else {
                continue;
            };
            for pid in frames.animated_prop_ids() {
                if !written.contains(&pid) && db.remove_override(node, &pid) {
                    result.removed.push((node, pid));
                }
            }
        }
        any_running
    }

    /// Drop all animation state (and overrides) for a node whose
    /// `animation-name` was removed by a restyle. Returns the property ids
    /// whose overrides were cleared (the caller invalidates them).
    pub fn clear_node_animations(&self, node: NodeId, db: &Database) -> Vec<PropertyId<'static>> {
        let removed_anims: Vec<RunningAnimation> = {
            let mut animations = self.animations.lock().expect("animations lock");
            let taken = animations
                .iter()
                .find(|(n, _)| *n == node.0)
                .map(|(_, l)| l.clone())
                .unwrap_or_default();
            animations.retain(|(n, _)| *n != node.0);
            taken
        };
        let mut cleared = Vec::new();
        for anim in removed_anims {
            let Some(frames) = self.keyframes.get(&anim.name).map(|k| k.clone()) else {
                continue;
            };
            for pid in frames.animated_prop_ids() {
                if db.remove_override(node, &pid) && !cleared.contains(&pid) {
                    cleared.push(pid);
                }
            }
        }
        cleared
    }
}

/// A stable string key for a property id (its CSS name).
fn prop_name(pid: &PropertyId<'static>) -> String {
    pid.to_css_string(lightningcss::printer::PrinterOptions::default())
        .unwrap_or_else(|_| format!("{pid:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px_width(v: f32) -> Property<'static> {
        Property::Width(Size::LengthPercentage(DimensionPercentage::Dimension(
            LengthValue::Px(v),
        )))
    }

    fn width_px(prop: &Property<'static>) -> f32 {
        match prop {
            Property::Width(Size::LengthPercentage(DimensionPercentage::Dimension(
                LengthValue::Px(v),
            ))) => *v,
            other => panic!("not a px width: {other:?}"),
        }
    }

    #[test]
    fn linear_timing_is_identity() {
        for x in [0.0, 0.25, 0.5, 0.75, 1.0] {
            assert!((Timing::Linear.eval(x) - x).abs() < 1e-6);
        }
    }

    #[test]
    fn bezier_endpoints_and_monotone() {
        let ease = Timing::EASE;
        assert_eq!(ease.eval(0.0), 0.0);
        assert_eq!(ease.eval(1.0), 1.0);
        let mut prev = 0.0;
        for i in 1..=100 {
            let v = ease.eval(i as f32 / 100.0);
            assert!(v >= prev - 1e-4, "ease must be non-decreasing");
            prev = v;
        }
        // Reference value: ease(0.5) ≈ 0.8024 (Chromium/Firefox agree).
        assert!((ease.eval(0.5) - 0.8024).abs() < 0.01, "{}", ease.eval(0.5));
    }

    #[test]
    fn ease_in_out_matches_reference() {
        let f = Timing::from_easing(&lightningcss::values::easing::EasingFunction::EaseInOut);
        // ease-in-out(0.5) = 0.5 by symmetry.
        assert!((f.eval(0.5) - 0.5).abs() < 1e-3);
        assert!(f.eval(0.25) < 0.25); // slow start
        assert!(f.eval(0.75) > 0.75); // fast end
    }

    #[test]
    fn custom_cubic_bezier_solves() {
        let f = Timing::CubicBezier {
            x1: 0.3,
            y1: 0.0,
            x2: 0.7,
            y2: 1.0,
        };
        assert!((f.eval(0.5) - 0.5).abs() < 1e-3); // symmetric curve
        assert_eq!(f.eval(0.0), 0.0);
        assert_eq!(f.eval(1.0), 1.0);
    }

    #[test]
    fn steps_quantize() {
        let end = Timing::Steps {
            count: 4,
            jump_start: false,
        };
        assert_eq!(end.eval(0.0), 0.0);
        assert!((end.eval(0.30) - 0.25).abs() < 1e-6);
        assert_eq!(end.eval(1.0), 1.0);
        let start = Timing::Steps {
            count: 4,
            jump_start: true,
        };
        assert!((start.eval(0.0) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn interpolates_px_lengths() {
        let mid = interpolate_property(&px_width(100.0), &px_width(200.0), 0.25).unwrap();
        assert!((width_px(&mid) - 125.0).abs() < 1e-4);
    }

    #[test]
    fn interpolates_opacity() {
        let mid = interpolate_property(
            &Property::Opacity(AlphaValue(0.0)),
            &Property::Opacity(AlphaValue(1.0)),
            0.3,
        )
        .unwrap();
        match mid {
            Property::Opacity(a) => assert!((a.0 - 0.3).abs() < 1e-5),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn interpolates_colors_srgb() {
        let red = Property::Color(CssColor::RGBA(RGBA::new(255, 0, 0, 1.0)));
        let blue = Property::Color(CssColor::RGBA(RGBA::new(0, 0, 255, 1.0)));
        let mid = interpolate_property(&red, &blue, 0.5).unwrap();
        match mid {
            Property::Color(CssColor::RGBA(c)) => {
                assert_eq!((c.red, c.green, c.blue), (128, 0, 128));
                assert!((c.alpha_f32() - 1.0).abs() < 1e-5);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn interpolates_transform_translate_and_scale() {
        let a = Property::Transform(
            TransformList(vec![
                Transform::TranslateX(DimensionPercentage::Dimension(LengthValue::Px(0.0))),
                Transform::Scale(
                    NumberOrPercentage::Number(1.0),
                    NumberOrPercentage::Number(1.0),
                ),
            ]),
            lightningcss::vendor_prefix::VendorPrefix::None,
        );
        let b = Property::Transform(
            TransformList(vec![
                Transform::TranslateX(DimensionPercentage::Dimension(LengthValue::Px(100.0))),
                Transform::Scale(
                    NumberOrPercentage::Number(2.0),
                    NumberOrPercentage::Number(2.0),
                ),
            ]),
            lightningcss::vendor_prefix::VendorPrefix::None,
        );
        let mid = interpolate_property(&a, &b, 0.5).unwrap();
        match mid {
            Property::Transform(list, _) => {
                match &list.0[0] {
                    Transform::TranslateX(DimensionPercentage::Dimension(LengthValue::Px(v))) => {
                        assert!((v - 50.0).abs() < 1e-4);
                    }
                    other => panic!("{other:?}"),
                }
                match &list.0[1] {
                    Transform::Scale(NumberOrPercentage::Number(x), _) => {
                        assert!((x - 1.5).abs() < 1e-4);
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn interpolates_rotation() {
        let a = Property::Transform(
            TransformList(vec![Transform::Rotate(Angle::Deg(0.0))]),
            lightningcss::vendor_prefix::VendorPrefix::None,
        );
        let b = Property::Transform(
            TransformList(vec![Transform::Rotate(Angle::Deg(90.0))]),
            lightningcss::vendor_prefix::VendorPrefix::None,
        );
        let mid = interpolate_property(&a, &b, 0.5).unwrap();
        match mid {
            Property::Transform(list, _) => match &list.0[0] {
                Transform::Rotate(angle) => assert!((angle.to_degrees() - 45.0).abs() < 1e-4),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn non_interpolable_pairs_fall_back_to_discrete() {
        // display-like discrete: mismatched shapes (px vs auto margin).
        let a = Property::MarginLeft(LengthPercentageOrAuto::LengthPercentage(
            DimensionPercentage::Dimension(LengthValue::Px(10.0)),
        ));
        let b = Property::MarginLeft(LengthPercentageOrAuto::Auto);
        assert_eq!(interpolate_property(&a, &b, 0.25).unwrap(), a);
        assert_eq!(interpolate_property(&a, &b, 0.75).unwrap(), b);
    }

    #[test]
    fn keyframes_sample_with_implicit_endpoints() {
        let frames = Keyframes {
            frames: vec![Frame {
                offset: 1.0,
                props: vec![px_width(300.0)],
            }],
        };
        let base = px_width(100.0);
        let mid = frames
            .sample(&PropertyId::Width, 0.5, Timing::Linear, Some(&base))
            .unwrap();
        assert!((width_px(&mid) - 200.0).abs() < 1e-4);
    }

    #[test]
    fn keyframes_multi_stop() {
        let frames = Keyframes {
            frames: vec![
                Frame {
                    offset: 0.0,
                    props: vec![px_width(0.0)],
                },
                Frame {
                    offset: 0.5,
                    props: vec![px_width(100.0)],
                },
                Frame {
                    offset: 1.0,
                    props: vec![px_width(0.0)],
                },
            ],
        };
        let at = |p: f32| {
            width_px(
                &frames
                    .sample(&PropertyId::Width, p, Timing::Linear, None)
                    .unwrap(),
            )
        };
        assert!((at(0.25) - 50.0).abs() < 1e-4);
        assert!((at(0.5) - 100.0).abs() < 1e-4);
        assert!((at(0.75) - 50.0).abs() < 1e-4);
    }

    #[test]
    fn direction_mapping() {
        let base = RunningAnimation {
            name: "a".into(),
            start_ms: 0.0,
            duration_ms: 1000.0,
            delay_ms: 0.0,
            timing: Timing::Linear,
            iterations: Some(4.0),
            direction: AnimationDirection::Alternate,
            fill_mode: AnimationFillMode::None,
            paused: false,
        };
        // Iteration 0 forward, iteration 1 reversed.
        assert!((base.progress(250.0).0.unwrap() - 0.25).abs() < 1e-4);
        assert!((base.progress(1250.0).0.unwrap() - 0.75).abs() < 1e-4);
        let rev = RunningAnimation {
            direction: AnimationDirection::Reverse,
            ..base.clone()
        };
        assert!((rev.progress(250.0).0.unwrap() - 0.75).abs() < 1e-4);
    }

    #[test]
    fn fill_modes_and_delay() {
        let anim = RunningAnimation {
            name: "a".into(),
            start_ms: 0.0,
            duration_ms: 1000.0,
            delay_ms: 500.0,
            timing: Timing::Linear,
            iterations: Some(1.0),
            direction: AnimationDirection::Normal,
            fill_mode: AnimationFillMode::None,
            paused: false,
        };
        // In delay, no fill: no effect (but still running).
        assert_eq!(anim.progress(100.0), (None, true));
        // After end, no fill: no effect, not running.
        assert_eq!(anim.progress(2000.0), (None, false));
        let both = RunningAnimation {
            fill_mode: AnimationFillMode::Both,
            ..anim.clone()
        };
        assert_eq!(both.progress(100.0).0, Some(0.0));
        assert_eq!(both.progress(2000.0).0, Some(1.0));
        // Paused: frozen at start.
        let paused = RunningAnimation {
            paused: true,
            ..anim
        };
        assert_eq!(paused.progress(750.0), (Some(0.0), false));
    }
}
