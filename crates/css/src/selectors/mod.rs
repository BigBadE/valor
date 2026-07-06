//! CSS selector matching against DOM nodes.

mod index;
mod matcher;

pub use index::{
    BucketKey, selector_list_attr_names, selector_list_descendant_keys, selector_list_keys,
};
pub use matcher::{PseudoKind, matches_pseudo, matches_selector_list, selector_pseudo_kind};
