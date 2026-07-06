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

use lasso::{Spur, ThreadedRodeo};
use lightningcss::selector::{Component, PseudoClass, Selector, SelectorList};

/// A bucket key: a necessary condition on the subject element. The tag/class/id
/// string is interned (`Spur`) in the DOM tree's `ThreadedRodeo`, so building a
/// node's keys at match time — the hot restyle path — needs no string allocation
/// (the measured parallel-restyle bottleneck was per-node string allocs here).
/// `Spur` is `Copy`, so a `BucketKey` is too. Tags are interned lowercased on
/// both sides (HTML tags match case-insensitively); class/id are case-sensitive.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BucketKey {
    /// Element tag (interned, ASCII-lowercased).
    Tag(Spur),
    /// A class name (interned, case-sensitive).
    Class(Spur),
    /// An id (interned, case-sensitive).
    Id(Spur),
}

/// The most-selective indexable key of a selector's subject (rightmost)
/// compound: id, else class, else tag, else `None` (universal). Strings are
/// interned into `interner` (the DOM tree's), so a node's keys can be looked up
/// later with `interner.get` (no allocation) and compared as `Spur`s.
fn rightmost_key(sel: &Selector, interner: &ThreadedRodeo) -> Option<BucketKey> {
    let mut tag: Option<Spur> = None;
    let mut class: Option<Spur> = None;
    for comp in sel.iter_raw_match_order() {
        match comp {
            // The pseudo-element separator (`el::before`) is not a real
            // combinator: the originating element IS the subject, so keep
            // scanning past it to find `el`'s class/tag/id. Without this a
            // `.foo::before` rule buckets as universal (the break below fires
            // before reaching `.foo`) and is tested against every node.
            Component::Combinator(parcel_selectors::parser::Combinator::PseudoElement) => {}
            // End of the subject compound — anything past here is an ancestor
            // / sibling constraint, not a condition on the subject itself.
            Component::Combinator(_) => break,
            // Id is the most selective necessary condition: use it directly.
            Component::ID(id) => return Some(BucketKey::Id(interner.get_or_intern(id.0.as_ref()))),
            Component::Class(c) => class = Some(interner.get_or_intern(c.0.as_ref())),
            Component::LocalName(n) => {
                tag = Some(interner.get_or_intern(n.name.0.to_ascii_lowercase()));
            }
            _ => {}
        }
    }
    class.map(BucketKey::Class).or(tag.map(BucketKey::Tag))
}

/// The bucket key per selector in a list (one rule may have several selectors).
/// `None` entries mean that selector must be tested against every node.
pub fn selector_list_keys(list: &SelectorList, interner: &ThreadedRodeo) -> Vec<Option<BucketKey>> {
    list.0.iter().map(|s| rightmost_key(s, interner)).collect()
}

/// Every attribute name (lowercased) any selector in `list` references via an
/// `[attr]` / `[attr=…]` condition, recursing into `:is()/:where()/:not()/:has()`
/// exactly as the matcher does. Used to decide, when JS writes an attribute,
/// whether any rule's match could change — if no selector mentions the
/// attribute, the write can't affect style and the restyle is skipped. Variants
/// the matcher treats as never-matching (`::slotted`/`::part`/`:host`/`nth-of`)
/// are not recursed: a rule containing one never matches, so its inner attribute
/// references can't make a difference.
pub fn selector_list_attr_names(list: &SelectorList) -> Vec<String> {
    let mut out = Vec::new();
    for sel in list.0.iter() {
        collect_attr_names(sel, &mut out);
    }
    out
}

/// Every class/id name that appears in a *non-subject* (ancestor or sibling)
/// compound of a combinator selector in `list` — i.e. a class/id whose presence
/// on an element gates whether some *descendant/later-sibling* matches. Used to
/// decide, when JS changes a class/id on a node, whether the change can affect
/// the node's descendants (subtree restyle) or only the node itself (self
/// restyle). A class/id absent from this set can only ever appear in a subject
/// compound, so changing it never re-matches any other element.
///
/// Conservative-but-safe: we do NOT descend into `:is/:where/:not/:has` here.
/// Those wrap their inner selector's combinators into the wrapper compound, so a
/// class used only inside one is reported via the outer walk if it sits before a
/// combinator; treating the whole functional pseudo as opaque (so callers fall
/// back to a subtree restyle when one is involved) stays correct.
pub fn selector_list_descendant_keys(
    list: &SelectorList,
    out_classes: &mut Vec<String>,
    out_ids: &mut Vec<String>,
    out_has_functional_combinator: &mut bool,
) {
    for sel in list.0.iter() {
        collect_descendant_keys(sel, out_classes, out_ids, out_has_functional_combinator);
    }
}

fn collect_descendant_keys(
    sel: &Selector,
    out_classes: &mut Vec<String>,
    out_ids: &mut Vec<String>,
    out_functional: &mut bool,
) {
    // Walk the compounds in match order (subject first). Everything from the
    // first *real* combinator onward is a non-subject compound: its class/id
    // conditions gate a related element, so a change to such a class/id can
    // alter another element's match.
    let mut past_subject = false;
    for comp in sel.iter_raw_match_order() {
        match comp {
            // The pseudo-element separator is not a real combinator (subject is
            // unchanged) — don't treat it as crossing into an ancestor compound.
            Component::Combinator(parcel_selectors::parser::Combinator::PseudoElement) => {}
            Component::Combinator(_) => past_subject = true,
            Component::Class(c) if past_subject => out_classes.push(c.0.as_ref().to_owned()),
            Component::ID(id) if past_subject => out_ids.push(id.0.as_ref().to_owned()),
            // A functional pseudo (`:is/:where/:not/:has`) can hide combinators
            // and class/id conditions in either position. Rather than reason
            // about each, flag it so the styler keeps the safe subtree restyle
            // whenever any such rule exists.
            Component::Negation(_)
            | Component::Is(_)
            | Component::Where(_)
            | Component::Has(_)
            | Component::Any(_, _) => *out_functional = true,
            _ => {}
        }
    }
}

fn collect_attr_names(sel: &Selector, out: &mut Vec<String>) {
    for comp in sel.iter_raw_match_order() {
        match comp {
            Component::AttributeInNoNamespaceExists { local_name, .. }
            | Component::AttributeInNoNamespace { local_name, .. } => {
                out.push(local_name.0.as_ref().to_ascii_lowercase());
            }
            Component::AttributeOther(attr) => {
                out.push(attr.local_name.0.as_ref().to_ascii_lowercase());
            }
            // Form/link pseudo-classes the matcher implements by reading an
            // attribute directly (not via an `[attr]` selector): record the
            // backing attribute so writing it isn't wrongly skipped. Mirror
            // exactly what `matches_pseudo_class` consults.
            Component::NonTSPseudoClass(pc) => match pc {
                PseudoClass::Enabled | PseudoClass::Disabled => out.push("disabled".into()),
                PseudoClass::Checked => out.push("checked".into()),
                PseudoClass::ReadOnly(_) | PseudoClass::ReadWrite(_) => out.push("readonly".into()),
                PseudoClass::Required | PseudoClass::Optional => out.push("required".into()),
                PseudoClass::Default => {
                    out.push("checked".into());
                    out.push("selected".into());
                }
                PseudoClass::Link | PseudoClass::AnyLink(_) => out.push("href".into()),
                _ => {}
            },
            Component::Negation(s) | Component::Is(s) | Component::Where(s) | Component::Has(s) => {
                for sub in s.iter() {
                    collect_attr_names(sub, out);
                }
            }
            Component::Any(_, s) => {
                for sub in s.iter() {
                    collect_attr_names(sub, out);
                }
            }
            _ => {}
        }
    }
}
