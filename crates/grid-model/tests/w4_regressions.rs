//! W4 regression and fast-path equivalence tests for `grid-model`.

use ass_core::{AssEvent, AssTime, ScriptFile};
use grid_model::{
    FoldRange, FontMetrics, GridModel, LineFilter, OverlapIndex, RowFlags, RowTiming,
};

struct FixedFont;
impl FontMetrics for FixedFont {
    fn row_height(&self) -> f32 {
        20.0
    }
}

fn make_rows(n: usize) -> Vec<RowTiming> {
    (0..n)
        .map(|i| {
            #[allow(clippy::cast_possible_truncation)]
            let start = (i as u32) * 100;
            RowTiming {
                start_cs: start,
                end_cs: start + 80,
                is_comment: false,
            }
        })
        .collect()
}

#[test]
fn regression_filter_mask_hiding_active_row_does_not_corrupt_selection_bitset() {
    let mut model = GridModel::new();
    model.load_rows(&make_rows(5));
    // Active is row 0; selected is {0, 2} (selected_count == 2).
    model.set_selection(Some(0), &[0, 2]);
    assert_eq!(model.selected_count(), 2);

    // Hide row 0 while keeping rows 1..5 visible. Previously, clearing bit 0 left
    // selected_count == 1 (only bit 2 set) while active_row was still Some(0), so
    // `click(1)` fast-path cleared bit 0 (already 0) and set bit 1 -> {1, 2} with count 1!
    model.set_filter_mask(Some(vec![0, 1, 1, 1, 1]));
    assert_eq!(model.active_row(), Some(1));
    assert_eq!(model.selected_count(), 1);
    assert_eq!(model.selected_indices(), vec![1]);

    // Subsequent click must cleanly move the single selection without zombie bits.
    model.click(3);
    assert_eq!(model.selected_count(), 1);
    assert_eq!(model.selected_indices(), vec![3]);
}

#[test]
fn regression_clear_filter_restores_active_row_after_empty_filter() {
    let mut model = GridModel::new();
    model.load_rows(&make_rows(5));
    model.set_filter_mask(Some(vec![0; 5]));
    assert_eq!(model.active_row(), None);
    assert_eq!(model.selected_count(), 0);

    model.clear_filter();
    assert_eq!(model.visible_row_count(), 5);
    assert_eq!(model.active_row(), Some(0));
    assert_eq!(model.selected_indices(), vec![0]);
}

#[test]
fn regression_toggle_fold_at_with_filtered_header_never_activates_hidden_row() {
    let mut model = GridModel::new();
    model.load_rows(&make_rows(6));
    model.set_folds(vec![FoldRange {
        id: 0,
        start: 1,
        end: 4,
        collapsed: false,
    }]);
    // Hide the fold header (row 1), keep rows 0, 2, 5 visible.
    model.set_filter_mask(Some(vec![1, 0, 1, 0, 0, 1]));
    model.click(2);
    assert_eq!(model.active_row(), Some(2));

    // Collapsing fold 1..=4 hides row 2; header row 1 is also hidden by filter, so active
    // must fall back to a visible row (row 0), NOT hidden row 1.
    assert!(model.toggle_fold_at(1));
    let active = model.active_row().expect("visible fallback");
    assert!(
        model.visible_index_of(active).is_some(),
        "active row {active} must be visible"
    );
    assert_eq!(active, 0);
}

#[test]
fn regression_ctrl_click_ignores_hidden_rows_and_nan_viewport_is_safe() {
    let mut model = GridModel::new();
    model.load_rows(&make_rows(5));
    model.set_filter_mask(Some(vec![1, 0, 1, 0, 1]));
    model.click(0);
    model.ctrl_click(1); // hidden row
    assert_eq!(model.selected_indices(), vec![0]);
    assert_eq!(model.selected_count(), 1);

    let mut vis: Vec<RowFlags> = Vec::new();
    model.visible_rows_into(f32::NAN, &FixedFont, Some(0), &mut vis);
    assert_eq!(vis, []);
    model.visible_rows_into(f32::INFINITY, &FixedFont, Some(0), &mut vis);
    assert_eq!(vis, []);
}

#[test]
fn equivalence_fast_paths_match_plain_state_across_filters_and_select_all() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..130u32 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 80),
            if i % 3 == 0 {
                r"{\k20}Ka{\kf30}ra".to_owned()
            } else {
                format!("Line {i}")
            },
        );
        if i % 3 == 0 {
            ev.set_style("OP-Romaji".to_owned());
        }
        sec.push_event(ev);
    }

    let mut model = GridModel::new();
    model.load_script(&script);

    // Repeated select_all (tests all_rows_selected fast path) -> click -> select_all.
    model.select_all();
    assert_eq!(model.selected_count(), 130);
    assert_eq!(model.selected_indices().len(), 130);
    model.select_all();
    assert_eq!(model.selected_count(), 130);
    assert_eq!(model.selected_indices().len(), 130);

    // Switch filter while all_rows_selected was true: must clear fast-path flag and scope select_all.
    model.set_line_filter(LineFilter::Karaoke);
    model.select_all();
    let kara_expected: Vec<usize> = (0..130).filter(|i| i % 3 == 0).collect();
    assert_eq!(model.selected_indices(), kara_expected);
    assert_eq!(model.selected_count(), kara_expected.len());

    // Switch back to All: select_all must select all 130 rows again (not remain stuck on subset).
    model.set_line_filter(LineFilter::All);
    model.select_all();
    assert_eq!(model.selected_count(), 130);
    assert_eq!(model.selected_indices().len(), 130);

    // OverlapIndex u32::MAX end_cs boundary check.
    let mut idx = OverlapIndex::default();
    let edge = vec![
        RowTiming {
            start_cs: u32::MAX - 10,
            end_cs: u32::MAX,
            is_comment: false,
        },
        RowTiming {
            start_cs: u32::MAX - 5,
            end_cs: u32::MAX,
            is_comment: false,
        },
    ];
    idx.rebuild(&edge);
    assert!(idx.is_overlapping(0));
    assert!(idx.is_overlapping(1));
    idx.update_row(
        1,
        RowTiming {
            start_cs: 0,
            end_cs: 10,
            is_comment: false,
        },
    );
    assert!(!idx.is_overlapping(0));
    assert!(!idx.is_overlapping(1));
}
