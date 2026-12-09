//! Shared modules for the `hlouis-sub-edit` application binary and benchmarks.

pub mod bench_ui;
pub mod ffi;
pub mod grid;
pub mod ico_res;
pub mod metrics;
pub mod sample_ass;
pub mod syntax;
pub mod theme;

use crate::theme::ThemePalette;
use eframe::egui;
use egui_extras::{Column, TableBuilder, TableRow};
use std::sync::Arc;

const ROW_CACHE_SLOTS: usize = 256;
const SHARED_TEXT_SLOTS: usize = 256;

type CachedCellEntry = Option<(i32, Arc<egui::Galley>)>;
type CachedRowCols = [CachedCellEntry; 6];

#[derive(Clone)]
struct CachedRowGalleys {
    row_idx: usize,
    version: u64,
    palette_sig: u64,
    dpi_bits: u32,
    cols: CachedRowCols,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SharedCellKey {
    col_idx: usize,
    width_key: i32,
    palette_sig: u64,
    dpi_bits: u32,
    color: egui::Color32,
}

#[derive(Clone)]
struct SharedTextEntry {
    key: SharedCellKey,
    text: String,
    galley: Arc<egui::Galley>,
}

#[derive(Clone)]
struct CachedHeaders {
    titles: [String; 6],
    body_font: egui::FontId,
    color: egui::Color32,
    dpi_bits: u32,
    galleys: [Arc<egui::Galley>; 6],
}

/// Direct-mapped ring cache of shaped cell galleys for recently visible grid rows
/// plus a shared string-level cache for repeated values (`CPS`, `Style`) and header labels.
#[derive(Clone, Default)]
pub struct RowGalleyCache {
    slots: Vec<Option<CachedRowGalleys>>,
    shared: Vec<Option<SharedTextEntry>>,
    headers: Option<CachedHeaders>,
}

#[inline]
fn hash_shared_key(col_idx: usize, width_key: i32, text: &str) -> usize {
    let w = usize::try_from(width_key).unwrap_or(0);
    let mut h = 0x517c_c1b7_2722_0a95_usize ^ col_idx.wrapping_mul(0x9e37_79b9) ^ w;
    for &b in text.as_bytes() {
        h = (h ^ usize::from(b)).wrapping_mul(0x0100_0193);
    }
    h
}

struct RowPaintMeta {
    palette_sig: u64,
    dpi_bits: u32,
    body_font: egui::FontId,
    mono_font: egui::FontId,
}

#[derive(Clone, Copy)]
struct CellStyle {
    monospace: bool,
    truncate: bool,
    color: egui::Color32,
}

#[derive(Clone, Copy)]
struct RowVisualState {
    is_selected: bool,
    is_active: bool,
}

struct CellPaintSpec<'a> {
    col_idx: usize,
    text: &'a str,
    style: CellStyle,
    vis: RowVisualState,
    palette: &'a ThemePalette,
    meta: &'a RowPaintMeta,
}

fn paint_cell_text(
    row: &mut TableRow<'_, '_>,
    spec: &CellPaintSpec<'_>,
    row_cols: &mut CachedRowCols,
    shared: &mut Vec<Option<SharedTextEntry>>,
) {
    let idx = row.index();
    let style = spec.style;
    let vis = spec.vis;
    let m = spec.meta;
    let use_shared = matches!(spec.col_idx, 3 | 4);
    row.col(|ui| {
        paint_row_bg(ui, vis.is_selected, vis.is_active, idx, spec.palette);
        let rect = ui.max_rect();
        let width_key = if style.truncate {
            #[allow(clippy::cast_possible_truncation)]
            {
                rect.width().max(1.0).round() as i32
            }
        } else {
            0
        };

        // Always check per-row slot first for all 6 columns so cached scroll frames avoid
        // hashing shared string keys on every visible row.
        let cached_galley = row_cols[spec.col_idx]
            .as_ref()
            .filter(|(w, _)| *w == width_key)
            .map(|(_, g)| Arc::clone(g));

        let galley = if let Some(hit) = cached_galley {
            hit
        } else {
            let shared_key = if use_shared {
                Some(SharedCellKey {
                    col_idx: spec.col_idx,
                    width_key,
                    palette_sig: m.palette_sig,
                    dpi_bits: m.dpi_bits,
                    color: style.color,
                })
            } else {
                None
            };
            let shared_hit = shared_key.and_then(|key| {
                if shared.is_empty() {
                    None
                } else {
                    let h = hash_shared_key(key.col_idx, key.width_key, spec.text);
                    shared[h & (SHARED_TEXT_SLOTS - 1)]
                        .as_ref()
                        .filter(|slot| slot.key == key && slot.text == spec.text)
                        .map(|slot| Arc::clone(&slot.galley))
                }
            });
            let built = if let Some(hit) = shared_hit {
                hit
            } else {
                let font_id = if style.monospace {
                    m.mono_font.clone()
                } else {
                    m.body_font.clone()
                };
                let fresh = if style.truncate {
                    let mut job = egui::text::LayoutJob::single_section(
                        spec.text.to_owned(),
                        egui::TextFormat::simple(font_id, style.color),
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(1.0));
                    ui.fonts_mut(|f| f.layout_job(job))
                } else {
                    ui.fonts_mut(|f| f.layout_no_wrap(spec.text.to_owned(), font_id, style.color))
                };
                if let Some(key) = shared_key {
                    if shared.is_empty() {
                        shared.resize(SHARED_TEXT_SLOTS, None);
                    }
                    let h = hash_shared_key(key.col_idx, key.width_key, spec.text);
                    shared[h & (SHARED_TEXT_SLOTS - 1)] = Some(SharedTextEntry {
                        key,
                        text: spec.text.to_owned(),
                        galley: Arc::clone(&fresh),
                    });
                }
                fresh
            };
            row_cols[spec.col_idx] = Some((width_key, Arc::clone(&built)));
            built
        };

        let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5);
        let gsize = galley.size();
        let painter = ui.painter();
        if gsize.x > rect.width() || gsize.y > rect.height() {
            painter
                .with_clip_rect(rect)
                .galley(pos, galley, style.color);
        } else {
            painter.galley(pos, galley, style.color);
        }
    });
}

const fn palette_signature(p: &ThemePalette) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ if p.is_dark { 1 } else { 0 };
    let colors = [
        p.text_primary,
        p.text_muted,
        p.cps_normal,
        p.cps_warning,
        p.cps_critical,
    ];
    let mut ci = 0;
    while ci < colors.len() {
        let arr = colors[ci].to_array();
        let mut bi = 0;
        while bi < 4 {
            h ^= arr[bi] as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
            bi += 1;
        }
        ci += 1;
    }
    h
}

/// Grid CPS cell colour: critical at >= 25, warning at >= 18, else normal.
fn cps_color(cps: f32, palette: &ThemePalette) -> egui::Color32 {
    if cps >= 25.0 {
        palette.cps_critical
    } else if cps >= 18.0 {
        palette.cps_warning
    } else {
        palette.cps_normal
    }
}

fn render_grid_row_inner(
    row: &mut TableRow<'_, '_>,
    line: &grid::SubtitleLine,
    vis: RowVisualState,
    palette: &ThemePalette,
    cache: &mut RowGalleyCache,
    meta: &RowPaintMeta,
    clicked_row: &mut Option<(usize, bool, bool)>,
) {
    let idx = row.index();
    row.set_selected(vis.is_selected);

    let cps_color = cps_color(line.cps, palette);

    let cols: [(&str, CellStyle); 6] = [
        (
            line.number_str.as_str(),
            CellStyle {
                monospace: true,
                truncate: false,
                color: palette.text_muted,
            },
        ),
        (
            line.start_str.as_str(),
            CellStyle {
                monospace: true,
                truncate: false,
                color: palette.text_primary,
            },
        ),
        (
            line.end_str.as_str(),
            CellStyle {
                monospace: true,
                truncate: false,
                color: palette.text_primary,
            },
        ),
        (
            line.cps_str.as_str(),
            CellStyle {
                monospace: true,
                truncate: false,
                color: cps_color,
            },
        ),
        (
            &line.style,
            CellStyle {
                monospace: false,
                truncate: true,
                color: palette.text_muted,
            },
        ),
        (
            &line.text,
            CellStyle {
                monospace: false,
                truncate: true,
                color: palette.text_primary,
            },
        ),
    ];

    // Resolve the per-row cache slot once per row instead of up to 2× per cell.
    if cache.slots.is_empty() {
        cache.slots.resize(ROW_CACHE_SLOTS, None);
    }
    let slot = &mut cache.slots[idx & (ROW_CACHE_SLOTS - 1)];
    let matches = slot.as_ref().is_some_and(|e| {
        e.row_idx == idx
            && e.version == line.version
            && e.palette_sig == meta.palette_sig
            && e.dpi_bits == meta.dpi_bits
    });
    if !matches {
        *slot = Some(CachedRowGalleys {
            row_idx: idx,
            version: line.version,
            palette_sig: meta.palette_sig,
            dpi_bits: meta.dpi_bits,
            cols: [None, None, None, None, None, None],
        });
    }
    let row_cols = match slot {
        Some(entry) => &mut entry.cols,
        None => unreachable!(),
    };
    let shared = &mut cache.shared;

    for (col_idx, (text, style)) in cols.into_iter().enumerate() {
        let spec = CellPaintSpec {
            col_idx,
            text,
            style,
            vis,
            palette,
            meta,
        };
        paint_cell_text(row, &spec, row_cols, shared);
    }

    if row.response().clicked() {
        let (shift, ctrl) = row
            .response()
            .ctx
            .input(|i| (i.modifiers.shift, i.modifiers.command || i.modifiers.ctrl));
        *clicked_row = Some((idx, shift, ctrl));
    }
}

/// Renders the virtualized subtitle grid table over `grid`.
pub fn render_grid_table(
    ui: &mut egui::Ui,
    grid: &mut grid::GridState,
    palette: &ThemePalette,
    headers: [&str; 6],
) {
    let row_height = 22.0;
    let total_rows = grid.lines.len();
    let mut clicked_row: Option<(usize, bool, bool)> = None;
    let style_ref = ui.style();
    let meta = RowPaintMeta {
        palette_sig: palette_signature(palette),
        dpi_bits: ui.ctx().pixels_per_point().to_bits(),
        body_font: egui::TextStyle::Body.resolve(style_ref),
        mono_font: egui::TextStyle::Monospace.resolve(style_ref),
    };

    let strong_color = ui.visuals().strong_text_color();
    let headers_hit = grid.galley_cache.headers.as_ref().is_some_and(|h| {
        h.dpi_bits == meta.dpi_bits
            && h.color == strong_color
            && h.body_font == meta.body_font
            && h.titles.iter().zip(headers).all(|(a, b)| a == b)
    });
    if !headers_hit {
        let galleys = std::array::from_fn(|i| {
            ui.fonts_mut(|f| {
                f.layout_no_wrap(headers[i].to_owned(), meta.body_font.clone(), strong_color)
            })
        });
        grid.galley_cache.headers = Some(CachedHeaders {
            titles: std::array::from_fn(|i| headers[i].to_owned()),
            body_font: meta.body_font.clone(),
            color: strong_color,
            dpi_bits: meta.dpi_bits,
            galleys,
        });
    }
    let header_galleys: [Arc<egui::Galley>; 6] = match grid.galley_cache.headers.as_ref() {
        Some(h) => std::array::from_fn(|i| Arc::clone(&h.galleys[i])),
        None => unreachable!(),
    };

    if ui.style().interaction.selectable_labels {
        ui.style_mut().interaction.selectable_labels = false;
    }
    let mut table = TableBuilder::new(ui)
        .striped(false)
        .resizable(true)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .sense(egui::Sense::click())
        .column(Column::initial(64.0).at_least(44.0))
        .column(Column::initial(92.0).at_least(72.0))
        .column(Column::initial(92.0).at_least(72.0))
        .column(Column::initial(56.0).at_least(44.0))
        .column(Column::initial(88.0).at_least(60.0))
        .column(Column::remainder().at_least(180.0));

    if grid.scroll_to_active {
        grid.scroll_to_active = false;
        table = table.scroll_to_row(grid.active_row, None);
    }

    let lines = &grid.lines;
    let selected = &grid.selected;
    let active_row = grid.active_row;
    let galley_cache = &mut grid.galley_cache;

    table
        .header(24.0, |mut header| {
            for galley in &header_galleys {
                header.col(|ui| {
                    let rect = ui.max_rect();
                    let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5);
                    let painter = ui.painter();
                    if galley.size().x > rect.width() {
                        painter
                            .with_clip_rect(rect)
                            .galley(pos, Arc::clone(galley), strong_color);
                    } else {
                        painter.galley(pos, Arc::clone(galley), strong_color);
                    }
                });
            }
        })
        .body(|body| {
            body.rows(row_height, total_rows, |mut row| {
                let idx = row.index();
                render_grid_row_inner(
                    &mut row,
                    &lines[idx],
                    RowVisualState {
                        is_selected: selected.contains(&idx),
                        is_active: active_row == idx,
                    },
                    palette,
                    galley_cache,
                    &meta,
                    &mut clicked_row,
                );
            });
        });

    if let Some((idx, shift, ctrl)) = clicked_row {
        grid.click_row(idx, shift, ctrl);
    }
}

fn paint_row_bg(
    ui: &egui::Ui,
    is_selected: bool,
    is_active: bool,
    row_idx: usize,
    palette: &ThemePalette,
) {
    let rect = ui.max_rect();
    let bg = if is_selected {
        palette.row_selected
    } else if row_idx.is_multiple_of(2) {
        palette.row_even
    } else {
        palette.row_odd
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, bg);
    if is_active {
        painter.line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            egui::Stroke::new(1.0, palette.row_active_border),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_row_cache_populates_all_six_columns_and_headers_across_frames() {
        let ctx = egui::Context::default();
        let mut grid = grid::GridState::generate(128);
        let palette = ThemePalette::dark();
        let headers = ["#", "Start", "End", "CPS", "Style", "Text"];
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_max(
                egui::Pos2::ZERO,
                egui::Pos2::new(1200.0, 420.0),
            )),
            ..Default::default()
        };
        let mut out1 = ctx.run_ui(raw.clone(), |ui| {
            render_grid_table(ui, &mut grid, &palette, headers);
        });
        out1.textures_delta.clear();
        assert!(grid.galley_cache.headers.is_some());
        let cached_row = grid
            .galley_cache
            .slots
            .iter()
            .flatten()
            .next()
            .expect("at least one cached visible row");
        assert!(
            cached_row.cols.iter().all(Option::is_some),
            "all 6 columns (including CPS & Style) must be cached in row_cols"
        );
    }
}
