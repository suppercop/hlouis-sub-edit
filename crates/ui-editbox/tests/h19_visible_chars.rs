use ui_editbox::{count_visible_chars_and_cps, count_visible_chars_and_cps_with_options};

#[test]
fn h19_unclosed_brace_and_drawing_cases() {
    // (input, expected_max_line, expected_cps_at_100cs, expected_no_ws_no_punct_max_line)
    let cases: &[(&str, usize, u32, usize)] = &[
        ("Hello {world", 12, 11, 10),
        (r"Hi {\i1there", 12, 11, 9),
        (r"Hi {a\Nb", 5, 5, 3),
        (r"Hi {a\hb", 7, 5, 4),
        (r"A{\p1}m 0 0 l 10 10{\p0}B", 2, 2, 2),
        (r"A{\p+1}m 0 0 l 10 10{\p}B", 2, 2, 2),
        (r"A{\p1}m 0 0 l 10 10{\r}B", 2, 2, 2),
        (r"A{\p1}m 0 0 l 10 10{\rDefault}B", 2, 2, 2),
        (r"A{\p1}m 0 0{\rnd10}l 10 10{\p0}B", 2, 2, 2),
        (r"A{\p1}m 0 0{unclosed", 1, 1, 1),
        (r"{\p2}m 0 0 l 100 100", 0, 0, 0),
        (r"{\p0}Hello", 5, 5, 5),
        (r"{\i1}Hello {world", 12, 11, 10),
    ];

    for &(input, exp_max, exp_cps, exp_filtered_max) in cases {
        assert_eq!(
            count_visible_chars_and_cps(input, 100),
            (exp_max, exp_cps),
            "count_visible_chars_and_cps failed for {input:?}"
        );
        let (filtered_max, filtered_cps) =
            count_visible_chars_and_cps_with_options(input, 100, true, true);
        assert_eq!(
            filtered_max, exp_filtered_max,
            "count_visible_chars_and_cps_with_options max_line failed for {input:?}"
        );
        assert_eq!(
            filtered_cps,
            u32::try_from(exp_filtered_max).unwrap_or(u32::MAX) + u32::from(input == r"Hi {a\Nb"),
            "count_visible_chars_and_cps_with_options cps failed for {input:?}"
        );
    }
}
