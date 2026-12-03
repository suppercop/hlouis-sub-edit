use app_core::EditorApp;
use ass_core::{AssTime, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use std::fmt::Write as _;
use std::hint::black_box;

fn build_20k_ass_string() -> String {
    let mut out = String::with_capacity(2_500_000);
    out.push_str("\u{FEFF}[Script Info]\r\nTitle: Bench 20k\r\nScriptType: v4.00+\r\nPlayResX: 1920\r\nPlayResY: 1080\r\n\r\n");
    out.push_str("[V4+ Styles]\r\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\r\n");
    out.push_str("Style: Default,Segoe UI,54,&H00FFFFFF,&H0000FFFF,&H00181820,&H90000000,-1,0,0,0,100,100,0,0,1,3,1.5,2,40,40,36,1\r\n\r\n");
    out.push_str("[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n");

    let templates = [
        r"{\an8\fs44\c&H00FFFF&}Xin chào Tiếng Việt\N{\k30}Ka{\kf45}raoke — 日本語テスト",
        r"{\pos(960,980)\fad(150,150)}日本語の字幕テスト：漢字・ひらがな・カタカナ",
        r"{\an5\frz-12\t(0,400,\fscx115\fscy115)}Styled sign\hwith\hnon-breaking spaces",
        "Plain dialogue line with punctuation and normal text.",
    ];

    for i in 0..20_000u32 {
        let start = if i == 0 {
            AssTime::ZERO
        } else {
            AssTime::from_cs(i * 150)
        };
        let end = if i == 0 {
            AssTime::from_cs(1_000)
        } else {
            start.saturating_add_cs(140)
        };
        let text = templates[(i as usize) % templates.len()];
        let _ = writeln!(
            out,
            "Dialogue: 0,{start},{end},Default,Speaker,0,0,0,,{text} [#{i}]\r"
        );
    }
    out
}

fn bench_open_save_20k(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("tempdir");
    let in_path = dir.path().join("bench_20k.ass");
    let out_path = dir.path().join("bench_20k_save.ass");
    let raw = build_20k_ass_string();
    std::fs::write(&in_path, raw.as_bytes()).expect("write 20k fixture");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());

    c.bench_function("app_core_open_20k_ass", |b| {
        b.iter(|| {
            app.open_file(black_box(&in_path)).expect("open_file 20k");
            black_box(app.shell.grid.model.row_count());
        });
    });

    app.open_file(&in_path).expect("open_file 20k for save");
    c.bench_function("app_core_save_20k_ass", |b| {
        b.iter(|| {
            app.save_as(black_box(&out_path)).expect("save_as 20k");
            black_box(app.shell.doc.revision());
        });
    });

    // New W6 end-to-end benches (appended after existing benches with fresh state).
    let mut shift_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    shift_app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    shift_app
        .open_file(&in_path)
        .expect("open_file 20k for shift");
    c.bench_function("app_core_shift_times_20k_with_undo", |b| {
        b.iter(|| {
            shift_app
                .apply_shift_times(black_box(150), true, true)
                .expect("shift_times 20k");
            black_box(shift_app.shell.doc.undo_len());
            let _ = shift_app.shell.doc.undo();
        });
    });

    let mut replace_raw = String::with_capacity(2_500_000);
    replace_raw.push_str("\u{FEFF}[Script Info]\r\nTitle: Bench Replace 20k\r\nScriptType: v4.00+\r\nPlayResX: 1920\r\nPlayResY: 1080\r\n\r\n");
    replace_raw.push_str("[V4+ Styles]\r\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\r\n");
    replace_raw.push_str("Style: Default,Segoe UI,54,&H00FFFFFF,&H0000FFFF,&H00181820,&H90000000,-1,0,0,0,100,100,0,0,1,3,1.5,2,40,40,36,1\r\n\r\n");
    replace_raw.push_str("[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n");
    for i in 0..20_000u32 {
        let start = AssTime::from_cs(i * 150);
        let end = start.saturating_add_cs(140);
        let _ = writeln!(
            replace_raw,
            "Dialogue: 0,{start},{end},Default,Speaker,0,0,0,,Line {i} W4BenchNeedle text\r"
        );
    }
    let replace_path = dir.path().join("bench_replace_20k.ass");
    std::fs::write(&replace_path, replace_raw.as_bytes()).expect("write replace fixture");
    let mut replace_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    replace_app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    replace_app
        .open_file(&replace_path)
        .expect("open_file 20k for replace");
    c.bench_function("app_core_replace_all_20k_with_undo", |b| {
        b.iter(|| {
            let opts = ass_tools::FindReplaceOptions {
                skip_tags: false,
                query: "W4BenchNeedle",
                replacement: "W4BenchMatchX",
                field: ass_tools::SearchField::Text,
                scope: ass_tools::SearchScope::All,
                case_sensitive: true,
                use_regex: false,
            };
            let n = replace_app
                .apply_find_replace(black_box(opts))
                .expect("replace_all 20k");
            black_box(n);
            let _ = replace_app.shell.doc.undo();
        });
    });
}

criterion_group!(benches, bench_open_save_20k);
criterion_main!(benches);
