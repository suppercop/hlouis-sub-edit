use app_core::EditorApp;
use ass_core::{AssTime, ScriptFile, parse_ass};
use document::{DiskStamp, DocumentController};
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::time::Instant;

struct ZeroClock;
impl playback::Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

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

#[test]
#[allow(clippy::too_many_lines)]
fn open_20k_per_step_timing_breakdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("timing_20k.ass");
    let raw = build_20k_ass_string();
    fs::write(&path, raw.as_bytes()).expect("write 20k fixture");

    let t0 = Instant::now();
    let mut file = fs::File::open(&path).expect("open");
    let meta = file.metadata().expect("meta");
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.read_to_end(&mut bytes).expect("read");
    let stamp = DiskStamp::from_metadata(&meta);
    let dt_read = t0.elapsed();

    let t1 = Instant::now();
    let text = String::from_utf8(bytes).expect("utf8");
    let dt_decode = t1.elapsed();

    let t2 = Instant::now();
    let script = parse_ass(&text).value;
    let dt_parse = t2.elapsed();

    let t3 = Instant::now();
    let mut doc = DocumentController::new(script);
    doc.associate_open_file(&path, stamp);
    let dt_doc = t3.elapsed();

    let autosave_dir = dir.path().join("autosave");
    let t4 = Instant::now();
    let lock = autosave::SessionLock::acquire_for_path(&autosave_dir, Some(&path), "timing_20k")
        .expect("lock");
    let dt_lock = t4.elapsed();
    drop(lock);

    let mut grid = ui_grid::SubtitleGridState::default();
    let t5 = Instant::now();
    let _ = grid.sync_from_script_first_screen(doc.script());
    let dt_grid_first = t5.elapsed();
    let t5b = Instant::now();
    grid.finish_deferred_line_class(doc.script());
    let dt_grid_deferred_lc = t5b.elapsed();

    let t6 = Instant::now();
    let folds = ass_core::extract_folds(doc.script());
    let dt_folds = t6.elapsed();
    std::hint::black_box(&folds);

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    let ctx = egui::Context::default();
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 720.0),
        )),
        ..Default::default()
    };
    let clock = ZeroClock;
    let mut warmup = ctx.run_ui(raw_input.clone(), |ui| {
        app.show(ui, &clock);
    });
    warmup.textures_delta.clear();

    let t_open = Instant::now();
    app.open_file(&path).expect("EditorApp::open_file 20k");
    let dt_open_file = t_open.elapsed();

    let t_paint = Instant::now();
    let mut out = ctx.run_ui(raw_input.clone(), |ui| {
        app.show(ui, &clock);
    });
    let dt_first_frame = t_paint.elapsed();
    out.textures_delta.clear();
    std::hint::black_box(out.shapes.len());

    let t_second = Instant::now();
    let mut out2 = ctx.run_ui(raw_input, |ui| {
        app.show(ui, &clock);
    });
    let dt_second_frame = t_second.elapsed();
    out2.textures_delta.clear();
    std::hint::black_box(out2.shapes.len());

    assert_eq!(app.shell.grid.model.row_count(), 20_000);

    eprintln!(
        "\n=== OPEN 20K TIMING BREAKDOWN ===\n\
         file_read          : {:8.3} ms\n\
         decode_utf8        : {:8.3} ms\n\
         parse_ass          : {:8.3} ms\n\
         document_new       : {:8.3} ms\n\
         session_lock       : {:8.3} ms\n\
         grid_first_screen  : {:8.3} ms\n\
         grid_deferred_lc   : {:8.3} ms\n\
         extract_folds      : {:8.3} ms\n\
         ---\n\
         EditorApp::open    : {:8.3} ms\n\
         first_egui_frame   : {:8.3} ms\n\
         open + first_frame : {:8.3} ms\n\
         second_egui_frame  : {:8.3} ms\n\
         =================================",
        dt_read.as_secs_f64() * 1000.0,
        dt_decode.as_secs_f64() * 1000.0,
        dt_parse.as_secs_f64() * 1000.0,
        dt_doc.as_secs_f64() * 1000.0,
        dt_lock.as_secs_f64() * 1000.0,
        dt_grid_first.as_secs_f64() * 1000.0,
        dt_grid_deferred_lc.as_secs_f64() * 1000.0,
        dt_folds.as_secs_f64() * 1000.0,
        dt_open_file.as_secs_f64() * 1000.0,
        dt_first_frame.as_secs_f64() * 1000.0,
        (dt_open_file + dt_first_frame).as_secs_f64() * 1000.0,
        dt_second_frame.as_secs_f64() * 1000.0,
    );
}
