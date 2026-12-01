//! Criterion benchmark running every `ass-tools` operation over a 20,000-line script (target < 50 ms each).

use ass_core::{AssEvent, AssTime, EventEntry, ScriptFile};
use ass_tools::{
    AdjacentLinkConfig, FindReplaceOptions, JoinMode, KeyframeSnapConfig, MatchMode,
    ResampleOptions, SearchField, SearchScope, SelectField, SelectLinesOptions, SelectionAction,
    ShiftAffect, ShiftAmount, ShiftDirection, ShiftOptions, ShiftTarget, SplitMode, TppOptions,
    find_and_replace, join_lines, parse_karaoke_syllables, rebuild_karaoke_line,
    resample_resolution, select_lines, shift_times, split_line, timing_post_process,
};
use criterion::{Criterion, criterion_group, criterion_main};
use std::collections::BTreeSet;
use std::hint::black_box;

fn generate_20k_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let entries: Vec<EventEntry> = (0..20_000u32)
        .map(|i| {
            let start = AssTime::from_cs(i * 150);
            let end = start.saturating_add_cs(135);
            let text = if i % 4 == 0 {
                format!(r"{{\an8\k30}}Hello\NWorld line #{i}")
            } else {
                format!("Dialogue line #{i} with sample text")
            };
            EventEntry::Event(AssEvent::dialogue(start, end, text))
        })
        .collect();
    script.ensure_events_section_mut().set_entries(entries);
    script
}

#[allow(clippy::too_many_lines)]
fn bench_ass_tools(c: &mut Criterion) {
    let script = generate_20k_script();
    let keyframes: Vec<u32> = (0..1_000u32).map(|k| k * 3_000).collect();
    let frame_times: Vec<u32> = (0..80_000u32).map(|f| f * 4).collect();
    let empty_sel = BTreeSet::new();

    c.bench_function("shift_times_20k", |b| {
        b.iter(|| {
            let cmd = shift_times(
                black_box(&script),
                ShiftOptions {
                    amount: ShiftAmount::TimeCs(25),
                    direction: ShiftDirection::Forward,
                    target: ShiftTarget::Both,
                    affect: ShiftAffect::All,
                },
            );
            black_box(cmd).expect("shift")
        });
    });

    c.bench_function("shift_times_frames_20k", |b| {
        b.iter(|| {
            let cmd = shift_times(
                black_box(&script),
                ShiftOptions {
                    amount: ShiftAmount::Frames {
                        frames: 5,
                        frame_times_cs: &frame_times,
                    },
                    direction: ShiftDirection::Forward,
                    target: ShiftTarget::Both,
                    affect: ShiftAffect::All,
                },
            );
            black_box(cmd).expect("shift frames")
        });
    });

    c.bench_function("find_replace_skip_tags_20k", |b| {
        b.iter(|| {
            let res = find_and_replace(
                black_box(&script),
                FindReplaceOptions {
                    query: "sample",
                    replacement: "edited",
                    field: SearchField::Text,
                    case_sensitive: true,
                    use_regex: false,
                    skip_tags: true,
                    scope: SearchScope::All,
                },
            );
            black_box(res).expect("replace")
        });
    });

    c.bench_function("find_replace_icase_20k", |b| {
        b.iter(|| {
            let res = find_and_replace(
                black_box(&script),
                FindReplaceOptions {
                    query: "SAMPLE",
                    replacement: "edited",
                    field: SearchField::Text,
                    case_sensitive: false,
                    use_regex: false,
                    skip_tags: true,
                    scope: SearchScope::All,
                },
            );
            black_box(res).expect("replace icase")
        });
    });

    c.bench_function("find_replace_regex_20k", |b| {
        b.iter(|| {
            let res = find_and_replace(
                black_box(&script),
                FindReplaceOptions {
                    query: r"line #(\d+)",
                    replacement: "row #$1",
                    field: SearchField::Text,
                    case_sensitive: true,
                    use_regex: true,
                    skip_tags: true,
                    scope: SearchScope::All,
                },
            );
            black_box(res).expect("replace regex")
        });
    });

    c.bench_function("select_lines_20k", |b| {
        b.iter(|| {
            let res = select_lines(
                black_box(&script),
                &empty_sel,
                SelectLinesOptions {
                    pattern: "World",
                    mode: MatchMode::Contains,
                    field: SelectField::Text,
                    case_sensitive: false,
                    match_dialogue: true,
                    match_comments: true,
                    invert: false,
                    action: SelectionAction::Set,
                },
            );
            black_box(res).expect("select")
        });
    });

    c.bench_function("select_lines_regex_20k", |b| {
        b.iter(|| {
            let res = select_lines(
                black_box(&script),
                &empty_sel,
                SelectLinesOptions {
                    pattern: r"line #\d+00\b",
                    mode: MatchMode::Regex,
                    field: SelectField::Text,
                    case_sensitive: true,
                    match_dialogue: true,
                    match_comments: true,
                    invert: false,
                    action: SelectionAction::Set,
                },
            );
            black_box(res).expect("select regex")
        });
    });

    let join_sel: BTreeSet<usize> = (100..200).collect();
    c.bench_function("join_100_lines_in_20k", |b| {
        b.iter(|| {
            let res = join_lines(
                black_box(&script),
                &join_sel,
                &JoinMode::Concatenate {
                    separator: r"\N".to_owned(),
                },
            );
            black_box(res).expect("join")
        });
    });

    c.bench_function("join_as_karaoke_100_lines_in_20k", |b| {
        b.iter(|| {
            let res = join_lines(black_box(&script), &join_sel, &JoinMode::AsKaraoke);
            black_box(res).expect("join karaoke")
        });
    });

    c.bench_function("split_by_newline_in_20k", |b| {
        b.iter(|| {
            let res = split_line(black_box(&script), 19_996, SplitMode::ByHardNewline);
            black_box(res).expect("split")
        });
    });

    let mut kara_script = ScriptFile::new_default();
    kara_script
        .ensure_events_section_mut()
        .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(3000),
            r"{\k30}Ka{\kf40}ra{\ko50}o{\k60}ke",
        ))]);
    c.bench_function("split_by_karaoke_in_20k", |b| {
        b.iter(|| {
            let res = split_line(black_box(&kara_script), 0, SplitMode::ByKaraoke);
            black_box(res).expect("split karaoke")
        });
    });

    c.bench_function("tpp_full_pipeline_20k", |b| {
        b.iter(|| {
            let cmd = timing_post_process(
                black_box(&script),
                TppOptions {
                    lead_in_ms: Some(50),
                    lead_out_ms: Some(100),
                    adjacent: Some(AdjacentLinkConfig {
                        threshold_ms: 250,
                        bias: 0.5,
                        prevent_overlap: true,
                    }),
                    keyframes: Some(KeyframeSnapConfig {
                        keyframes_cs: &keyframes,
                        start_before_ms: 100,
                        start_after_ms: 100,
                        end_before_ms: 100,
                        end_after_ms: 100,
                    }),
                    skip_comments: true,
                    styles_filter: None,
                },
            );
            black_box(cmd)
        });
    });
}

fn bench_resample_and_karaoke(c: &mut Criterion) {
    let mut resample_script = ScriptFile::new_default();
    resample_script.ensure_events_section_mut().set_entries(
        (0..20_000u32)
            .map(|i| {
                let start = AssTime::from_cs(i * 150);
                let end = start.saturating_add_cs(140);
                let text = if i % 5 == 0 {
                    r"{\p1\pbo4}m 0 0 l 120 0 120 40 0 40{\p0}".to_owned()
                } else {
                    format!(r"{{\pos(640,360)\fs40\bord2}}Line #{i}")
                };
                EventEntry::Event(AssEvent::dialogue(start, end, text))
            })
            .collect(),
    );

    c.bench_function("resample_resolution_20k_tags_drawings", |b| {
        let opts = ResampleOptions::new(1920, 1080);
        b.iter(|| {
            let cmd = resample_resolution(black_box(&resample_script), black_box(&opts));
            black_box(cmd).expect("resample")
        });
    });

    let mut ycbcr_script = ScriptFile::new_default();
    ycbcr_script.ensure_events_section_mut().set_entries(
        (0..20_000u32)
            .map(|i| {
                let start = AssTime::from_cs(i * 150);
                let end = start.saturating_add_cs(140);
                let text = if i % 5 == 0 {
                    r"{\p1\pbo4}m 0 0 l 120 0 120 40 0 40{\p0}".to_owned()
                } else {
                    format!(r"{{\pos(640,360)\fs40\bord2\c&H00FF00&}}Line #{i}")
                };
                EventEntry::Event(AssEvent::dialogue(start, end, text))
            })
            .collect(),
    );
    c.bench_function("resample_resolution_ycbcr_20k", |b| {
        let mut opts = ResampleOptions::new(1920, 1080);
        opts.ycbcr_matrix = Some("TV.709".to_owned());
        b.iter(|| {
            let cmd = resample_resolution(black_box(&ycbcr_script), black_box(&opts));
            black_box(cmd).expect("resample ycbcr")
        });
    });

    let karaoke_lines: Vec<String> = (0..20_000u32)
        .map(|i| format!(r"{{\k25}}Ka{{\kf35}}ra{{\K20}}o{{\ko30}}ke #{i}"))
        .collect();
    c.bench_function("karaoke_parse_rebuild_20k", |b| {
        b.iter(|| {
            let mut total_len = 0usize;
            for line in &karaoke_lines {
                let syls = parse_karaoke_syllables(black_box(line));
                total_len += rebuild_karaoke_line(&syls).len();
            }
            black_box(total_len)
        });
    });
}

fn bench_split_by_karaoke_real_20k(c: &mut Criterion) {
    let mut kara_20k = ScriptFile::new_default();
    let entries: Vec<EventEntry> = (0..20_000u32)
        .map(|i| {
            let start = AssTime::from_cs(i * 150);
            let end = start.saturating_add_cs(180);
            EventEntry::Event(AssEvent::dialogue(
                start,
                end,
                r"{\k30}Ka{\kf40}ra{\ko50}o{\k60}ke",
            ))
        })
        .collect();
    kara_20k.ensure_events_section_mut().set_entries(entries);
    c.bench_function("split_by_karaoke_real_20k", |b| {
        b.iter(|| {
            let res = split_line(black_box(&kara_20k), 19_996, SplitMode::ByKaraoke);
            black_box(res).expect("split karaoke 20k")
        });
    });
}

criterion_group!(
    benches,
    bench_ass_tools,
    bench_resample_and_karaoke,
    bench_split_by_karaoke_real_20k
);
criterion_main!(benches);
