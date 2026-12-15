//! End-to-end Wave 13 tests across `app-core`, `ui-shell`, `hlouis-tools`, `automation4`,
//! and `i18n-catalog`:
//! - Direct `Apply Karaoke Template...` execution without modal dialog, preserving templates & 1 Undo
//! - Built-in `Automatic karaoke lead-in`, `Clean Tags`, `Select overlaps`, `Strip tags` + Undo
//! - `FadeWorks`, `Blur & Glow` + `Sample Video Blur`, `Clip <-> Shape`, `SVG -> ASS Drawing`
//! - `Automation Manager` bundled script metadata (`HLouisSub`), autoload folder isolation, & locales

#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::media::{DummyVideoProvider, RawFrameSource, VideoProvider};
use ass_core::{EventKind, ScriptFile, parse_ass};
use commands::CommandRegistry;
use hlouis_tools::{BlurGlowConfig, ClipShapeDirection, FadeKind, FadeUnit};
use i18n_catalog::{Catalog, Locale};
use keyframes::Timecodes;
use playback::Clock;
use ui_dialogs::{ActiveDialog, TrackerConfidenceTier, TrackerMotionMode, TrackerTab};

fn event_text(app: &EditorApp, idx: usize) -> &str {
    app.shell
        .doc
        .script()
        .events_section()
        .expect("events")
        .get_event(idx)
        .expect("row")
        .text()
}

#[test]
fn e2e_apply_karaoke_template_direct_without_dialog_preserves_templates_and_undoes() {
    let script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,ktag = \"\\\\alpha&H00&\"\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,{\\pos($center,$middle)}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,fx,stale fx line\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{\\k40}Hel{\\k60}lo\n",
    )
    .value;

    let mut app = EditorApp::new_without_demo_media(script);
    assert!(app.shell.has_karaoke_templates());

    app.execute_command("automation/kara_templater/apply")
        .expect("apply karaoke template directly");
    assert_eq!(app.shell.dialogs.open, None, "must not open dialog");

    let events: Vec<_> = app.shell.doc.script().events().collect();
    assert!(
        events
            .iter()
            .any(|e| e.kind() == EventKind::Comment && e.effect() == "code once")
    );
    assert!(
        events
            .iter()
            .any(|e| e.kind() == EventKind::Comment && e.effect() == "template line")
    );
    assert!(
        !events.iter().any(|e| e.text() == "stale fx line"),
        "old fx line must be stripped"
    );
    assert!(
        events
            .iter()
            .any(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx"),
        "fresh fx line must be generated"
    );

    let after_apply_len = events.len();
    assert_eq!(after_apply_len, 4);
    app.execute_command("edit/undo").expect("undo kara apply");
    let undone: Vec<_> = app.shell.doc.script().events().collect();
    assert_eq!(undone.len(), 4);
    assert!(undone.iter().any(|e| e.text() == "stale fx line"));
    assert!(!undone.iter().any(|e| e.kind() == EventKind::Dialogue
        && e.effect() == "fx"
        && e.text() != "stale fx line"));
}

// Exercise the menu's queued, off-thread Apply, not just the templater library.
fn apply_karaoke_templates(app: &mut EditorApp) {
    app.shell.dialogs.kara_last_log.clear();
    app.shell.execute_command("automation/kara_templater/apply");
    app.media_post_show(&egui::Context::default(), &ZeroClock);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.is_kara_templater_running() {
        assert!(
            std::time::Instant::now() < deadline,
            "template job timed out"
        );
        app.media_pre_show(&ZeroClock);
        std::thread::yield_now();
    }
    assert!(
        !app.shell.dialogs.kara_last_log.is_empty(),
        "{:?}",
        app.notice
    );
}

#[test]
fn resampled_karaoke_reapplies_at_current_playres_without_rescaling_lua() {
    const SCRIPT: &str = r#"[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 960
LayoutResX: 1920
LayoutResY: 960

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,kt_x = meta.res_x / 4; kt_y = meta.res_y / 2
Comment: 4,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!retime("syl",0,0)!{\pos(!kt_x!,!kt_y!)\fs!line.styleref.fontsize!\clip(0,0,!meta.res_x!,!meta.res_y!)}
Comment: 7,0:00:00.00,0:00:00.00,Default,,0,0,0,template pre-line notext,{\pos(120,240)\fs30\clip(0,0,480,320)}Fixed
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\k40}Ka{\k60}ra
"#;
    const ORIGINAL: &str = r"{\pos(480,480)\fs48\clip(0,0,1920,960)}";
    const DOUBLE: &str = r"{\pos(960,960)\fs96\clip(0,0,3840,1920)}";
    const FIXED: &str = r"{\pos(120,240)\fs30\clip(0,0,480,320)}Fixed";
    const FIXED_SCALED: &str = r"{\pos(240,480)\fs60\clip(0,0,960,640)}Fixed";

    let check = |app: &EditorApp, responsive: &str, fixed: &str| {
        let script = app.shell.doc.script();
        let saved = ass_core::serialize_ass(script);
        for source in SCRIPT.lines().filter(|s| s.starts_with("Comment:")) {
            assert!(
                saved.lines().any(|s| s == source),
                "source changed: {source}"
            );
        }
        let mut fx: Vec<_> = script
            .events()
            .filter(|e| e.effect() == "fx")
            .map(|e| {
                assert_eq!(e.kind(), EventKind::Dialogue);
                (
                    e.layer(),
                    e.start().as_cs(),
                    e.end().as_cs(),
                    e.text().to_owned(),
                )
            })
            .collect();
        fx.sort_unstable();
        assert_eq!(
            fx,
            [
                (4, 100, 140, format!("{responsive}Ka")),
                (4, 140, 200, format!("{responsive}ra")),
                (7, 100, 200, fixed.to_owned()),
            ]
        );
    };

    let mut app = EditorApp::new_without_demo_media(parse_ass(SCRIPT).value);
    apply_karaoke_templates(&mut app);
    check(&app, ORIGINAL, FIXED);

    app.execute_command("tool/resample").expect("open resample");
    app.shell.dialogs.models.resample.dest_x = 3840;
    app.shell.dialogs.models.resample.dest_y = 1920;
    app.execute_command("dialog/resample/apply")
        .expect("resample");
    let info = app.shell.doc.script().script_info().expect("script info");
    assert_eq!(info.get("PlayResX"), Some("3840"));
    assert_eq!(info.get("PlayResY"), Some("1920"));
    assert_eq!(info.get("LayoutResX"), Some("1920"));
    assert_eq!(info.get("LayoutResY"), Some("960"));
    // Resampling scales existing output without running the template.
    check(&app, DOUBLE, FIXED_SCALED);
    app.notice.take().expect("template notice");

    // A saved and reopened script has no in-memory record of the original resolution.
    let resampled = ass_core::serialize_ass(app.shell.doc.script());
    let mut reopened = EditorApp::new_without_demo_media(parse_ass(&resampled).value);
    apply_karaoke_templates(&mut reopened);
    check(&reopened, DOUBLE, FIXED);

    // Only manual Apply regenerates FX. The literal control returns to authored
    // coordinates, while resolution-aware FX agree with the scaled result.
    apply_karaoke_templates(&mut app);
    check(&app, DOUBLE, FIXED);
    let saved = ass_core::serialize_ass(app.shell.doc.script());
    apply_karaoke_templates(&mut app);
    check(&app, DOUBLE, FIXED);
    assert_eq!(ass_core::serialize_ass(app.shell.doc.script()), saved);
    app.execute_command("edit/undo").expect("undo reapply");
    check(&app, DOUBLE, FIXED_SCALED);
}

#[test]
fn e2e_auto_leadin_clean_tags_select_overlaps_strip_tags_and_undo() {
    let script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\k50}Alpha {\\k50}beta\n\
         Dialogue: 0,0:00:02.60,0:00:03.60,Default,,0,0,0,,{\\b1\\b0}{\\fs40}{}Tagged {\\t(0,200,\\fscx120)}anim\n\
         Dialogue: 0,0:00:03.40,0:00:04.20,Default,,0,0,0,,Overlap row\n",
    )
    .value;

    let mut app = EditorApp::new_without_demo_media(script);
    // Single-line selection must keep Auto Lead-in disabled.
    app.shell.doc.set_selection(Some(0), &[0]);
    assert!(!app.shell.can_run_auto_leadin());

    // 1. Selecting consecutive strictly increasing lines enables & applies Auto Lead-in on row 1.
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    assert!(app.shell.can_run_auto_leadin());
    app.execute_command("automation/auto_leadin")
        .expect("auto leadin");
    assert!(event_text(&app, 1).starts_with(r"{\k60}"));
    app.execute_command("edit/undo").expect("undo leadin");
    assert!(!event_text(&app, 1).starts_with(r"{\k60}"));

    // 2. Clean Tags on row 1 (merges blocks, strips redundant \b1 before \b0 and empty {}, keeps \t)
    app.shell.doc.set_selection(Some(1), &[1]);
    app.execute_command("automation/clean_tags")
        .expect("clean tags");
    let cleaned = event_text(&app, 1).to_owned();
    assert!(!cleaned.contains(r"\b1"));
    assert!(!cleaned.contains("{}"));
    assert!(cleaned.contains(r"\t(0,200,\fscx120)"));
    assert!(cleaned.contains(r"\b0\fs40"));

    // 3. Select overlaps highlights rows 1 and 2
    app.shell.doc.set_selection(Some(0), &[0]);
    app.execute_command("automation/select_overlaps")
        .expect("select overlaps");
    assert_eq!(app.shell.doc.selection(), &[1, 2]);

    // 4. Strip tags removes all overrides on selected rows + Undo restores
    app.execute_command("automation/strip_tags")
        .expect("strip tags");
    assert_eq!(event_text(&app, 1), "Tagged anim");
    app.execute_command("edit/undo").expect("undo strip");
    assert_eq!(event_text(&app, 1), cleaned);
}

#[test]
fn e2e_fadeworks_blur_glow_video_sample_clip_shape_and_svg_import() {
    let script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\clip(10,20,110,70)}Line 1\n\
         Dialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,Line 2\n",
    )
    .value;

    let mut app = EditorApp::new_without_demo_media(script);
    app.attach_video_provider(Box::new(DummyVideoProvider::new(64, 64, 50, 4)), None);
    app.shell.doc.set_selection(Some(0), &[0, 1]);

    // 1. FadeWorks frame mode
    app.execute_command("automation/fadeworks")
        .expect("open fadeworks");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::FadeWorks));
    app.shell.dialogs.fadeworks.unit = FadeUnit::Frames;
    app.shell.dialogs.fadeworks.kind = FadeKind::SimpleFad;
    app.shell.dialogs.fadeworks.fade_in = 12;
    app.shell.dialogs.fadeworks.fade_out = 6;
    app.execute_command("dialog/automation/fadeworks")
        .expect("apply fadeworks");
    assert!(event_text(&app, 0).contains(r"\fad("));
    assert!(event_text(&app, 1).contains(r"\fad("));
    app.execute_command("edit/undo").expect("undo fadeworks");

    // 2. Blur & Glow + Video Sigma Sampler
    app.execute_command("automation/blur_glow")
        .expect("open blur_glow");
    assert!(app.shell.dialogs.video_loaded);
    app.execute_command("dialog/automation/sample_blur")
        .expect("sample blur");
    let sigma = app.shell.dialogs.blur_sampled_sigma.expect("sampled sigma");
    assert!(sigma.is_finite() && sigma >= 0.25);

    app.shell.doc.set_selection(Some(1), &[1]);
    app.shell.dialogs.blur_glow = BlurGlowConfig {
        double_glow: true,
        ..BlurGlowConfig::default()
    };
    app.execute_command("dialog/automation/blur_glow")
        .expect("apply blur glow");
    // Row 1 (orig layer 0) replaced by outer glow (-1), inner glow (-1), border (0), core (1),
    // preserving strict z-order (`glow < border < core`) per H11B (`blur_glow_preserves_negative_layer_order`).
    assert_eq!(app.shell.doc.script().events().count(), 5);
    let layers: Vec<i32> = app
        .shell
        .doc
        .script()
        .events()
        .map(ass_core::AssEvent::layer)
        .collect();
    assert_eq!(layers, vec![0, -1, -1, 0, 1]);
    app.execute_command("edit/undo").expect("undo blur glow");
    assert_eq!(app.shell.doc.script().events().count(), 2);

    // 3. Clip -> ASS Shape -> Clip round-trip
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.dialogs.clip_shape.direction = ClipShapeDirection::ClipToShape;
    app.execute_command("dialog/automation/clip_shape")
        .expect("clip to shape");
    assert_eq!(app.shell.doc.script().events().count(), 3);
    assert!(event_text(&app, 0).contains(r"\p1"));
    app.execute_command("edit/undo").expect("undo clip shape");

    // 4. SVG -> ASS Drawing
    app.shell.dialogs.svg_import.svg_xml =
        r##"<svg viewBox="0 0 100 100"><rect x="10" y="10" width="40" height="20" fill="#ff3300"/></svg>"##
            .to_owned();
    app.execute_command("dialog/automation/svg_import")
        .expect("svg import");
    assert_eq!(app.shell.doc.script().events().count(), 3);
    assert!(event_text(&app, 1).contains(r"\p1"));
    assert!(event_text(&app, 1).contains("m "));
}

#[test]
fn e2e_automation_manager_autoload_dirs_and_bundled_suite_filtering() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.execute_command("automation/manager")
        .expect("open manager");
    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::AutomationManager)
    );

    assert_eq!(app.shell.dialogs.automation_mgr.scripts.len(), 11);
    assert!(
        app.shell
            .dialogs
            .automation_mgr
            .scripts
            .iter()
            .all(|s| s.is_bundled && s.author == "HLouisSub"),
        "all 11 built-in tools must use author HLouisSub"
    );
    assert_eq!(
        app.shell
            .automation_macros
            .iter()
            .filter(|m| !m.is_bundled)
            .count(),
        0,
        "Group 5 menu must hide bundled scripts"
    );
    for dir in &app.shell.dialogs.automation_mgr.autoload_dirs {
        assert!(
            !dir.to_ascii_lowercase().contains("roaming"),
            "default autoload dirs must not point into AppData\\Roaming: {dir}"
        );
    }

    // Open Folder command runs cleanly in test mode.
    app.execute_command("dialog/automation/open_folder")
        .expect("open folder command");
}

#[test]
fn e2e_w13_en_vi_locale_parity_and_commands_registered() {
    let reg = CommandRegistry::new_default();
    for id in [
        "automation/manager",
        "automation/reload",
        "automation/kara_templater",
        "automation/kara_templater/apply",
        "automation/auto_leadin",
        "automation/template_doctor",
        "automation/clean_tags",
        "automation/select_overlaps",
        "automation/strip_tags",
        "automation/fadeworks",
        "automation/blur_glow",
        "automation/motion_tracker",
        "automation/clip_shape",
        "automation/svg_import",
    ] {
        assert!(reg.get(id).is_some(), "missing command registration: {id}");
    }

    let en = Catalog::for_locale(Locale::En);
    let vi = Catalog::for_locale(Locale::Vi);
    assert_eq!(en.len(), vi.len());
    assert_eq!(en.get("menu-auto-manager"), Some("Automation Manager"));
    assert_eq!(vi.get("menu-auto-manager"), Some("Quản lý Tự động hóa"));
    assert_eq!(en.get("menu-help-topic-automation"), Some("Automation"));
    assert_eq!(vi.get("menu-help-topic-automation"), Some("Tự động hóa"));
}

struct GpuRawSource {
    width: u32,
    height: u32,
    frames: Vec<Vec<u8>>,
}

impl RawFrameSource for GpuRawSource {
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn frame_count(&self) -> u32 {
        u32::try_from(self.frames.len()).unwrap_or(u32::MAX)
    }
    fn read_raw_rgba_frame(&mut self, frame: u32, out_rgba: &mut Vec<u8>) -> bool {
        let Some(src) = self.frames.get(frame as usize) else {
            return false;
        };
        out_rgba.clear();
        out_rgba.extend_from_slice(src);
        true
    }
}

/// Synthetic textured-sign provider whose live display simulates GPU YUV (`frame_rgba == None`),
/// serving raw unsubtitled RGBA frames strictly through [`RawFrameSource`].
struct ShiftingSignVideoProvider {
    width: u32,
    height: u32,
    frames: Vec<Vec<u8>>,
    timecodes: Timecodes,
    keyframes: Vec<u32>,
}

impl ShiftingSignVideoProvider {
    fn new(width: u32, height: u32, frame_count: u32) -> Self {
        let mut frames = Vec::with_capacity(frame_count as usize);
        for f in 0..frame_count {
            let mut rgba = vec![0u8; (width * height * 4) as usize];
            let bx = 24 + f * 3;
            let by = 24 + f;
            for y in 0..height {
                for x in 0..width {
                    let idx = ((y * width + x) * 4) as usize;
                    let bg = u8::try_from(20 + ((x * 3 + y * 5) % 14)).unwrap_or(20);
                    if x >= bx && x < bx + 36 && y >= by && y < by + 24 {
                        let lx = x - bx;
                        let ly = y - by;
                        let border = !(2..34).contains(&lx) || !(2..22).contains(&ly);
                        let glyph = (lx / 4 + ly / 4).is_multiple_of(2)
                            || ((11..24).contains(&lx) && (8..17).contains(&ly));
                        let lum = if border {
                            235
                        } else if glyph {
                            200u8.saturating_sub(u8::try_from((lx * 3 + ly * 2) % 80).unwrap_or(0))
                        } else {
                            52
                        };
                        rgba[idx] = lum;
                        rgba[idx + 1] = lum.saturating_sub(12);
                        rgba[idx + 2] = 48 + u8::try_from((lx * 4) % 120).unwrap_or(0);
                        rgba[idx + 3] = 255;
                    } else {
                        rgba[idx] = bg;
                        rgba[idx + 1] = bg;
                        rgba[idx + 2] = bg;
                        rgba[idx + 3] = 255;
                    }
                }
            }
            frames.push(rgba);
        }
        Self {
            width,
            height,
            frames,
            timecodes: Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
            keyframes: vec![0],
        }
    }
}

impl VideoProvider for ShiftingSignVideoProvider {
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn frame_count(&self) -> u32 {
        u32::try_from(self.frames.len()).unwrap_or(u32::MAX)
    }
    fn timecodes(&self) -> &Timecodes {
        &self.timecodes
    }
    fn keyframes(&self) -> &[u32] {
        &self.keyframes
    }
    fn frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
        // Deliberately return None to verify GPU-only `RawFrameSource` path works cleanly.
        None
    }
    fn raw_frame_source(&self) -> Option<Box<dyn RawFrameSource>> {
        Some(Box::new(GpuRawSource {
            width: self.width,
            height: self.height,
            frames: self.frames.clone(),
        }))
    }
}

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

#[test]
fn e2e_sign_tracker_gpu_raw_source_inspect_correct_mask_ae_roundtrip_and_blur_sample() {
    let script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 128\nPlayResY: 96\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,24,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,7,0,0,0,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:00.25,Default,,0,0,0,,{\\pos(42,36)}SIGN\n",
    )
    .value;

    let mut app = EditorApp::new_without_demo_media(script);
    app.attach_video_provider(Box::new(ShiftingSignVideoProvider::new(128, 96, 6)), None);
    app.shell.doc.set_selection(Some(0), &[0]);

    // 1. Sample blur sigma over GPU-only RawFrameSource (`frame_rgba == None`).
    app.execute_command("dialog/automation/sample_blur")
        .expect("sample blur over RawFrameSource");
    let sampled_sigma = app.shell.dialogs.blur_sampled_sigma.expect("sampled sigma");
    assert!(sampled_sigma.is_finite() && sampled_sigma >= 0.25);

    // 2. Open Sign & Motion Tracker and sync span/dimensions.
    app.execute_command("automation/motion_tracker")
        .expect("open motion tracker");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MotionTracker));
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        app.show(ui, &ZeroClock);
    });
    out.textures_delta.clear();
    assert!(app.shell.dialogs.video_loaded);
    assert_eq!(app.shell.dialogs.motion_tracker.total_frames, 6);

    // Select textured badge region at frame 0.
    {
        let mt = &mut app.shell.dialogs.motion_tracker;
        mt.start_frame = 0;
        mt.end_frame = 5;
        mt.ref_frame = 0;
        mt.motion_mode = TrackerMotionMode::Translation;
        mt.region_quad = [[24.0, 24.0], [60.0, 24.0], [60.0, 48.0], [24.0, 48.0]];
        mt.export_text = true;
        mt.export_mask = true;
        mt.track_clip_tags = false;
    }

    // 3. Run background Sign Tracker worker and wait deterministically.
    app.execute_command("dialog/automation/run_sign_tracker")
        .expect("start sign tracker job");
    app_core::wait_for_sign_tracker_job(&mut app);

    let mt = &app.shell.dialogs.motion_tracker;
    assert_eq!(mt.tracked_poses.len(), 6);
    assert!(!mt.tracking_active);
    let horiz_shift = mt.tracked_poses[5].center[0] - mt.tracked_poses[0].center[0];
    let vert_shift = mt.tracked_poses[5].center[1] - mt.tracked_poses[0].center[1];
    assert!(
        (horiz_shift - 15.0).abs() <= 2.5 && (vert_shift - 5.0).abs() <= 2.5,
        "tracked shift should closely follow (+15, +5) px: got ({horiz_shift:.2}, {vert_shift:.2})"
    );
    let (tw, th, ref thumb) = mt
        .verify_thumb_rgba
        .clone()
        .expect("rectified verification thumbnail");
    assert_eq!((tw, th), (160, 64));
    assert_eq!(thumb.len(), 160 * 64 * 4);
    assert!(thumb.iter().any(|&v| v > 100));

    // Render one UI frame to check live video overlay confidence & position sync.
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        app.show(ui, &ZeroClock);
    });
    out.textures_delta.clear();
    let ov = app
        .shell
        .video
        .tracker_overlay
        .expect("video viewport overlay active in Tab 1");
    assert_eq!(ov.confidence_tier, Some(0));

    let orig_text = event_text(&app, 0).to_owned();
    assert_inspect_correct_and_apply_sign_track(&mut app, &orig_text);
    assert_after_effects_and_tab2_motion_roundtrip(&mut app, &ctx, &orig_text);
}

fn assert_inspect_correct_and_apply_sign_track(app: &mut EditorApp, orig_text: &str) {
    // 4. Inspect frame 3 & manually adjust quad -> Re-apply Frame Pose.
    let rev_before = app.shell.dialogs.motion_tracker.verify_thumb_rev;
    app.execute_command("dialog/automation/inspect_frame/3")
        .expect("inspect frame 3");
    assert_eq!(app.shell.dialogs.motion_tracker.inspected_idx, 3);
    assert_eq!(app.shell.dialogs.motion_tracker.current_frame, 3);
    assert!(app.shell.dialogs.motion_tracker.verify_thumb_rev > rev_before);

    app.shell.dialogs.motion_tracker.region_quad[0][0] += 1.5;
    let rev_after_inspect = app.shell.dialogs.motion_tracker.verify_thumb_rev;
    app.execute_command("dialog/automation/correct_frame_quad")
        .expect("correct inspected frame quad");
    assert!(app.shell.dialogs.motion_tracker.verify_thumb_rev > rev_after_inspect);
    assert_eq!(
        app.shell.dialogs.motion_tracker.tracked_poses[3].confidence,
        TrackerConfidenceTier::Tracked(1.0)
    );

    // 5. Apply Track + background \p1 mask -> Undo restores cleanly.
    app.execute_command("dialog/automation/apply_sign_track")
        .expect("apply sign track");
    assert!(app.shell.doc.script().events().count() >= 6);
    assert!(
        app.shell
            .doc
            .script()
            .events()
            .any(|ev| ev.text().contains(r"\p1")),
        "export_mask=true must emit \\p1 mask events"
    );
    assert!(
        app.shell.doc.script().events().all(|ev| ev.layer() >= 0),
        "all layers must stay non-negative"
    );
    app.execute_command("edit/undo")
        .expect("undo apply sign track");
    assert_eq!(app.shell.doc.script().events().count(), 1);
    assert_eq!(event_text(app, 0), orig_text);
}

fn assert_after_effects_and_tab2_motion_roundtrip(
    app: &mut EditorApp,
    ctx: &egui::Context,
    orig_text: &str,
) {
    // 6. Export AE Keyframe Data -> Tab 2 live parse -> Paste & Apply Motion Data -> Undo.
    app.execute_command("dialog/automation/copy_ae_keyframes")
        .expect("copy AE keyframes");
    let ae_text = app
        .shell
        .dialogs
        .motion_tracker
        .last_copied_ae_data
        .clone()
        .expect("AE data stored");
    assert!(ae_text.contains("Adobe After Effects"));
    assert_eq!(app.clipboard, ae_text);
    assert!(app.shell.pending_copy_text.is_some());

    app.shell.dialogs.motion_tracker.active_tab = TrackerTab::ImportData;
    app.shell.dialogs.motion_tracker.paste_text.clear();
    app.execute_command("dialog/automation/paste_motion")
        .expect("paste motion from clipboard");
    assert_eq!(app.shell.dialogs.motion_tracker.paste_text, ae_text);

    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        app.show(ui, &ZeroClock);
    });
    out.textures_delta.clear();
    assert!(app.shell.dialogs.motion_tracker.parsed_valid);
    assert!(app.shell.dialogs.motion_tracker.parsed_summary.is_some());
    assert_eq!(
        app.shell.video.tracker_overlay, None,
        "Tab 2 hides Tab 1 video quad overlay"
    );

    app.execute_command("dialog/automation/apply_motion_data")
        .expect("apply motion data");
    assert!(app.shell.doc.script().events().count() > 1);
    app.execute_command("edit/undo")
        .expect("undo apply motion data");
    assert_eq!(app.shell.doc.script().events().count(), 1);
    assert_eq!(event_text(app, 0), orig_text);
}
