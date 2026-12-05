//! Zero-cost AccessKit accessibility helpers for the subtitle grid.
//!
//! All node builders are gated behind a single per-frame `has_accesskit_node(accesskit_root_id())`
//! check so disabled frames incur zero allocations and zero per-row work.

use super::format_ass_time_bytes;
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

/// Emits the grid container node (`Role::Table`) with localized label, row count, scroll range, and viewport bounds.
pub(crate) fn emit_grid_container(
    ctx: &Context,
    grid_id: Id,
    label: &str,
    total_rows: usize,
    scroll_y: f32,
    max_scroll_y: f32,
    bounds: Rect,
) {
    ctx.accesskit_node_builder(grid_id, |node| {
        node.set_role(accesskit::Role::Table);
        node.set_label(label);
        node.set_row_count(total_rows);
        node.set_scroll_y(f64::from(scroll_y));
        node.set_scroll_y_min(0.0);
        node.set_scroll_y_max(f64::from(max_scroll_y));
        node.set_bounds(to_ak_rect(bounds));
    });
}

/// Emits one visible subtitle row node (`Role::Row`) as a child of the grid container.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_grid_row(
    ctx: &Context,
    row_id: Id,
    vis_idx: usize,
    row_idx: usize,
    start_cs: u32,
    end_cs: u32,
    style: &str,
    display_text: &str,
    is_selected: bool,
    is_active: bool,
    row_rect: Rect,
) {
    let mut start_buf = [0u8; 16];
    let mut end_buf = [0u8; 16];
    let start_txt =
        std::str::from_utf8(format_ass_time_bytes(start_cs, &mut start_buf)).unwrap_or("");
    let end_txt = std::str::from_utf8(format_ass_time_bytes(end_cs, &mut end_buf)).unwrap_or("");
    let label = format!(
        "Line {} | {} - {} | {} | {}",
        row_idx + 1,
        start_txt,
        end_txt,
        style,
        display_text
    );
    ctx.accesskit_node_builder(row_id, |node| {
        node.set_role(accesskit::Role::Row);
        node.set_label(label);
        node.set_row_index(vis_idx);
        node.set_selected(is_selected || is_active);
        node.set_bounds(to_ak_rect(row_rect));
    });
}

/// Updates the grid container's active descendant and final clamped scroll offset.
pub(crate) fn finish_grid_container(
    ctx: &Context,
    grid_id: Id,
    active_node: Option<accesskit::NodeId>,
    scroll_y: f32,
) {
    ctx.accesskit_node_builder(grid_id, |node| {
        if let Some(active_id) = active_node {
            node.set_active_descendant(active_id);
        }
        node.set_scroll_y(f64::from(scroll_y));
    });
}
