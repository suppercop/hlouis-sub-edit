use grid_model::{GridModel, RowTiming};

#[test]
fn h20_2_same_start_nested_folds_both_reachable_from_gutter() {
    let mut model = GridModel::default();
    let timings: Vec<RowTiming> = (0..10)
        .map(|i| RowTiming {
            start_cs: i * 100,
            end_cs: i * 100 + 80,
            is_comment: false,
        })
        .collect();
    model.load_rows(&timings);

    // Create Inner 2..=5 and Outer 2..=8 sharing start row 2.
    model.set_selection(Some(2), &[2, 3, 4, 5]);
    assert!(model.create_fold_from_selection());
    model.set_selection(Some(2), &[2, 3, 4, 5, 6, 7, 8]);
    assert!(model.create_fold_from_selection());

    // Remove must act on the header actually displayed, for all four collapse states.
    for toggles in 0..4 {
        let mut copy = model.clone();
        for _ in 0..toggles {
            assert!(copy.toggle_fold_at(2));
        }
        let (_, count) = copy.fold_header_at(2).unwrap();
        assert!(copy.remove_fold_at(2));
        assert_eq!(copy.folds().len(), 1);
        assert_eq!(copy.folds()[0].end, if count == 7 { 5 } else { 8 });
        assert_eq!(copy.active_row(), Some(2));
    }

    // Initially both are collapsed -> rows 3..=8 hidden -> 4 visible rows (0, 1, 2, 9).
    assert_eq!(model.visible_row_count(), 4);
    assert_eq!(model.fold_header_at(2), Some((true, 7)));

    // 1st click on row 2 opens Outer (2..=8), leaving Inner (2..=5) collapsed -> 7 visible rows.
    assert!(model.toggle_fold_at(2));
    assert_eq!(model.visible_row_count(), 7);
    assert_eq!(model.fold_header_at(2), Some((true, 4)));

    // 2nd click on row 2 opens Inner (2..=5) -> all 10 rows visible.
    assert!(model.toggle_fold_at(2));
    assert_eq!(model.visible_row_count(), 10);
    assert_eq!(model.fold_header_at(2), Some((false, 7)));

    // 3rd click on row 2 closes Outer (2..=8) so Outer is reachable from row 2!
    assert!(model.toggle_fold_at(2));
    assert_eq!(
        model.visible_row_count(),
        4,
        "clicking row 2 when both Outer (2..=8) and Inner (2..=5) are open must close Outer"
    );
    assert_eq!(model.fold_header_at(2), Some((true, 7)));

    // 4th click on row 2 re-opens Outer -> all 10 rows visible again (Inner remained open).
    assert!(model.toggle_fold_at(2));
    assert_eq!(model.visible_row_count(), 10);

    // Clicking inside Inner (row 3) still toggles Inner (2..=5) -> 7 visible rows.
    assert!(model.toggle_fold_at(3));
    assert_eq!(model.visible_row_count(), 7);
    assert!(model.remove_fold_at(3));
    assert_eq!(model.fold_header_at(2), Some((false, 7)));
    assert_eq!(model.visible_row_count(), 10);
}
