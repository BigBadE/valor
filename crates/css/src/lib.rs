//! CSS parsing.

pub mod animation;
pub mod font_face;
mod media;
mod parser;
mod selectors;
mod style;
mod styler_context;
pub mod value_resolver;
pub use font_face::{FontFaceRule, FontFaceSource, FontFaceStyle, FontFormatHint};
pub use parser::{
    CssParser, ParsedRule, ParsedSheet, Properties, parse_selector_list, parse_stylesheet_collect,
};
pub use selectors::matches_selector_list;
pub use style::Styler;
/// JS-phase restyle profiling counters (written only when `VALOR_JS_PROFILE`
/// is set); the JS host snapshots these across script execution.
pub use style::prof as restyle_prof;
pub use styler_context::NodeStylerContext;

pub use lightningcss::properties::Property;
pub use lightningcss::properties::PropertyId;
pub use lightningcss::selector::SelectorList;

// Formula types are now non-generic and exported directly from rewrite_core.
pub use rewrite_core::{Formula, QueryFn};
