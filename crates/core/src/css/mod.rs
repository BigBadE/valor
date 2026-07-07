//! CSS property and value types.

pub mod subscriptions;

pub use subscriptions::{DomBroadcast, Subscriber, Subscriptions};

// Re-export lightningcss types
pub use lightningcss::properties::Property;

/// Cascade origin of a declaration (CSS Cascade Level 4 §6.1). Origin outranks
/// specificity: an Author-origin declaration always beats a UserAgent-origin one
/// for `!important`-free declarations, no matter how specific the UA selector is.
/// (`!important` reverses this — handled in [`Specificity::tier`].)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Origin {
    /// The built-in user-agent stylesheet (lowest priority when not important).
    UserAgent,
    /// Author declarations inside an `@layer` (CSS Cascade L5). Normal layered
    /// declarations rank BELOW normal unlayered author ones and above the UA
    /// sheet. (Inter-layer ordering is not modeled — all layers share this tier,
    /// resolved by specificity then source order.)
    AuthorLayer,
    /// Author stylesheets (unlayered), inline styles, and presentational hints.
    #[default]
    Author,
}

/// Specificity of a CSS selector with importance flag and cascade origin.
///
/// Cascade priority order (low → high): origin/importance tier, then
/// ids > classes > elements. Origin is compared *before* specificity so a
/// low-specificity author rule still overrides a high-specificity UA rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Specificity {
    pub important: bool,
    pub origin: Origin,
    pub ids: u32,
    pub classes: u32,
    pub elements: u32,
}

impl Specificity {
    pub const fn new(ids: u32, classes: u32, elements: u32) -> Self {
        Self {
            important: false,
            origin: Origin::Author,
            ids,
            classes,
            elements,
        }
    }

    pub const fn important(ids: u32, classes: u32, elements: u32) -> Self {
        Self {
            important: true,
            origin: Origin::Author,
            ids,
            classes,
            elements,
        }
    }

    pub const ZERO: Self = Self::new(0, 0, 0);
    pub const INLINE: Self = Self {
        important: false,
        origin: Origin::Author,
        ids: u32::MAX,
        classes: 0,
        elements: 0,
    };
    pub const INLINE_IMPORTANT: Self = Self {
        important: true,
        origin: Origin::Author,
        ids: u32::MAX,
        classes: 0,
        elements: 0,
    };

    /// Return a copy with importance set.
    pub const fn with_important(self, important: bool) -> Self {
        Self { important, ..self }
    }

    /// Return a copy with the given cascade origin.
    pub const fn with_origin(self, origin: Origin) -> Self {
        Self { origin, ..self }
    }

    /// Combined origin/importance cascade tier (higher wins). Encodes the
    /// CSS Cascade §6.3 order where `!important` reverses origin precedence
    /// (layers included):
    ///   UA < layered-author < unlayered-author            (normal)
    ///     < unlayered-important < layered-important < UA-important.
    const fn tier(&self) -> u8 {
        match (self.origin, self.important) {
            (Origin::UserAgent, false) => 0,
            (Origin::AuthorLayer, false) => 1,
            (Origin::Author, false) => 2,
            (Origin::Author, true) => 3,
            (Origin::AuthorLayer, true) => 4,
            (Origin::UserAgent, true) => 5,
        }
    }
}

impl PartialOrd for Specificity {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Specificity {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tier()
            .cmp(&other.tier())
            .then(self.ids.cmp(&other.ids))
            .then(self.classes.cmp(&other.classes))
            .then(self.elements.cmp(&other.elements))
    }
}

impl From<(u32, u32, u32)> for Specificity {
    fn from((ids, classes, elements): (u32, u32, u32)) -> Self {
        Self {
            important: false,
            origin: Origin::Author,
            ids,
            classes,
            elements,
        }
    }
}
