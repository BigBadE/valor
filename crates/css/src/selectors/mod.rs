//! CSS selector matching against DOM nodes.

mod index;
mod matcher;

pub use index::{BucketKey, selector_list_attr_names, selector_list_keys};
pub use matcher::matches_selector_list;
