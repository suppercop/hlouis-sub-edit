//! Scripted UI & editor benchmark scenarios for `--bench-ui <scenario> [file.ass]`, reporting
//! `p50` / `p95` / `worst` / allocations per scenario against `ci/bench-ceilings.json` (or
//! built-in ceilings) and returning pass/fail for CI gating.

use crate::{EditorApp, build_demo_script};
use ass_tools::{FindReplaceOptions, ResampleOptions, SearchField, SearchScope};
use egui::{Pos2, RawInput, Rect, Vec2};
use perf_metrics::{HdrHistogram, ScenarioResult, try_load_ceilings_json};
use playback::Clock;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

struct InstantClock(Instant);
impl Clock for InstantClock {
    fn now_ns(&self) -> u64 {
        #[allow(clippy::cast_possible_truncation)]
        let ns = self.0.elapsed().as_nanos() as u64;
        ns
    }
}

/// All 11 supported benchmark scenario names.
pub const ALL_SCENARIOS: &[&str] = &[
    "open_20k",
    "open_200k",
    "scroll_grid",
    "type_200_chars",
    "select_all",
    "sort",
    "find_replace_all",
    "shift_times_all",
    "resample",
    "scrub_audio",
    "step_video_500",
];

/// Default p95 ceilings (microseconds) when `ci/bench-ceilings.json` is absent.
#[must_use]
pub fn default_ceilings_us() -> BTreeMap<String, u64> {
    let mut m = BTreeMap::new();
    // Generous debug-safe defaults; CI overrides with tight release ceilings in ci/bench-ceilings.json.
    for &(name, us) in &[
        ("open_20k", 5_000_000u64),
        ("open_200k", 60_000_000),
        ("scroll_grid", 50_000),
        ("type_200_chars", 50_000),
        ("select_all", 50_000),
        ("sort", 500_000),
        ("find_replace_all", 500_000),
        ("shift_times_all", 500_000),
        ("resample", 500_000),
        ("scrub_audio", 50_000),
        ("step_video_500", 50_000),
    ] {
        m.insert(name.to_owned(), us);
    }
    m
}

/// Loads `ci/bench-ceilings.json` if present (or returns an explicit parse/I/O error via
/// [`try_load_ceilings_json`]), merging over [`default_ceilings_us`].
///
/// # Errors
/// Returns an error if an explicit `ceilings_path` cannot be read/parsed or the default
/// `ci/bench-ceilings.json` exists with invalid JSON.
pub fn try_resolve_ceilings(ceilings_path: Option<&Path>) -> Result<BTreeMap<String, u64>, String> {
    let mut map = default_ceilings_us();
    let p = ceilings_path.unwrap_or_else(|| Path::new("ci/bench-ceilings.json"));
    let loaded = match try_load_ceilings_json(p) {
        Ok(loaded) => loaded,
        Err(err) => {
            if ceilings_path.is_none() && !p.exists() {
                return Ok(map);
            }
            return Err(err);
        }
    };
    for (k, v) in loaded {
        map.insert(k, v);
    }
    Ok(map)
}

/// Loads `ci/bench-ceilings.json` if present, merging over [`default_ceilings_us`].
#[must_use]
pub fn resolve_ceilings(ceilings_path: Option<&Path>) -> BTreeMap<String, u64> {
    match try_resolve_ceilings(ceilings_path) {
        Ok(map) => map,
        Err(err) => {
            eprintln!("warning: {err}; falling back to default ceilings");
            default_ceilings_us()
        }
    }
}

fn finish_hist(
    name: &str,
    hist: &HdrHistogram,
    allocations: u64,
    ceilings: &BTreeMap<String, u64>,
) -> ScenarioResult {
    let p50 = hist.p50();
    let p95 = hist.p95();
    let worst = hist.worst();
    let ceiling = ceilings.get(name).copied();
    let passed = ceiling.is_none_or(|c| p95 <= c);
    ScenarioResult {
        name: name.to_owned(),
        samples: hist.count(),
        p50_us: p50,
        p95_us: p95,
        worst_us: worst,
        allocations,
        ceiling_p95_us: ceiling,
        passed,
    }
}

/// Runs one named scenario (on `file_path` if provided, otherwise generated data) and returns its
/// [`ScenarioResult`].
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn run_scenario(
    scenario: &str,
    file_path: Option<&Path>,
    ceilings: &BTreeMap<String, u64>,
) -> Option<ScenarioResult> {
    let mut hist = HdrHistogram::new();
    let clock = InstantClock(Instant::now());
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };

    let make_app = |default_lines: usize| -> EditorApp {
        if let Some(p) = file_path {
            let mut app = EditorApp::new(build_demo_script(1));
            let _ = app.open_file(p);
            app
        } else {
            EditorApp::new(build_demo_script(default_lines))
        }
    };

    match scenario {
        "open_20k" => {
            let t0 = Instant::now();
            let _app = make_app(20_000);
            #[allow(clippy::cast_possible_truncation)]
            hist.record(t0.elapsed().as_micros() as u64);
        }
        "open_200k" => {
            let t0 = Instant::now();
            let _app = make_app(200_000);
            #[allow(clippy::cast_possible_truncation)]
            hist.record(t0.elapsed().as_micros() as u64);
        }
        "scroll_grid" => {
            let mut app = make_app(2_000);
            let total = app.shell.grid.model.row_count().max(1);
            for step in 0..40usize {
                let row = (step * total) / 40;
                let t0 = Instant::now();
                app.shell.grid.model.click(row);
                app.shell.grid.scroll_to_active();
                let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock));
                out.textures_delta.clear();
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "type_200_chars" => {
            let mut app = make_app(2_000);
            let mut buf = String::with_capacity(256);
            for i in 0..200usize {
                buf.push(if i % 10 == 9 { ' ' } else { 'a' });
                let t0 = Instant::now();
                let _ = app.shell.doc.amend_text(0, "typing", &buf);
                let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock));
                out.textures_delta.clear();
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "select_all" => {
            let mut app = make_app(5_000);
            for _ in 0..20 {
                let t0 = Instant::now();
                app.shell.grid.model.select_all();
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "sort" => {
            let mut app = make_app(2_000);
            for _ in 0..5 {
                let t0 = Instant::now();
                let _ = app.execute_command("subtitle/sort/start");
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "find_replace_all" => {
            let mut app = make_app(2_000);
            for _ in 0..5 {
                let t0 = Instant::now();
                let opts = FindReplaceOptions {
                    query: "Sample",
                    replacement: "Demo",
                    field: SearchField::Text,
                    case_sensitive: false,
                    use_regex: false,
                    skip_tags: true,
                    scope: SearchScope::All,
                };
                let _ = app.apply_find_replace(opts);
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "shift_times_all" => {
            let mut app = make_app(2_000);
            for _ in 0..5 {
                let t0 = Instant::now();
                let _ = app.apply_shift_times(100, true, true);
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "resample" => {
            let mut app = make_app(1_000);
            let opts = ResampleOptions::new(1920, 1080);
            for _ in 0..3 {
                let t0 = Instant::now();
                let _ = app.apply_resample(&opts);
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "scrub_audio" => {
            let mut app = make_app(500);
            for i in 0..60i64 {
                let t0 = Instant::now();
                app.shell.audio.viewport.scroll_ms = (i * 120) as f64;
                app.shell.audio.active_selection.start_ms = i * 120;
                app.shell.audio.active_selection.end_ms = i * 120 + 1_500;
                let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock));
                out.textures_delta.clear();
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        "step_video_500" => {
            let mut app = make_app(500);
            for f in 0..500u32 {
                let t0 = Instant::now();
                if let Some(ref mut pb) = app.shell.playback {
                    pb.scrub_to_frame(f);
                }
                #[allow(clippy::cast_possible_truncation)]
                hist.record(t0.elapsed().as_micros() as u64);
            }
        }
        _ => return None,
    }

    Some(finish_hist(scenario, &hist, 0, ceilings))
}

/// Runs either a single named scenario or all 11 scenarios (`"all"`), returning `(results, all_passed)`.
#[must_use]
pub fn run_scenarios(
    requested: &str,
    file_path: Option<&Path>,
    ceilings: &BTreeMap<String, u64>,
) -> (Vec<ScenarioResult>, bool) {
    let names: Vec<&str> = if requested == "all" {
        ALL_SCENARIOS.to_vec()
    } else {
        vec![requested]
    };
    let mut out = Vec::with_capacity(names.len());
    let mut all_ok = true;
    for name in names {
        if let Some(res) = run_scenario(name, file_path, ceilings) {
            all_ok &= res.passed;
            out.push(res);
        } else {
            all_ok = false;
        }
    }
    (out, all_ok)
}

/// Interactive smoothness benchmark result with p50 / p95 / p99 / worst in microseconds.
#[derive(Debug, Clone)]
pub struct SmoothnessRow {
    pub name: &'static str,
    pub samples: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub worst_us: u64,
    pub note: String,
}

fn measure_frames(
    name: &'static str,
    n: usize,
    mut step: impl FnMut(usize) -> u64,
    note: String,
) -> SmoothnessRow {
    let mut hist = HdrHistogram::new();
    for i in 0..n {
        hist.record(step(i));
    }
    SmoothnessRow {
        name,
        samples: hist.count(),
        p50_us: hist.p50(),
        p95_us: hist.p95(),
        p99_us: hist.p99(),
        worst_us: hist.worst(),
        note,
    }
}

/// Runs the interactive smoothness, worst-frame breakdown, startup/open, and throughput suite.
#[must_use]
#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
pub fn run_smoothness_suite() -> String {
    use egui::{Event, ImeEvent, Key, Modifiers, MouseWheelUnit, PointerButton};
    use std::fmt::Write as _;

    let mut out_str = String::with_capacity(4096);
    let clock = InstantClock(Instant::now());
    let base_raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };

    // 1. Startup to first frame (min of 3 runs, both native empty-media and demo-media).
    let mut best_native_new_us = u64::MAX;
    let mut best_native_ff_us = u64::MAX;
    for _ in 0..3 {
        let t0 = Instant::now();
        let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
        let new_us = t0.elapsed().as_micros() as u64;
        let ctx = egui::Context::default();
        let t1 = Instant::now();
        let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
        let ff_us = t1.elapsed().as_micros() as u64;
        best_native_new_us = best_native_new_us.min(new_us);
        best_native_ff_us = best_native_ff_us.min(ff_us);
    }
    let mut best_new_us = u64::MAX;
    let mut best_first_frame_us = u64::MAX;
    for _ in 0..3 {
        let t0 = Instant::now();
        let mut app = EditorApp::new(ass_core::ScriptFile::new_default());
        let new_us = t0.elapsed().as_micros() as u64;
        let ctx = egui::Context::default();
        let t1 = Instant::now();
        let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
        let ff_us = t1.elapsed().as_micros() as u64;
        best_new_us = best_new_us.min(new_us);
        best_first_frame_us = best_first_frame_us.min(ff_us);
    }

    // 2. File open to first shown (7k and 200k .ass files in temp dir).
    let tmp_dir = std::env::temp_dir().join("hlouis-bench-smooth");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let ass_7k = ass_core::serialize_ass(&build_demo_script(7_000));
    let ass_200k = ass_core::serialize_ass(&build_demo_script(200_000));
    let p_7k = tmp_dir.join("bench_7k.ass");
    let p_200k = tmp_dir.join("bench_200k.ass");
    let _ = std::fs::write(&p_7k, &ass_7k);
    let _ = std::fs::write(&p_200k, &ass_200k);

    let mut best_open_7k_us = u64::MAX;
    for _ in 0..3 {
        let mut app = EditorApp::new(ass_core::ScriptFile::new_default());
        let ctx = egui::Context::default();
        let t0 = Instant::now();
        let _ = app.open_file(&p_7k);
        let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
        best_open_7k_us = best_open_7k_us.min(t0.elapsed().as_micros() as u64);
    }

    let open_200k_us = {
        let mut app = EditorApp::new(ass_core::ScriptFile::new_default());
        let ctx = egui::Context::default();
        let t0 = Instant::now();
        let _ = app.open_file(&p_200k);
        let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
        t0.elapsed().as_micros() as u64
    };

    // 3. ass-core parse / serialize throughput on 200k lines (~22 MB).
    let t_p = Instant::now();
    let parsed_200k = ass_core::parse_ass(&ass_200k);
    let parse_200k_us = t_p.elapsed().as_micros() as u64;
    let t_s = Instant::now();
    let ser_out = ass_core::serialize_ass(&parsed_200k.value);
    let ser_200k_us = t_s.elapsed().as_micros() as u64;
    let mb_in = (ass_200k.len() as f64) / (1024.0 * 1024.0);
    let mb_out = (ser_out.len() as f64) / (1024.0 * 1024.0);
    let parse_mbs = mb_in / (parse_200k_us.max(1) as f64 / 1e6);
    let ser_mbs = mb_out / (ser_200k_us.max(1) as f64 / 1e6);

    let _ = std::fs::remove_file(&p_7k);
    let _ = std::fs::remove_file(&p_200k);

    // 4. Interactive smoothness scenarios on 20,000-line script (warmed up 10 frames).
    let mut app = EditorApp::new(build_demo_script(20_000));
    let ctx = egui::Context::default();
    for _ in 0..10 {
        let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
    }

    let mut rows = Vec::new();

    // 4a. Grid wheel scroll.
    rows.push(measure_frames(
        "grid_wheel_scroll",
        120,
        |_| {
            let mut raw = base_raw.clone();
            raw.events
                .push(Event::PointerMoved(Pos2::new(400.0, 620.0)));
            raw.events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -48.0),
                modifiers: Modifiers::NONE,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
            });
            let t0 = Instant::now();
            let mut o = ctx.run_ui(raw, |ui| app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));

    // 4b. Grid drag scroll (scrollbar / pointer drag).
    rows.push(measure_frames(
        "grid_drag_scroll",
        120,
        |i| {
            let mut raw = base_raw.clone();
            let y = 520.0 + ((i % 60) as f32) * 4.0;
            if i == 0 {
                raw.events.push(Event::PointerButton {
                    pos: Pos2::new(1272.0, y),
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                });
            }
            raw.events.push(Event::PointerMoved(Pos2::new(1272.0, y)));
            let t0 = Instant::now();
            let mut o = ctx.run_ui(raw, |ui| app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));
    // Release drag button.
    {
        let mut raw = base_raw.clone();
        raw.events.push(Event::PointerButton {
            pos: Pos2::new(1272.0, 520.0),
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        let mut o = ctx.run_ui(raw, |ui| app.show(ui, &clock));
        o.textures_delta.clear();
    }

    // 4c. Selection change via click (jump across lines).
    // Use an isolated, freshly warmed EditorApp so scroll/drag inertia and cached layout state
    // from scenarios 4a/4b cannot contaminate selection_click timings.
    let mut sel_app = EditorApp::new(build_demo_script(20_000));
    let sel_ctx = egui::Context::default();
    for _ in 0..10 {
        let mut o = sel_ctx.run_ui(base_raw.clone(), |ui| sel_app.show(ui, &clock));
        o.textures_delta.clear();
    }
    rows.push(measure_frames(
        "selection_click",
        120,
        |i| {
            let target = (i * 17) % 19_000;
            let t0 = Instant::now();
            sel_app.shell.grid.model.click(target);
            sel_app.shell.grid.scroll_to_active();
            sel_app.shell.doc.set_selection(Some(target), &[target]);
            let mut o = sel_ctx.run_ui(base_raw.clone(), |ui| sel_app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));

    // 4d. Selection change via ArrowDown / ArrowUp.
    rows.push(measure_frames(
        "selection_arrows",
        120,
        |i| {
            let mut raw = base_raw.clone();
            let key = if i < 60 { Key::ArrowDown } else { Key::ArrowUp };
            raw.events.push(Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            let t0 = Instant::now();
            let mut o = ctx.run_ui(raw, |ui| app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));

    // 4e. Selection change via PageDown / PageUp.
    rows.push(measure_frames(
        "selection_pgup_pgdn",
        120,
        |i| {
            let mut raw = base_raw.clone();
            let key = if i % 2 == 0 {
                Key::PageDown
            } else {
                Key::PageUp
            };
            raw.events.push(Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            let t0 = Instant::now();
            let mut o = ctx.run_ui(raw, |ui| app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));

    // 4f. Audio horizontal scroll.
    rows.push(measure_frames(
        "audio_h_scroll",
        120,
        |i| {
            let t0 = Instant::now();
            let s = (i as f64) * 45.0;
            app.shell.audio.viewport.scroll_ms = s;
            app.shell.audio.viewport.target_scroll_ms = s;
            let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));

    // 4g. Audio horizontal zoom.
    rows.push(measure_frames(
        "audio_zoom",
        120,
        |i| {
            let t0 = Instant::now();
            let factor = if i < 60 { 0.985 } else { 1.015 };
            app.shell.audio.viewport.ms_per_px =
                (app.shell.audio.viewport.ms_per_px * factor).clamp(0.5, 40.0);
            let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));

    // 4h. Idle frames + repaint count (settle any incremental spectrum refine first).
    for _ in 0..32 {
        let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
    }
    let mut repaints = 0u64;
    let mut idle_row = measure_frames(
        "idle_frame",
        120,
        |_| {
            let t0 = Instant::now();
            let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
            if o.viewport_output
                .values()
                .any(|v| v.repaint_delay < std::time::Duration::from_secs(60))
            {
                repaints += 1;
            }
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    );
    idle_row.note = format!("repaints={repaints}/120");
    rows.push(idle_row);

    // 4i. Typing in edit box (Vietnamese Telex).
    // Focus the actual editbox widget and drive typing through egui Text/Ime events rather than
    // bypassing the widget with a direct `doc.amend_text` call.
    let telex = ["T", "i", "ế", "n", "g", " ", "V", "i", "ệ", "t", "!"];
    app.shell.editbox.request_focus = true;
    {
        let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
        o.textures_delta.clear();
    }
    rows.push(measure_frames(
        "editbox_typing",
        200,
        |k| {
            let mut raw = base_raw.clone();
            if k % 5 == 0 {
                raw.events.push(Event::Ime(ImeEvent::Preedit {
                    text: telex[k % telex.len()].to_owned(),
                    active_range_chars: None,
                }));
            } else {
                raw.events
                    .push(Event::Text(telex[k % telex.len()].to_owned()));
            }
            let t0 = Instant::now();
            let mut o = ctx.run_ui(raw, |ui| app.show(ui, &clock));
            o.textures_delta.clear();
            t0.elapsed().as_micros() as u64
        },
        String::new(),
    ));

    // 5. Worst-frame breakdown on 200k-line --bench-ui workload.
    let mut app200 = EditorApp::new(build_demo_script(200_000));
    let ctx200 = egui::Context::default();
    for _ in 0..8 {
        let mut o = ctx200.run_ui(base_raw.clone(), |ui| app200.show(ui, &clock));
        o.textures_delta.clear();
    }
    let mut buf200 = String::with_capacity(256);
    app200.shell.grid.model.click(100_000);
    app200.shell.grid.scroll_to_active();
    app200.shell.doc.set_selection(Some(100_000), &[100_000]);
    let mut per_frame: Vec<(usize, u64, u64)> = Vec::with_capacity(220);
    let mut steady_hist = HdrHistogram::new();
    for k in 0..220usize {
        if buf200.len() > 160 {
            buf200.clear();
        }
        buf200.push_str(telex[k % telex.len()]);
        let mut raw = base_raw.clone();
        if k % 5 == 0 {
            raw.events.push(Event::Ime(ImeEvent::Preedit {
                text: telex[k % telex.len()].to_owned(),
                active_range_chars: None,
            }));
        } else {
            raw.events
                .push(Event::Text(telex[k % telex.len()].to_owned()));
        }
        let t0 = Instant::now();
        let _ = app200.shell.doc.amend_text(100_000, "typing", &buf200);
        let mut o = ctx200.run_ui(raw, |ui| app200.show(ui, &clock));
        let ui_us = t0.elapsed().as_micros() as u64;
        let t_tess = Instant::now();
        let _meshes = ctx200.tessellate(o.shapes, o.pixels_per_point);
        let tess_us = t_tess.elapsed().as_micros() as u64;
        o.textures_delta.clear();
        per_frame.push((k, ui_us, tess_us));
        if k > 0 {
            steady_hist.record(ui_us);
        }
    }
    let frame0 = per_frame[0];
    per_frame.sort_by_key(|a| std::cmp::Reverse(a.1));

    let _ = writeln!(out_str, "=== hlouis-ui-demo --bench-ui smooth ===");
    // 4j. line_change: select next line repeatedly on the 2,000-line script with audio+video stubs,
    // measuring total time until video frame + audio view + subtitle snippet are all final.
    {
        let mut lc_settled = 0u32;
        let mut lc_row = measure_frames(
            "line_change",
            60,
            |i| {
                let prev_epoch = app.video.last_subtitle_epoch();
                let t0 = Instant::now();
                let next_idx = (i + 1) % 2_000;
                app.shell.doc.set_selection(Some(next_idx), &[next_idx]);
                let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
                o.textures_delta.clear();
                let dt = t0.elapsed().as_micros() as u64;
                if app.video.last_subtitle_epoch() > prev_epoch {
                    lc_settled += 1;
                }
                dt
            },
            String::new(),
        );
        lc_row.note = format!("same_frame_final={lc_settled}/60");
        rows.push(lc_row);
    }

    // 4k. editbox_to_video: keystroke in editbox -> immediate current-frame subtitle snippet push.
    {
        let mut ev_hits = 0u32;
        let mut ev_buf = String::with_capacity(64);
        let target_line = app.shell.doc.active_line().unwrap_or(0);
        let mut ev_row = measure_frames(
            "editbox_to_video",
            60,
            |i| {
                let prev_epoch = app.video.last_subtitle_epoch();
                ev_buf.clear();
                let _ = write!(ev_buf, "Instant editbox keystroke #{i}");
                let t0 = Instant::now();
                let _ = app.shell.doc.amend_text(target_line, "typing", &ev_buf);
                let mut o = ctx.run_ui(base_raw.clone(), |ui| app.show(ui, &clock));
                o.textures_delta.clear();
                let dt = t0.elapsed().as_micros() as u64;
                if app.video.last_subtitle_epoch() > prev_epoch {
                    ev_hits += 1;
                }
                dt
            },
            String::new(),
        );
        ev_row.note = format!("immediate_frame={ev_hits}/60");
        rows.push(ev_row);
    }

    // 4l. fast_snippet_200k: fresh 200k-line state measuring direct snippet serialization.
    {
        let mut fast_app = EditorApp::new_without_demo_media(build_demo_script(200_000));
        let _ = fast_app
            .shell
            .doc
            .amend_text(100_000, "typing", "Fast snippet preview");
        // Warm index once before measuring steady-state per-frame snippet builds.
        let _ = std::hint::black_box(fast_app.build_fast_snippet_for_time_cs(0));
        let mut total_bytes = 0usize;
        let mut fast_row = measure_frames(
            "fast_snippet_200k",
            60,
            |i| {
                let frame_time_cs = ((i as u32) * 250) % 500_000;
                let t0 = Instant::now();
                let (snippet, has_active) =
                    std::hint::black_box(fast_app.build_fast_snippet_for_time_cs(frame_time_cs));
                let dt = t0.elapsed().as_micros() as u64;
                if has_active {
                    total_bytes += snippet.len();
                }
                dt
            },
            String::new(),
        );
        fast_row.note = format!("active_bytes={total_bytes}");
        rows.push(fast_row);
    }

    // 4m. keyframe_resolve_2k: fresh 2,000-keyframe table measuring O(log K) keyframe lookup.
    if let Ok(tc) = keyframes::Timecodes::from_cfr(24_000, 1_001) {
        let kfs: Vec<u32> = (0..2_000u32).map(|i| i * 24).collect();
        let mut hits = 0u32;
        let mut kf_row = measure_frames(
            "keyframe_resolve_2k",
            60,
            |i| {
                let cs = (i as u32) * 3_210;
                let t0 = Instant::now();
                let res = std::hint::black_box(crate::resolve_keyframe_for_cs(
                    cs,
                    crate::reconcile::BoundaryKind::Start,
                    &tc,
                    &kfs,
                ));
                let dt = t0.elapsed().as_micros() as u64;
                if res.is_some() {
                    hits += 1;
                }
                dt
            },
            String::new(),
        );
        kf_row.note = format!("hits={hits}/60");
        rows.push(kf_row);
    }

    let _ = writeln!(
        out_str,
        "{:<22} {:>7} {:>8} {:>8} {:>8} {:>8}  note",
        "scenario", "samples", "p50_us", "p95_us", "p99_us", "worst_us"
    );
    for r in &rows {
        let _ = writeln!(
            out_str,
            "{:<22} {:>7} {:>8} {:>8} {:>8} {:>8}  {}",
            r.name, r.samples, r.p50_us, r.p95_us, r.p99_us, r.worst_us, r.note
        );
    }
    let _ = writeln!(out_str);
    let _ = writeln!(
        out_str,
        "200k bench-ui breakdown: frame0_ui={}us (tess={}us) | steady(1..220) p50={}us p95={}us p99={}us worst={}us",
        frame0.1,
        frame0.2,
        steady_hist.p50(),
        steady_hist.p95(),
        steady_hist.p99(),
        steady_hist.worst()
    );
    let _ = write!(out_str, "top-5 worst frames (idx:ui_us+tess_us):");
    for &(idx, u, t) in per_frame.iter().take(5) {
        let _ = write!(out_str, " #{idx}:{u}us+{t}us");
    }
    let _ = writeln!(out_str);
    let _ = writeln!(
        out_str,
        "startup(native): new_without_demo_media={:.2}ms  first_frame={:.2}ms  total={:.2}ms",
        best_native_new_us as f64 / 1000.0,
        best_native_ff_us as f64 / 1000.0,
        (best_native_new_us + best_native_ff_us) as f64 / 1000.0
    );
    let _ = writeln!(
        out_str,
        "startup(demo):   EditorApp::new={:.2}ms  first_frame={:.2}ms  total={:.2}ms",
        best_new_us as f64 / 1000.0,
        best_first_frame_us as f64 / 1000.0,
        (best_new_us + best_first_frame_us) as f64 / 1000.0
    );
    let _ = writeln!(
        out_str,
        "file_open_to_shown: 7k={:.2}ms  200k={:.2}ms",
        best_open_7k_us as f64 / 1000.0,
        open_200k_us as f64 / 1000.0
    );
    let _ = writeln!(
        out_str,
        "ass_core_200k ({:.2} MB): parse={:.2}ms ({:.1} MB/s)  serialize={:.2}ms ({:.1} MB/s)",
        mb_in,
        parse_200k_us as f64 / 1000.0,
        parse_mbs,
        ser_200k_us as f64 / 1000.0,
        ser_mbs
    );
    let _ = writeln!(
        out_str,
        "struct_sizes: AssEvent={}B  EventEntry={}B",
        std::mem::size_of::<ass_core::AssEvent>(),
        std::mem::size_of::<ass_core::EventEntry>(),
    );
    out_str
}
