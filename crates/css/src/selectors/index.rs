//! Rule indexing by rightmost-compound key.
//!
//! A selector can only match an element if the element satisfies the
//! *subject* (rightmost) compound — and the most selective simple selector in
//! that compound (id > class > tag) is a necessary condition. Bucketing rules
//! by that key lets a node test only the rules whose key it satisfies, turning
//! O(rules × nodes) matching into O(nodes × candidates). Symmetrically, a new
//! rule only needs to be tested against nodes carrying its key.
//!
//! A `None` key means the subject compound constrains nothing indexable (e.g.
//! `*`, `[attr]`, `:hover`, `:is(...)`) — those rules go to a universal bucket
//! and are tested against every node (always correct, just not pruned).

use lightningcss::selector::{Component, Selector, SelectorList};

/// A bucket key: a necessary condition on the subject element.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum BucketKey {
    /// Element tag, ASCII-lowercased (HTML tags match case-insensitively).
    Tag(String),
    /// A class name (case-sensitive).
    Class(String),
    /// An id (case-sensitive).
    Id(String),
}

/// The most-selective indexable key of a selector's subject (rightmost)
/// compound: id, else class, else tag, else `None` (universal).
fn rightmost_key(sel: &Selector) -> Option<BucketKey> {
    let mut tag: Option<String> = None;
    let mut class: Option<String> = None;
    for comp in sel.iter_raw_match_order() {
        match comp {
            // End of the subject compound — anything past here is an ancestor
            // / sibling constraint, not a condition on the subject itself.
            Component::Combinator(_) => break,
            // Id is the most selective necessary condition: use it directly.
            Component::ID(id) => return Some(BucketKey::Id(id.0.to_string())),
            Component::Class(c) => class = Some(c.0.to_string()),
            Component::LocalName(n) => tag = Some(n.name.0.to_ascii_lowercase()),
            _ => {}
        }
    }
    class.map(BucketKey::Class).or(tag.map(BucketKey::Tag))
}

/// The bucket key per selector in a list (one rule may have several selectors).
/// `None` entries mean that selector must be tested against every node.
pub fn selector_list_keys(list: &SelectorList) -> Vec<Option<BucketKey>> {
    list.0.iter().map(rightmost_key).collect()
}
