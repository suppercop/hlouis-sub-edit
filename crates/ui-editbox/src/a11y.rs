//! Zero-cost AccessKit accessibility helpers for the subtitle edit box.
//!
//! All calls are gated behind a single per-frame `has_accesskit_node(accesskit_root_id())` check
//! so disabled frames incur zero allocations and zero extra context locks.

use egui::{Context, Id, Rect, accesskit};

#[inline]
fn to_ak_rect(r: Rect) -> accesskit::Rect {
    accesskit::Rect {
        x0: f64::from(r.min.x),
        y0: f64::from(r.min.y),
        x1: f64::from(r.max.x),
        y1: f64::from(r.max.y),
    }
}

/// Attaches an accessible label to an existing egui widget node.
#[inline]
pub(crate) fn set_label(ctx: &Context, id: Id, label: &str) {
    ctx.accesskit_node_builder(id, |node| {
        node.set_label(label);
    });
}

/// Attaches an accessible label and value to an existing egui widget node (e.g. `ComboBox` or `TextEdit`).
#[inline]
pub(crate) fn set_label_and_value(ctx: &Context, id: Id, label: &str, value: &str) {
    ctx.accesskit_node_builder(id, |node| {
        node.set_label(label);
        node.set_value(value);
    });
}

/// Emits a custom-painted button node (`Role::Button`) with label, click action, and bounds.
#[inline]
pub(crate) fn emit_button(ctx: &Context, id: Id, label: &str, rect: Rect) {
    ctx.accesskit_node_builder(id, |node| {
        node.set_role(accesskit::Role::Button);
        node.set_label(label);
        node.add_action(accesskit::Action::Click);
        node.set_bounds(to_ak_rect(rect));
    });
}

/// Emits a read-only label readout node (`Role::Label`) with label, value, and bounds.
#[inline]
pub(crate) fn emit_readout(ctx: &Context, id: Id, label: &str, value: &str, rect: Rect) {
    ctx.accesskit_node_builder(id, |node| {
        node.set_role(accesskit::Role::Label);
        node.set_label(label);
        node.set_value(value);
        node.set_bounds(to_ak_rect(rect));
    });
}
