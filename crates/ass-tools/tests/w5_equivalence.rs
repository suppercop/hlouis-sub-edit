//! W5 fast-path equivalence tests for `ass-tools` (`join_lines` `AsKaraoke` sorted vs unsorted,
//! `shift_times` uniform fast path vs general path, `select_lines` SWAR ASCII icase vs regex,
//! `find_and_replace` literal fast path vs tag-aware path).

use ass_core::{AssEvent, AssTime, EventEntry, EventKind, ScriptFile};
use ass_tools::{
    FindReplaceOptions, JoinMode, MatchMode, SearchField, SearchScope, SelectField,
    SelectLinesOptions, SelectionAction, ShiftAffect, ShiftAmount, ShiftDirection, ShiftOptions,
    ShiftTarget, SplitMode, find_and_replace, join_lines, select_lines, shift_times, split_line,
};
use std::collections::BTreeSet;
use std::fmt::Write as _;

fn make_script_from_events(events: Vec<AssEvent>) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .set_entries(events.into_iter().map(EventEntry::Event).collect());
    script
}

/// Independent reference implementation of `JoinMode::AsKaraoke` (always sorts by `(start, end, idx)`).
fn reference_join_as_karaoke(events: &[(usize, &AssEvent)]) -> (AssTime, AssTime, String) {
    let min_start = events
        .iter()
        .map(|(_, e)| e.start())
        .min()
        .expect("non-empty");
    let max_end = events
        .iter()
        .map(|(_, e)| e.end())
        .max()
        .expect("non-empty");
    let mut ordered: Vec<(usize, &AssEvent)> = events.to_vec();
    ordered.sort_by_key(|&(idx, ev)| (ev.start(), ev.end(), idx));

    let mut out = String::new();
    let mut prev_end = min_start;
    for (_, ev) in ordered {
        if ev.start() > prev_end {
            let gap = ev.start().as_cs().saturating_sub(prev_end.as_cs());
            if gap > 0 {
                let _ = write!(out, "{{\\k{gap}}}");
            }
            prev_end = ev.start();
        }
        let dur = ev.end().as_cs().saturating_sub(prev_end.as_cs());
        let _ = write!(out, "{{\\k{dur}}}");
        out.push_str(ev.text());
        if ev.end() > prev_end {
            prev_end = ev.end();
        }
    }
    (min_start, max_end, out)
}

#[test]
fn join_as_karaoke_sorted_fast_path_matches_reference_across_edge_cases() {
    let mut cmt = AssEvent::dialogue(AssTime::from_cs(250), AssTime::from_cs(320), "{\\i1}Cmt");
    cmt.set_kind(EventKind::Comment);

    let datasets: Vec<Vec<AssEvent>> = vec![
        // 1. Strictly sorted with gaps, overlaps, equal starts, negative duration, Unicode, CRLF, tags, comments.
        vec![
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Tiếng Việt"),
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(200), "ZeroDur"),
            AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(300),
                "{\\b1}Bold{\\b0}",
            ),
            cmt.clone(),
            AssEvent::dialogue(AssTime::from_cs(400), AssTime::from_cs(350), "Inverted"),
            AssEvent::dialogue(AssTime::from_cs(500), AssTime::from_cs(600), "CRLF\r\nText"),
        ],
        // 2. Unsorted (triggers slow sort path).
        vec![
            AssEvent::dialogue(AssTime::from_cs(500), AssTime::from_cs(600), "Last"),
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(250), "First"),
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(300), "Overlap"),
            AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(150),
                "TieEarlierEnd",
            ),
        ],
        // 3. Sorted tie on (start, end) preserves index order.
        vec![
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "A"),
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "B"),
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "C"),
        ],
    ];

    for events in datasets {
        let mut script = make_script_from_events(events);
        let all_idx: BTreeSet<usize> = (0..script.events().count()).collect();
        let ref_input: Vec<(usize, &AssEvent)> = script.events().enumerate().collect();
        let (exp_s, exp_e, exp_txt) = reference_join_as_karaoke(&ref_input);

        let cmd = join_lines(&script, &all_idx, &JoinMode::AsKaraoke).expect("join");
        cmd.apply(&mut script).expect("apply");
        assert_eq!(script.events().count(), 1);
        let ev = script.events().next().expect("ev");
        assert_eq!(ev.start(), exp_s);
        assert_eq!(ev.end(), exp_e);
        assert_eq!(ev.text(), exp_txt);
    }
}

#[test]
fn join_as_karaoke_200k_sorted_lines_succeeds_linearly() {
    let n = 200_000usize;
    let events: Vec<AssEvent> = (0..n)
        .map(|i| {
            #[allow(clippy::cast_possible_truncation)]
            let s = (i as u32) * 10;
            AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(s + 10), "a")
        })
        .collect();
    let mut script = make_script_from_events(events);
    let sel: BTreeSet<usize> = (0..n).collect();
    let cmd = join_lines(&script, &sel, &JoinMode::AsKaraoke).expect("join 200k");
    cmd.apply(&mut script).expect("apply 200k");
    assert_eq!(script.events().count(), 1);
    let ev = script.events().next().expect("ev");
    assert_eq!(ev.start(), AssTime::from_cs(0));
    assert_eq!(ev.end(), AssTime::from_cs(2_000_000));
    assert_eq!(ev.text().len(), n * 7); // "{\k10}a" = 7 bytes each
}

#[test]
fn split_by_karaoke_on_inverted_event_does_not_produce_inverted_piece() {
    let mut script = make_script_from_events(vec![AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(100),
        r"{\k20}Ka{\k30}ra",
    )]);
    let cmd = split_line(&script, 0, SplitMode::ByKaraoke).expect("split");
    cmd.apply(&mut script).expect("apply");
    for ev in script.events() {
        assert!(
            ev.start() <= ev.end(),
            "split_by_karaoke emitted inverted event: {:?}..{:?}",
            ev.start(),
            ev.end()
        );
    }
}

#[test]
fn shift_uniform_fast_path_matches_selected_all_path() {
    let events = vec![
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(50), "A"),
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "B"),
        AssEvent::dialogue(
            AssTime::from_cs(u32::MAX - 10),
            AssTime::from_cs(u32::MAX),
            "C",
        ),
    ];
    let script = make_script_from_events(events);
    let all_sel: BTreeSet<usize> = (0..3).collect();

    for dir in [ShiftDirection::Forward, ShiftDirection::Backward] {
        let fast = shift_times(
            &script,
            ShiftOptions {
                amount: ShiftAmount::TimeCs(75),
                direction: dir,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("fast");
        let slow = shift_times(
            &script,
            ShiftOptions {
                amount: ShiftAmount::TimeCs(75),
                direction: dir,
                target: ShiftTarget::Both,
                affect: ShiftAffect::Selected(&all_sel),
            },
        )
        .expect("slow");
        assert_eq!(fast, slow, "mismatch for {dir:?}");
    }
}

#[test]
fn select_and_find_replace_swar_ascii_icase_match_regex_across_chunk_boundaries() {
    let mut events = Vec::new();
    for pad in 0..=17 {
        let text = format!("{}AbCdEfGh{}", "x".repeat(pad), "y".repeat(17 - pad));
        events.push(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            text,
        ));
    }
    let script = make_script_from_events(events);
    let empty = BTreeSet::new();

    for needle in ["abcdefgh", "efgh", "xy", "z"] {
        let via_swar = select_lines(
            &script,
            &empty,
            SelectLinesOptions {
                pattern: needle,
                mode: MatchMode::Contains,
                field: SelectField::Text,
                case_sensitive: false,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("swar select");
        let via_regex = select_lines(
            &script,
            &empty,
            SelectLinesOptions {
                pattern: needle,
                mode: MatchMode::Regex,
                field: SelectField::Text,
                case_sensitive: false,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("regex select");
        assert_eq!(via_swar, via_regex, "select mismatch for {needle:?}");

        let (fr_swar, cnt_swar) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: needle,
                replacement: "Z",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("swar fr");
        let (fr_regex, cnt_regex) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: needle,
                replacement: "Z",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: true,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("regex fr");
        assert_eq!(cnt_swar, cnt_regex, "fr count mismatch for {needle:?}");
        assert_eq!(fr_swar, fr_regex, "fr cmd mismatch for {needle:?}");
    }
}

#[test]
fn w24_s3_split_by_karaoke_preserves_event_end_time_when_sum_is_shorter() {
    let mut script = make_script_from_events(vec![
        AssEvent::dialogue(
            AssTime::from_cs(400),
            AssTime::from_cs(650),
            r"{\k20}Xin {\k30}chào",
        ),
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            r"{\kf20}A{\ko30}B{\K10}C",
        ),
    ]);

    let cmd0 = split_line(&script, 0, SplitMode::ByKaraoke).expect("split 0");
    let mut s0 = script.clone();
    cmd0.apply(&mut s0).expect("apply 0");
    let evs0: Vec<(i64, i64, &str)> = s0
        .events()
        .take(2)
        .map(|e| {
            (
                i64::from(e.start().as_cs()),
                i64::from(e.end().as_cs()),
                e.text(),
            )
        })
        .collect();
    assert_eq!(
        evs0,
        vec![(400, 420, "Xin "), (420, 650, "chào")],
        "S3: final split syllable must preserve original event end time (650cs) instead of truncating to 450cs"
    );

    let cmd1 = split_line(&script, 1, SplitMode::ByKaraoke).expect("split 1");
    cmd1.apply(&mut script).expect("apply 1");
    let evs1: Vec<(i64, i64, &str)> = script
        .events()
        .skip(1)
        .map(|e| {
            (
                i64::from(e.start().as_cs()),
                i64::from(e.end().as_cs()),
                e.text(),
            )
        })
        .collect();
    assert_eq!(evs1, vec![(0, 20, "A"), (20, 50, "B"), (50, 200, "C")]);
}

#[test]
fn w24_n3_join_as_karaoke_does_not_duplicate_k_on_already_karaoke_lines() {
    let script = make_script_from_events(vec![
        AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{\k40}Xin {\k60}chào",
        ),
        AssEvent::dialogue(AssTime::from_cs(250), AssTime::from_cs(350), r"{\kf50}bạn"),
    ]);
    let sel: BTreeSet<usize> = [0, 1].into_iter().collect();
    let cmd = join_lines(&script, &sel, &JoinMode::AsKaraoke).expect("join");
    let mut joined = script.clone();
    cmd.apply(&mut joined).expect("apply");
    let ev = joined.events().next().expect("ev");
    assert_eq!(ev.start(), AssTime::from_cs(100));
    assert_eq!(ev.end(), AssTime::from_cs(350));
    assert_eq!(
        ev.text(),
        r"{\k40}Xin {\k60}chào{\k50}{\kf50}bạn",
        "N3: must preserve existing karaoke syllables and insert only gap \\k50 without prepending duplicate \\k100"
    );

    // Mixed karaoke + plain + \K + \ko + extradata prefix `{=1}`.
    let mixed = make_script_from_events(vec![
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{=1}{\K30}Alpha{\ko20}Beta",
        ),
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Plain"),
    ]);
    let cmd_m = join_lines(&mixed, &sel, &JoinMode::AsKaraoke).expect("join mixed");
    let mut joined_m = mixed.clone();
    cmd_m.apply(&mut joined_m).expect("apply mixed");
    assert_eq!(
        joined_m.events().next().expect("mixed ev").text(),
        r"{=1}{\K30}Alpha{\ko20}Beta{\k50}{\k100}Plain"
    );

    // Exact-duration karaoke line (60 + 40 == 100cs) followed by adjacent plain line inserts no extra gap.
    let exact_mixed = make_script_from_events(vec![
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{=1}{\K60}Alpha{\ko40}Beta",
        ),
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Plain"),
    ]);
    let exact_cmd = join_lines(&exact_mixed, &sel, &JoinMode::AsKaraoke).expect("join exact mixed");
    let mut exact_out = exact_mixed.clone();
    exact_cmd.apply(&mut exact_out).expect("apply exact mixed");
    assert_eq!(
        exact_out.events().next().expect("exact mixed ev").text(),
        r"{=1}{\K60}Alpha{\ko40}Beta{\k100}Plain"
    );
}

#[test]
fn w24_closeout_join_as_karaoke_preserves_short_tail_and_leading_prefix_text() {
    // BUG 1A: Event 0 (0..250cs = 2.50s) has only `\k50` (50cs < 250cs).
    // Event 1 (250..400cs = 1.50s) is plain "B" and must sing at 2.50s, NOT 0.50s!
    let s1 = make_script_from_events(vec![
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(250), r"{\k50}A"),
        AssEvent::dialogue(AssTime::from_cs(250), AssTime::from_cs(400), "B"),
    ]);
    let sel: BTreeSet<usize> = [0, 1].into_iter().collect();
    let cmd1 = join_lines(&s1, &sel, &JoinMode::AsKaraoke).expect("join 1a");
    let mut j1 = s1.clone();
    cmd1.apply(&mut j1).expect("apply 1a");
    assert_eq!(
        j1.events().next().expect("ev1").text(),
        r"{\k50}A{\k200}{\k150}B",
        "BUG 1A: missing 200cs hold before B causes B to sing 2.00s early"
    );

    // BUG 1B: Event 1 has untagged prefix text ("Intro ") before its first `\k` tag.
    // Joining must insert `{\k0}` before "Intro " so it is not glued onto "Hello",
    // and track Event 1's 50cs karaoke cursor when a 3rd line follows at 800cs.
    let s2 = make_script_from_events(vec![
        AssEvent::dialogue(
            AssTime::from_cs(500),
            AssTime::from_cs(600),
            r"{\k100}Hello",
        ),
        AssEvent::dialogue(
            AssTime::from_cs(600),
            AssTime::from_cs(800),
            r"Intro {\k50}Song",
        ),
        AssEvent::dialogue(AssTime::from_cs(800), AssTime::from_cs(900), "End"),
    ]);
    let sel3: BTreeSet<usize> = [0, 1, 2].into_iter().collect();
    let cmd2 = join_lines(&s2, &sel3, &JoinMode::AsKaraoke).expect("join 1b");
    let mut j2 = s2.clone();
    cmd2.apply(&mut j2).expect("apply 1b");
    assert_eq!(
        j2.events().next().expect("ev2").text(),
        r"{\k100}Hello{\k0}Intro {\k50}Song{\k150}{\k100}End",
        "BUG 1B: untagged leading text before \\k must not glue onto previous syllable or lose trailing gap"
    );

    // Non-karaoke leading override tags WITHOUT visible text (`{\an8}{\k100}Song`) must NOT get a spurious `{\k0}`.
    let s3 = make_script_from_events(vec![
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), r"{\k100}Hi"),
        AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{\an8}{\k100}There",
        ),
    ]);
    let cmd3 = join_lines(&s3, &sel, &JoinMode::AsKaraoke).expect("join 1c");
    let mut j3 = s3.clone();
    cmd3.apply(&mut j3).expect("apply 1c");
    assert_eq!(
        j3.events().next().expect("ev3").text(),
        r"{\k100}Hi{\an8}{\k100}There"
    );
}
