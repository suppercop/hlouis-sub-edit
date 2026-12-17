//! W5 regression and fast-path equivalence tests for `grid-model`.

use grid_model::{FoldRange, FontMetrics, GridModel, OverlapIndex, RowFlags, RowTiming};

struct FixedFont;
impl FontMetrics for FixedFont {
    fn row_height(&self) -> f32 {
        20.0
    }
}

fn naive_overlaps(rows: &[RowTiming]) -> Vec<bool> {
    let active = |t: RowTiming| !t.is_comment && t.end_cs > t.start_cs;
    (0..rows.len())
        .map(|i| {
            if !active(rows[i]) {
                return false;
            }
            (0..rows.len()).any(|j| {
                j != i
                    && active(rows[j])
                    && rows[i].start_cs < rows[j].end_cs
                    && rows[j].start_cs < rows[i].end_cs
            })
        })
        .collect()
}

#[test]
fn regression_collapsing_fold_prunes_hidden_selected_rows() {
    let rows: Vec<RowTiming> = (0..6u32)
        .map(|i| RowTiming {
            start_cs: i * 100,
            end_cs: i * 100 + 80,
            is_comment: false,
        })
        .collect();
    let mut model = GridModel::new();
    model.load_rows(&rows);
    model.set_folds(vec![FoldRange {
        id: 0,
        start: 1,
        end: 4,
        collapsed: false,
    }]);
    // Active row 0 is outside the fold, but row 3 is inside the fold.
    model.set_selection(Some(0), &[0, 3]);
    assert_eq!(model.selected_indices(), vec![0, 3]);

    assert!(model.toggle_fold_at(1));
    assert_eq!(model.active_row(), Some(0));
    assert_eq!(model.selected_indices(), vec![0]);
    assert_eq!(model.selected_count(), 1);
}

#[test]
fn regression_scroll_to_active_ignores_non_positive_or_nan_viewport() {
    let rows: Vec<RowTiming> = (0..10u32)
        .map(|i| RowTiming {
            start_cs: i * 100,
            end_cs: i * 100 + 80,
            is_comment: false,
        })
        .collect();
    let mut model = GridModel::new();
    model.load_rows(&rows);
    model.click(5);
    model.scroll_y = 40.0;
    model.scroll_to_active(-100.0, &FixedFont);
    assert!((model.scroll_y - 40.0).abs() < 1e-6);
    model.scroll_to_active(f32::NAN, &FixedFont);
    assert!((model.scroll_y - 40.0).abs() < 1e-6);
    model.scroll_to_active(0.0, &FixedFont);
    assert!((model.scroll_y - 40.0).abs() < 1e-6);
}

#[test]
fn equivalence_overlap_rebuild_fast_paths_match_naive_quadratic() {
    let sorted: Vec<RowTiming> = (0..60u32)
        .map(|i| RowTiming {
            start_cs: i * 10,
            end_cs: if i % 7 == 0 { i * 10 + 25 } else { i * 10 + 8 },
            is_comment: i % 11 == 0,
        })
        .collect();
    let reversed: Vec<RowTiming> = sorted.iter().rev().copied().collect();
    let equal_starts: Vec<RowTiming> = (0..30u32)
        .map(|i| RowTiming {
            start_cs: (i / 3) * 10,
            end_cs: (i / 3) * 10 + if i % 2 == 0 { 5 } else { 0 },
            is_comment: i % 5 == 0,
        })
        .collect();

    for (label, case) in [
        ("sorted", sorted),
        ("reversed", reversed),
        ("equal_starts", equal_starts),
    ] {
        let mut idx = OverlapIndex::default();
        idx.rebuild(&case);
        let expected = naive_overlaps(&case);
        for (i, &exp) in expected.iter().enumerate() {
            assert_eq!(idx.is_overlapping(i), exp, "{label} row {i}");
        }
    }
}

#[test]
fn equivalence_visible_rows_sorted_fast_path_matches_unsorted_path() {
    let rows: Vec<RowTiming> = (0..40u32)
        .map(|i| RowTiming {
            start_cs: i * 10,
            end_cs: i * 10 + 15,
            is_comment: i % 6 == 0,
        })
        .collect();
    let mut m_sorted = GridModel::new();
    m_sorted.load_rows(&rows);

    // Force `active_starts_sorted = false` via a harmless out-of-order edit and restore.
    let mut m_unsorted = GridModel::new();
    m_unsorted.load_rows(&rows);
    m_unsorted.update_row_timing(
        39,
        RowTiming {
            start_cs: 0,
            end_cs: 5,
            is_comment: false,
        },
    );
    m_unsorted.update_row_timing(39, rows[39]);

    let mut vis_a: Vec<RowFlags> = Vec::new();
    let mut vis_b: Vec<RowFlags> = Vec::new();
    for vt in [0u32, 55, 200, 395, 500] {
        m_sorted.visible_rows_into(200.0, &FixedFont, Some(vt), &mut vis_a);
        m_unsorted.visible_rows_into(200.0, &FixedFont, Some(vt), &mut vis_b);
        assert_eq!(vis_a, vis_b, "mismatch at video_time_cs={vt}");
    }
}

#[test]
fn equivalence_single_selected_click_fast_path_all_transitions() {
    // Empty grid: clicks are no-ops.
    let mut empty = GridModel::new();
    empty.click(0);
    assert_eq!(empty.selected_count(), 0);
    assert_eq!(empty.active_row(), None);

    // 1-row grid: select_all + click.
    let one_row = [RowTiming {
        start_cs: 0,
        end_cs: 100,
        is_comment: false,
    }];
    let mut m1 = GridModel::new();
    m1.load_rows(&one_row);
    m1.select_all();
    m1.click(0);
    assert_eq!(m1.selected_indices(), vec![0]);
    assert_eq!(m1.selected_count(), 1);

    // Multi-word grid (200 rows) covering ctrl_click deselecting active_row, shift_click,
    // select_all, fold pruning, out-of-bounds clicks, and rapid consecutive clicks.
    let rows: Vec<RowTiming> = (0..200u32)
        .map(|i| RowTiming {
            start_cs: i * 10,
            end_cs: i * 10 + 8,
            is_comment: false,
        })
        .collect();
    let mut m = GridModel::new();
    m.load_rows(&rows);
    m.click(10);
    assert_eq!(m.selected_indices(), vec![10]);
    // Multi-select via ctrl_click, then deselect active row so selected_count == 1 with
    // active_row != previously clicked row, then plain click another row.
    m.ctrl_click(130);
    assert_eq!(m.selected_indices(), vec![10, 130]);
    m.ctrl_click(130);
    assert_eq!(m.selected_indices(), vec![10]);
    m.click(199);
    assert_eq!(m.selected_indices(), vec![199]);
    assert_eq!(m.selected_count(), 1);
    assert_eq!(m.active_row(), Some(199));

    // Out-of-bounds click does not corrupt selection.
    m.click(200);
    assert_eq!(m.selected_indices(), vec![199]);

    // Shift-click range then plain click clears entire range.
    m.click(5);
    m.shift_click(75);
    assert_eq!(m.selected_count(), 71);
    m.click(150);
    assert_eq!(m.selected_indices(), vec![150]);
    assert_eq!(m.selected_count(), 1);

    // Select all then plain click clears all 200 rows cleanly.
    m.select_all();
    assert_eq!(m.selected_count(), 200);
    m.click(42);
    assert_eq!(m.selected_indices(), vec![42]);
    assert_eq!(m.selected_count(), 1);
}

#[test]
fn w24_12_create_fold_from_selection_refuses_hidden_filtered_rows() {
    let rows: Vec<RowTiming> = (0..6u32)
        .map(|i| RowTiming {
            start_cs: i * 100,
            end_cs: i * 100 + 80,
            is_comment: false,
        })
        .collect();
    let mut m = GridModel::new();
    m.load_rows(&rows);
    // Quick filter hides row 2 (between selected visible rows 1 and 4).
    m.set_filter_mask(Some(vec![1, 1, 0, 1, 1, 1]));
    m.click(1);
    m.shift_click(4);
    assert_eq!(m.selected_indices(), vec![1, 3, 4]);

    // Must refuse to create a fold across hidden row 2 (Audit #12).
    assert!(
        !m.create_fold_from_selection(),
        "must not fold over row 2 hidden by quick filter"
    );
    assert_eq!(
        m.folds(),
        [],
        "no fold should be created when intermediate rows are filtered out"
    );

    // Selecting only contiguous visible rows (3..=4) IS allowed under filter.
    m.click(3);
    m.shift_click(4);
    assert!(
        m.create_fold_from_selection(),
        "contiguous visible selection 3..=4 must still fold cleanly"
    );
    assert_eq!(
        m.folds(),
        &[FoldRange {
            id: 0,
            start: 3,
            end: 4,
            collapsed: true,
        }]
    );
}
