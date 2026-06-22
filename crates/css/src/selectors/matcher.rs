//! Direct selector matching for lightningcss selectors.
//!
//! This module matches lightningcss's parsed selectors directly against DOM elements,
//! avoiding the need to re-parse selectors from strings.

use lightningcss::selector::{Component, PseudoClass, Selector, SelectorList};
use parcel_selectors::attr::{
    AttrSelectorOperator, ParsedAttrSelectorOperation, ParsedCaseSensitivity,
};
use parcel_selectors::parser::{Combinator, NthSelectorData, NthType};
use rewrite_core::NodeId;
use rewrite_html::{ACTIVE, DomTree, FOCUS, HOVER, NodeData};

/// Check if any selector in the list matches the element.
pub fn matches_selector_list(
    tree: &DomTree,
    node_id: NodeId,
    selectors: &SelectorList<'_>,
) -> bool {
    selectors
        .0
        .iter()
        .any(|sel| matches_selector(tree, node_id, sel))
}

/// Which generated-content pseudo-element a selector targets.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PseudoKind {
    Before,
    After,
}

/// The `::before`/`::after` pseudo-element a selector targets, if any — a
/// node-free check (no element matching). Lets the injection pass collect the
/// handful of generated-content rules once instead of testing every rule
/// against every element.
pub fn selector_pseudo_kind(selector: &Selector<'_>) -> Option<PseudoKind> {
    use lightningcss::selector::PseudoElement;
    selector.iter_raw_match_order().find_map(|c| match c {
        Component::PseudoElement(PseudoElement::Before) => Some(PseudoKind::Before),
        Component::PseudoElement(PseudoElement::After) => Some(PseudoKind::After),
        _ => None,
    })
}

/// If `selector` targets `::before`/`::after` AND its element part matches
/// `node_id`, return which pseudo-element. The pseudo-element component (and its
/// `PseudoElement` combinator separator) is stripped and the remaining compound
/// selector is matched against the element normally. Selectors targeting other
/// pseudo-elements, or none, return `None`.
pub fn matches_pseudo(
    tree: &DomTree,
    node_id: NodeId,
    selector: &Selector<'_>,
) -> Option<PseudoKind> {
    use lightningcss::selector::PseudoElement;
    let mut kind: Option<PseudoKind> = None;
    let mut rest: Vec<&Component<'_>> = Vec::new();
    for component in selector.iter_raw_match_order() {
        match component {
            Component::PseudoElement(pe) => {
                kind = Some(match pe {
                    PseudoElement::Before => PseudoKind::Before,
                    PseudoElement::After => PseudoKind::After,
                    // Other pseudo-elements aren't generated content; bail so the
                    // rule is treated as non-matching for injection.
                    _ => return None,
                });
            }
            // The synthetic combinator separating the originating compound from
            // the pseudo-element; drop it so the element part stays contiguous.
            Component::Combinator(Combinator::PseudoElement) => {}
            other => rest.push(other),
        }
    }
    let kind = kind?;
    if matches_from(tree, node_id, &rest) {
        Some(kind)
    } else {
        None
    }
}

/// Check if a single selector matches an element.
fn matches_selector(tree: &DomTree, node_id: NodeId, selector: &Selector<'_>) -> bool {
    // Selectors are stored in matching order (right-to-left): the rightmost
    // compound's simple components first, then a combinator, then the next
    // compound's components, and so on.
    let components: Vec<&Component<'_>> = selector.iter_raw_match_order().collect();
    matches_from(tree, node_id, &components)
}

/// Match `components` (in right-to-left match order) against `node_id`, with
/// backtracking across the *loose* combinators.
///
/// The rightmost compound (the leading simple components, up to the first
/// combinator) must match `node_id` directly. At a combinator the remaining
/// selector is matched against candidate elements:
///   * `Child` / `NextSibling` are *tight* — exactly one candidate (the parent /
///     the immediately-preceding sibling).
///   * `Descendant` / `LaterSibling` are *loose* — any ancestor / any earlier
///     sibling qualifies, so every candidate is tried until one matches. The
///     previous implementation only checked the first candidate, so a descendant
///     selector failed whenever its ancestor was not the *immediate* parent
///     (e.g. `.votelinks a` through an intervening `<center>`).
fn matches_from(tree: &DomTree, node_id: NodeId, components: &[&Component<'_>]) -> bool {
    for (i, component) in components.iter().enumerate() {
        let Component::Combinator(comb) = component else {
            // A simple component of the current compound: must match here.
            if !matches_component(tree, node_id, component) {
                return false;
            }
            continue;
        };
        // Reached the combinator joining this compound to the next; match the
        // remainder against the appropriate candidate element(s).
        let rest = &components[i + 1..];
        return match comb {
            Combinator::Child => {
                parent_element(tree, node_id).is_some_and(|p| matches_from(tree, p, rest))
            }
            Combinator::Descendant | Combinator::DeepDescendant | Combinator::Deep => {
                let mut current = node_id;
                while let Some(ancestor) = parent_element(tree, current) {
                    if matches_from(tree, ancestor, rest) {
                        return true;
                    }
                    current = ancestor;
                }
                false
            }
            Combinator::NextSibling => {
                prev_sibling_element(tree, node_id).is_some_and(|s| matches_from(tree, s, rest))
            }
            Combinator::LaterSibling => {
                let mut current = node_id;
                while let Some(sibling) = prev_sibling_element(tree, current) {
                    if matches_from(tree, sibling, rest) {
                        return true;
                    }
                    current = sibling;
                }
                false
            }
            Combinator::PseudoElement | Combinator::SlotAssignment | Combinator::Part => false,
        };
    }
    // Exhausted all components with every simple matching → full match.
    true
}

/// Match a single component against an element.
fn matches_component(tree: &DomTree, node_id: NodeId, component: &Component<'_>) -> bool {
    let node = &tree.nodes[node_id.0 as usize];
    let NodeData::Element { tag, .. } = node else {
        return false;
    };

    match component {
        Component::LocalName(local) => {
            let tag_str = tree.interner.resolve(tag);
            tag_str.eq_ignore_ascii_case(local.name.0.as_ref())
        }

        Component::ID(id) => tree
            .with_node_attribute(node_id, "id", |v| v == id.0.as_ref())
            .unwrap_or(false),

        Component::Class(class) => tree
            .with_node_attribute(node_id, "class", |v| {
                v.split_whitespace().any(|c| c == class.0.as_ref())
            })
            .unwrap_or(false),

        Component::ExplicitUniversalType | Component::ExplicitAnyNamespace => true,

        Component::ExplicitNoNamespace => true, // HTML has no namespaces

        Component::DefaultNamespace(_) | Component::Namespace(_, _) => true,

        Component::AttributeInNoNamespaceExists {
            local_name,
            local_name_lower,
        } => {
            let name = if is_html_element(tree, node_id) {
                local_name_lower.0.as_ref()
            } else {
                local_name.0.as_ref()
            };
            tree.has_node_attribute(node_id, name)
        }

        Component::AttributeInNoNamespace {
            local_name,
            operator,
            value,
            case_sensitivity,
            never_matches,
        } => {
            if *never_matches {
                return false;
            }
            tree.with_node_attribute(node_id, local_name.0.as_ref(), |attr_value| {
                match_attr_value(attr_value, *operator, value.0.as_ref(), *case_sensitivity)
            })
            .unwrap_or(false)
        }

        Component::AttributeOther(attr) => {
            // Handle namespaced attributes (rare in HTML)
            let local_name = if is_html_element(tree, node_id) {
                &attr.local_name_lower
            } else {
                &attr.local_name
            };
            tree.with_node_attribute(node_id, local_name.0.as_ref(), |attr_value| {
                match &attr.operation {
                    ParsedAttrSelectorOperation::Exists => true,
                    ParsedAttrSelectorOperation::WithValue {
                        operator,
                        expected_value,
                        case_sensitivity,
                    } => match_attr_value(
                        attr_value,
                        *operator,
                        expected_value.0.as_ref(),
                        *case_sensitivity,
                    ),
                }
            })
            .unwrap_or_else(|| matches!(attr.operation, ParsedAttrSelectorOperation::Exists))
        }

        // Tree-structural pseudo-classes
        Component::Root => parent_element(tree, node_id).is_none(),
        Component::Empty => is_empty(tree, node_id),
        Component::Scope => true, // Default scope is the root

        Component::Nth(data) => matches_nth(tree, node_id, data),

        // Non-tree-structural pseudo-classes from lightningcss
        Component::NonTSPseudoClass(pc) => matches_pseudo_class(tree, node_id, pc),

        // Pseudo-elements - we don't match these in normal element matching
        Component::PseudoElement(_) => false,

        // Negation
        Component::Negation(selectors) => {
            !selectors.iter().any(|s| matches_selector(tree, node_id, s))
        }

        // :is() / :where() - matches if any selector matches
        Component::Is(selectors) | Component::Where(selectors) | Component::Any(_, selectors) => {
            selectors.iter().any(|s| matches_selector(tree, node_id, s))
        }

        // :has() - matches if any relative selector matches
        Component::Has(selectors) => selectors.iter().any(|s| {
            // :has() checks descendants/siblings based on the selector
            matches_has_selector(tree, node_id, s)
        }),

        // Not supported in our DOM model
        Component::Slotted(_)
        | Component::Part(_)
        | Component::Host(_)
        | Component::NthOf(_)
        | Component::Nesting => false,

        Component::Combinator(_) => {
            // Combinators are handled in the main loop
            true
        }
    }
}

/// Match attribute value with operator.
fn match_attr_value(
    attr_value: &str,
    operator: AttrSelectorOperator,
    expected: &str,
    case_sensitivity: ParsedCaseSensitivity,
) -> bool {
    let case_insensitive = matches!(
        case_sensitivity,
        ParsedCaseSensitivity::AsciiCaseInsensitive
            | ParsedCaseSensitivity::AsciiCaseInsensitiveIfInHtmlElementInHtmlDocument
    );

    let cmp = |a: &str, b: &str| {
        if case_insensitive {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };

    // Byte-wise variant for prefix/suffix/dash matching. Slicing `attr_value` by
    // `expected.len()` (a byte count) on the `&str` panics when the split lands
    // inside a multi-byte UTF-8 char (e.g. Cyrillic/CJK attribute values). UTF-8
    // is self-synchronizing, so byte-level prefix/suffix comparison against a
    // valid-UTF-8 `expected` is equivalent and never panics.
    let cmp_bytes = |a: &[u8], b: &[u8]| {
        if case_insensitive {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let attr_bytes = attr_value.as_bytes();
    let exp_bytes = expected.as_bytes();

    match operator {
        AttrSelectorOperator::Equal => cmp(attr_value, expected),
        AttrSelectorOperator::Includes => attr_value.split_whitespace().any(|w| cmp(w, expected)),
        AttrSelectorOperator::DashMatch => {
            cmp(attr_value, expected)
                || (attr_bytes.len() > exp_bytes.len()
                    && cmp_bytes(&attr_bytes[..exp_bytes.len()], exp_bytes)
                    && attr_bytes.get(exp_bytes.len()) == Some(&b'-'))
        }
        AttrSelectorOperator::Prefix => {
            !exp_bytes.is_empty()
                && attr_bytes.len() >= exp_bytes.len()
                && cmp_bytes(&attr_bytes[..exp_bytes.len()], exp_bytes)
        }
        AttrSelectorOperator::Suffix => {
            !exp_bytes.is_empty()
                && attr_bytes.len() >= exp_bytes.len()
                && cmp_bytes(&attr_bytes[attr_bytes.len() - exp_bytes.len()..], exp_bytes)
        }
        AttrSelectorOperator::Substring => {
            if expected.is_empty() {
                return false;
            }
            if case_insensitive {
                attr_value
                    .to_ascii_lowercase()
                    .contains(&expected.to_ascii_lowercase())
            } else {
                attr_value.contains(expected)
            }
        }
    }
}

/// Match :nth-child, :nth-last-child, :nth-of-type, :nth-last-of-type, etc.
fn matches_nth(tree: &DomTree, node_id: NodeId, data: &NthSelectorData) -> bool {
    let index = match data.ty {
        NthType::Child | NthType::LastChild | NthType::OnlyChild => {
            get_sibling_index(tree, node_id, data.ty, false)
        }
        NthType::OfType | NthType::LastOfType | NthType::OnlyOfType => {
            get_sibling_index(tree, node_id, data.ty, true)
        }
        // Table column pseudo-classes - not supported
        NthType::Col | NthType::LastCol => return false,
    };

    let Some(index) = index else {
        return false;
    };

    // Check :only-child / :only-of-type
    if matches!(data.ty, NthType::OnlyChild | NthType::OnlyOfType) {
        return index == 1
            && is_only_sibling(tree, node_id, matches!(data.ty, NthType::OnlyOfType));
    }

    // Check :first-child / :first-of-type (a=0, b=1)
    if data.a == 0 {
        return index == data.b;
    }

    // General case: an+b
    // index = a*n + b for some non-negative integer n
    // n = (index - b) / a
    let diff = index - data.b;
    if data.a == 0 {
        diff == 0
    } else if (data.a > 0 && diff >= 0) || (data.a < 0 && diff <= 0) {
        diff % data.a == 0 && diff / data.a >= 0
    } else {
        false
    }
}

/// Get the 1-based sibling index.
fn get_sibling_index(tree: &DomTree, node_id: NodeId, ty: NthType, same_type: bool) -> Option<i32> {
    let from_end = matches!(ty, NthType::LastChild | NthType::LastOfType);
    let tag = if same_type {
        if let NodeData::Element { tag, .. } = &tree.nodes[node_id.0 as usize] {
            Some(*tag)
        } else {
            return None;
        }
    } else {
        None
    };

    let parent = parent_element(tree, node_id)?;

    // Collect siblings using tree's public children iterator
    let mut siblings = Vec::new();
    for current in tree.children(parent) {
        if let NodeData::Element { tag: elem_tag, .. } = &tree.nodes[current.0 as usize] {
            if same_type {
                if Some(*elem_tag) == tag {
                    siblings.push(current);
                }
            } else {
                siblings.push(current);
            }
        }
    }

    let pos = siblings.iter().position(|&id| id == node_id)?;
    let index = if from_end {
        siblings.len() - pos
    } else {
        pos + 1
    };
    Some(index as i32)
}

/// Check if the element is the only sibling (optionally of same type).
fn is_only_sibling(tree: &DomTree, node_id: NodeId, same_type: bool) -> bool {
    let tag = if same_type {
        if let NodeData::Element { tag, .. } = &tree.nodes[node_id.0 as usize] {
            Some(*tag)
        } else {
            return false;
        }
    } else {
        None
    };

    let Some(parent) = parent_element(tree, node_id) else {
        return true;
    };

    let mut count = 0;
    for current in tree.children(parent) {
        if let NodeData::Element { tag: elem_tag, .. } = &tree.nodes[current.0 as usize] {
            if same_type {
                if Some(*elem_tag) == tag {
                    count += 1;
                }
            } else {
                count += 1;
            }
            if count > 1 {
                return false;
            }
        }
    }
    count == 1
}

/// Match lightningcss pseudo-classes.
fn matches_pseudo_class(tree: &DomTree, node_id: NodeId, pc: &PseudoClass<'_>) -> bool {
    let node = &tree.nodes[node_id.0 as usize];
    let NodeData::Element { tag, attributes } = node else {
        return false;
    };
    let tag_str = tree.interner.resolve(tag);

    match pc {
        PseudoClass::Link | PseudoClass::AnyLink(_) => {
            (tag_str.eq_ignore_ascii_case("a") || tag_str.eq_ignore_ascii_case("area"))
                && tree.has_node_attribute(node_id, "href")
        }
        PseudoClass::Visited => false, // Never match :visited for privacy
        // Dynamic interaction state, tracked per-node on the DOM tree. These are
        // free (no map probe) until the input layer sets any state.
        // (:focus-visible is approximated as :focus; :focus-within matches when
        // the node or any descendant is focused.)
        PseudoClass::Hover => tree.has_dynamic_state(node_id, HOVER),
        PseudoClass::Active => tree.has_dynamic_state(node_id, ACTIVE),
        PseudoClass::Focus | PseudoClass::FocusVisible => tree.has_dynamic_state(node_id, FOCUS),
        PseudoClass::FocusWithin => focus_within(tree, node_id),
        PseudoClass::Enabled => !is_disabled(tree, node_id),
        PseudoClass::Disabled => is_disabled(tree, node_id),
        PseudoClass::Checked => tree.has_node_attribute(node_id, "checked"),
        PseudoClass::Indeterminate => false,
        PseudoClass::ReadOnly(_) => {
            // Form elements with readonly attribute, or non-editable elements
            let is_form = matches!(tag_str.to_ascii_lowercase().as_str(), "input" | "textarea");
            !is_form || tree.has_node_attribute(node_id, "readonly")
        }
        PseudoClass::ReadWrite(_) => {
            let is_form = matches!(tag_str.to_ascii_lowercase().as_str(), "input" | "textarea");
            is_form && !tree.has_node_attribute(node_id, "readonly")
        }
        PseudoClass::Required => tree.has_node_attribute(node_id, "required"),
        PseudoClass::Optional => !tree.has_node_attribute(node_id, "required"),
        PseudoClass::Default => {
            // :default matches the default button in a form or default option
            tree.has_node_attribute(node_id, "checked")
                || tree.has_node_attribute(node_id, "selected")
        }
        PseudoClass::Valid
        | PseudoClass::Invalid
        | PseudoClass::InRange
        | PseudoClass::OutOfRange => {
            false // Form validation state not tracked
        }
        PseudoClass::PlaceholderShown(_) => {
            // Check if input/textarea has placeholder and is empty
            tree.interner
                .get("placeholder")
                .and_then(|k| attributes.get(&k))
                .is_some()
        }
        PseudoClass::Autofill(_) => false,
        PseudoClass::Target | PseudoClass::TargetWithin => false, // No URL tracking
        PseudoClass::Defined => true,                             // All HTML elements are defined
        PseudoClass::Blank => is_empty(tree, node_id),
        PseudoClass::LocalLink => false,
        PseudoClass::Fullscreen(_) | PseudoClass::Modal | PseudoClass::PictureInPicture => false,
        PseudoClass::Open | PseudoClass::Closed => {
            // :open/:closed for details/dialog
            let is_openable = matches!(tag_str.to_ascii_lowercase().as_str(), "details" | "dialog");
            if !is_openable {
                return false;
            }
            let is_open = tree
                .interner
                .get("open")
                .and_then(|k| attributes.get(&k))
                .is_some();
            matches!(pc, PseudoClass::Open) == is_open
        }
        PseudoClass::PopoverOpen => tree
            .interner
            .get("popover")
            .and_then(|k| attributes.get(&k))
            .is_some(),
        // Language pseudo-classes
        PseudoClass::Lang { languages } => {
            // Check lang attribute
            let lang_attr = tree.interner.get("lang").and_then(|k| attributes.get(&k));
            if let Some(lang) = lang_attr {
                languages.iter().any(|l| {
                    lang.eq_ignore_ascii_case(l.as_ref())
                        || (lang.len() > l.len()
                            && lang[..l.len()].eq_ignore_ascii_case(l.as_ref())
                            && lang.as_bytes().get(l.len()) == Some(&b'-'))
                })
            } else {
                false
            }
        }
        PseudoClass::Dir { direction } => {
            let dir_attr = tree.interner.get("dir").and_then(|k| attributes.get(&k));
            match direction {
                lightningcss::selector::Direction::Ltr => {
                    dir_attr.is_none_or(|d| d.eq_ignore_ascii_case("ltr"))
                }
                lightningcss::selector::Direction::Rtl => {
                    dir_attr.is_some_and(|d| d.eq_ignore_ascii_case("rtl"))
                }
            }
        }
        // Media pseudo-classes - not applicable to element matching
        PseudoClass::Current
        | PseudoClass::Past
        | PseudoClass::Future
        | PseudoClass::Playing
        | PseudoClass::Paused
        | PseudoClass::Seeking
        | PseudoClass::Buffering
        | PseudoClass::Stalled
        | PseudoClass::Muted
        | PseudoClass::VolumeLocked => false,
        // Webkit scrollbar pseudo-classes
        PseudoClass::WebKitScrollbar(_) => false,
        // User action states
        PseudoClass::UserValid | PseudoClass::UserInvalid => false,
        // View transitions
        PseudoClass::ActiveViewTransition | PseudoClass::ActiveViewTransitionType { .. } => false,
        // Custom element state
        PseudoClass::State { .. } => false,
        // CSS modules
        PseudoClass::Local { selector } | PseudoClass::Global { selector } => {
            matches_selector(tree, node_id, selector)
        }
        // Unknown pseudo-classes
        PseudoClass::Custom { .. } | PseudoClass::CustomFunction { .. } => false,
    }
}

/// Whether `node_id` or any descendant currently has focus (`:focus-within`).
fn focus_within(tree: &DomTree, node_id: NodeId) -> bool {
    if !tree.has_dynamic_state(node_id, FOCUS) {
        let mut stack: Vec<NodeId> = tree.children(node_id).collect();
        while let Some(current) = stack.pop() {
            if tree.has_dynamic_state(current, FOCUS) {
                return true;
            }
            stack.extend(tree.children(current));
        }
        return false;
    }
    true
}

/// Match :has() selector by checking descendants/siblings.
fn matches_has_selector(tree: &DomTree, node_id: NodeId, selector: &Selector<'_>) -> bool {
    // :has() can use relative selectors like :has(> child) or :has(+ sibling)
    // For now, we check all descendants
    let mut stack = vec![node_id];
    let mut visited = std::collections::HashSet::new();
    visited.insert(node_id);

    while let Some(current) = stack.pop() {
        for child in tree.children(current) {
            if visited.insert(child) {
                if matches!(&tree.nodes[child.0 as usize], NodeData::Element { .. }) {
                    if matches_selector(tree, child, selector) {
                        return true;
                    }
                    stack.push(child);
                }
            }
        }
    }
    false
}

// Helper functions

fn is_html_element(_tree: &DomTree, _node_id: NodeId) -> bool {
    true // We only handle HTML
}

fn is_disabled(tree: &DomTree, node_id: NodeId) -> bool {
    let NodeData::Element { tag, .. } = &tree.nodes[node_id.0 as usize] else {
        return false;
    };
    let tag_str = tree.interner.resolve(tag);
    let is_form = matches!(
        tag_str.to_ascii_lowercase().as_str(),
        "button" | "input" | "select" | "textarea"
    );
    // Override-aware so a JS `setAttribute('disabled')` is seen, not just the
    // parsed attribute.
    is_form && tree.has_node_attribute(node_id, "disabled")
}

fn is_empty(tree: &DomTree, node_id: NodeId) -> bool {
    for current in tree.children(node_id) {
        match &tree.nodes[current.0 as usize] {
            NodeData::Element { .. } => return false,
            NodeData::Text(text) if !text.trim().is_empty() => return false,
            _ => {}
        }
    }
    true
}

fn parent_element(tree: &DomTree, node_id: NodeId) -> Option<NodeId> {
    let parent_id = tree.parent(node_id)?;
    if matches!(&tree.nodes[parent_id.0 as usize], NodeData::Element { .. }) {
        Some(parent_id)
    } else {
        None
    }
}

fn prev_sibling_element(tree: &DomTree, node_id: NodeId) -> Option<NodeId> {
    let parent = parent_element(tree, node_id)?;

    let mut prev: Option<NodeId> = None;
    for current in tree.children(parent) {
        if current == node_id {
            break;
        }
        if matches!(&tree.nodes[current.0 as usize], NodeData::Element { .. }) {
            prev = Some(current);
        }
    }
    prev
}

#[cfg(test)]
mod tests {
    use super::match_attr_value;
    use parcel_selectors::attr::{AttrSelectorOperator, ParsedCaseSensitivity};

    // A byte-index slice on a multi-byte UTF-8 attribute value must not panic.
    // Regression: prefix/suffix/dash matching used `&str` byte slicing, which
    // panicked on Cyrillic/CJK attribute values (and aborted the parallel
    // cascade for the whole process).
    #[test]
    fn non_ascii_attr_prefix_suffix_no_panic() {
        let cs = ParsedCaseSensitivity::CaseSensitive;
        // Cyrillic value; expected length lands mid-char if sliced as `&str`.
        assert!(match_attr_value(
            "Привет",
            AttrSelectorOperator::Prefix,
            "При",
            cs
        ));
        assert!(match_attr_value(
            "Привет",
            AttrSelectorOperator::Suffix,
            "вет",
            cs
        ));
        // Mismatched expected of a byte length that would split a char.
        assert!(!match_attr_value(
            "Привет",
            AttrSelectorOperator::Prefix,
            "xy",
            cs
        ));
        assert!(!match_attr_value(
            "日本語",
            AttrSelectorOperator::Suffix,
            "中文",
            cs
        ));
        // ASCII behavior unchanged.
        assert!(match_attr_value(
            "main-content",
            AttrSelectorOperator::DashMatch,
            "main",
            cs
        ));
    }
}
