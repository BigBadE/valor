//! Change notification system.
//!
//! Broadcasts CSS property changes and DOM updates to subscribers.
//! Subscribers decide what to do with the notifications based on their own
//! visibility tracking and property interest logic.

use crate::NodeId;
use lightningcss::properties::{Property, PropertyId};
use std::sync::RwLock;

/// DOM broadcast events sent to subscribers.
#[derive(Debug, Clone, Copy)]
pub enum DomBroadcast {
    /// A new node was created and attached to a parent.
    CreateNode { node: NodeId, parent: NodeId },
    /// A node was removed from its parent (DOM `removeChild` / `node.remove()`).
    /// The structural-axis counterpart to [`DomBroadcast::CreateNode`]: a
    /// layout subscriber drops the node's cached state and invalidates the
    /// parent's child set so child-set-dependent formulas (sibling offsets,
    /// container sizes) revalidate.
    RemoveNode { node: NodeId, parent: NodeId },
    /// A node was reparented (DOM `newParent.appendChild(node)` moving it out of
    /// its old parent). The structural-axis MOVE: a layout subscriber
    /// invalidates *both* parents' child sets so child-set-dependent formulas
    /// (sibling offsets, container sizes) revalidate on each, and purges the
    /// moved node's stale cache so its box re-resolves against the new parent.
    MoveNode {
        node: NodeId,
        old_parent: NodeId,
        new_parent: NodeId,
    },
}

/// Trait for subscribers that receive property and DOM notifications.
pub trait Subscriber: Send + Sync {
    /// Called when a CSS property changes on a node.
    fn on_property(&self, node: NodeId, property: &Property<'static>);

    /// Called when a CSS property is *removed* from a node (e.g. an incremental
    /// restyle dropped a rule, reverting the property to its inherited / initial
    /// value). A layout subscriber invalidates exactly the formulas that read it.
    /// Default: no-op.
    fn on_property_removed(&self, node: NodeId, prop_id: &PropertyId<'static>) {
        let _ = (node, prop_id);
    }

    /// Called when the DOM structure changes.
    fn on_dom(&self, update: DomBroadcast);

    /// Called once parsing is complete and the cascade is final. Subscribers
    /// that deferred work for not-yet-confident nodes (e.g. layout) drain it
    /// here. Default: no-op.
    fn on_finalize(&self) {}
}

/// Change notification broadcaster.
/// Notifies all registered subscribers when CSS properties or DOM structure change.
pub struct Subscriptions {
    subscribers: RwLock<Vec<Box<dyn Subscriber>>>,
}

impl Default for Subscriptions {
    fn default() -> Self {
        Self::new()
    }
}

impl Subscriptions {
    /// Create a new empty subscription broadcaster.
    pub fn new() -> Self {
        Self {
            subscribers: RwLock::new(Vec::new()),
        }
    }

    /// Add a subscriber to receive notifications.
    pub fn add_subscriber(&self, subscriber: Box<dyn Subscriber>) {
        if let Ok(mut subs) = self.subscribers.write() {
            subs.push(subscriber);
        }
    }

    /// Notify all subscribers that a property changed on a node.
    pub fn notify_property(&self, node: NodeId, property: &Property<'static>) {
        if let Ok(subs) = self.subscribers.read() {
            for subscriber in subs.iter() {
                subscriber.on_property(node, property);
            }
        }
    }

    /// Notify all subscribers that a property was removed from a node.
    pub fn notify_property_removed(&self, node: NodeId, prop_id: &PropertyId<'static>) {
        if let Ok(subs) = self.subscribers.read() {
            for subscriber in subs.iter() {
                subscriber.on_property_removed(node, prop_id);
            }
        }
    }

    /// Notify all subscribers that a node was removed from its parent.
    pub fn notify_remove_node(&self, node: NodeId, parent: NodeId) {
        self.notify_dom(DomBroadcast::RemoveNode { node, parent });
    }

    /// Notify all subscribers that a node was reparented (moved) from
    /// `old_parent` to `new_parent`.
    pub fn notify_move_node(&self, node: NodeId, old_parent: NodeId, new_parent: NodeId) {
        self.notify_dom(DomBroadcast::MoveNode {
            node,
            old_parent,
            new_parent,
        });
    }

    /// Notify all subscribers of a DOM update.
    pub fn notify_dom(&self, update: DomBroadcast) {
        if let Ok(subs) = self.subscribers.read() {
            for subscriber in subs.iter() {
                subscriber.on_dom(update);
            }
        }
    }

    /// Notify all subscribers that parsing is complete (cascade final).
    pub fn notify_finalize(&self) {
        if let Ok(subs) = self.subscribers.read() {
            for subscriber in subs.iter() {
                subscriber.on_finalize();
            }
        }
    }
}
