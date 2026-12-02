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
