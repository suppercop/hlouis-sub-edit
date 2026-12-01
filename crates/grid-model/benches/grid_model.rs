use criterion::{Criterion, criterion_group, criterion_main};
use grid_model::{FontMetrics, GridModel, LineFilter, OverlapIndex, RowFlags, RowTiming};
use std::hint::black_box;

struct FixedFont;
impl FontMetrics for FixedFont {
    fn row_height(&self) -> f32 {
        20.0
    }
}

fn build_200k_rows() -> Vec<RowTiming> {
    (0..200_000u32)
        .map(|i| {
            let s = i * 5;
            let e = if i % 50 == 0 { s + 12 } else { s + 4 };
            RowTiming {
                start_cs: s,
                end_cs: e,
                is_comment: i % 100 == 0,
            }
        })
        .collect()
}

fn build_200k_mixed_script() -> ass_core::ScriptFile {
    let mut script = ass_core::ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        let s = ass_core::AssTime::from_cs(i * 5);
        let e = ass_core::AssTime::from_cs(i * 5 + 40);
        let mut ev = if i % 10 == 0 {
            let mut k = ass_core::AssEvent::dialogue(s, e, r"{\k30}Ka{\kf40}ra".to_owned());
            k.set_style("OP-Romaji".to_owned());
            k
        } else {
            ass_core::AssEvent::dialogue(s, e, r"{\an8}Dialogue line".to_owned())
        };
        if i == 0 {
            ev.set_effect("template line".to_owned());
        }
        sec.push_event(ev);
    }
    script
}

fn bench_grid_model(c: &mut Criterion) {
    let rows = build_200k_rows();

    c.bench_function("grid_model_overlap_rebuild_200k", |b| {
        let mut idx = OverlapIndex::default();
        b.iter(|| {
            idx.rebuild(black_box(&rows));
            black_box(idx.len());
        });
    });

    let mut grid = GridModel::new();
    grid.load_rows(&rows);
    grid.scroll_y = 50_000.0;

    let mut vis_buf: Vec<RowFlags> = Vec::with_capacity(64);
    c.bench_function("grid_model_visible_60_rows_flags", |b| {
        b.iter(|| {
            grid.visible_rows_into(1180.0, &FixedFont, Some(12_500), &mut vis_buf);
            black_box(vis_buf.len());
        });
    });

    c.bench_function("grid_model_incremental_overlap_update_1_row", |b| {
        let mut t = 500_000u32;
        b.iter(|| {
            t = t.wrapping_add(3);
            grid.update_row_timing(
                100_000,
                RowTiming {
                    start_cs: t,
                    end_cs: t + 10,
                    is_comment: false,
                },
            );
            black_box(t);
        });
    });

    c.bench_function("grid_model_select_all_200k", |b| {
        b.iter(|| {
            grid.select_all();
            black_box(grid.selected_count());
        });
    });

    // Additional unbenched hot paths (appended after existing benches with fresh state).
    let mut fresh_grid = GridModel::new();
    fresh_grid.load_rows(&rows);
    c.bench_function("grid_model_click_200k", |b| {
        let mut r = 0usize;
        b.iter(|| {
            r = (r + 17) % 200_000;
            fresh_grid.click(black_box(r));
            black_box(fresh_grid.active_row());
        });
    });

    let unsorted_rows: Vec<RowTiming> = rows.iter().rev().copied().collect();
    c.bench_function("grid_model_overlap_rebuild_200k_unsorted", |b| {
        let mut idx = OverlapIndex::default();
        b.iter(|| {
            idx.rebuild(black_box(&unsorted_rows));
            black_box(idx.len());
        });
    });

    // New bench appended after existing ones with fresh state: O(1) filter switch on 200k lines.
    let mixed_script = build_200k_mixed_script();
    let mut filter_grid = GridModel::new();
    filter_grid.load_script(&mixed_script);
    filter_grid.click(100_000);
    c.bench_function("filter_switch_200k", |b| {
        let mut step = 0usize;
        b.iter(|| {
            step = step.wrapping_add(1);
            let next = match step % 3 {
                0 => LineFilter::All,
                1 => LineFilter::Dialogue,
                _ => LineFilter::Karaoke,
            };
            filter_grid.set_line_filter(black_box(next));
            black_box(filter_grid.visible_row_count());
        });
    });

    // New bench appended after existing ones with fresh state: real 200k-row bitset select_all.
    let mut select_fresh_grid = GridModel::new();
    select_fresh_grid.load_rows(&rows);
    c.bench_function("grid_model_select_all_200k_fresh", |b| {
        b.iter(|| {
            select_fresh_grid.click(black_box(0));
            select_fresh_grid.select_all();
            black_box(select_fresh_grid.selected_count());
        });
    });
}

criterion_group!(benches, bench_grid_model);
criterion_main!(benches);
