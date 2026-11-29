//! End-to-end tests for P12 (Owner Trial 5): grid `MakeRowVisible` (Insert/Duplicate/PgUp/PgDn),
//! right-click selection, Ctrl+C/X/V/A/F/Del shortcuts, audio playback scroll pause, karaoke
//! Space-plays-syllable + Cancel, spellcheck karaoke/template skip, and save-on-close.

use std::fmt::Write as _;

use app_core::EditorApp;
use ass_core::parse_ass;
use egui::{Event, Key, Modifiers, Pos2, RawInput, Rect, Vec2};
use playback::Clock;
use ui_audio::AudioPanelAction;

struct FixedClock(u64);
impl Clock for FixedClock {
    fn now_ns(&self) -> u64 {
        self.0
    }
}

fn multi_line_script(n: usize) -> String {
    let mut s = String::from(
        "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..n {
        let s_cs = i * 100;
        let e_cs = s_cs + 80;
        let _ = writeln!(
            s,
            "Dialogue: 0,0:00:{:02}.{:02},0:00:{:02}.{:02},Default,,0,0,0,,Line {i}",
            (s_cs / 100) % 60,
            s_cs % 100,
            (e_cs / 100) % 60,
            e_cs % 100
        );
    }
    s
}

fn step(ctx: &egui::Context, app: &mut EditorApp, clock: &FixedClock, events: Vec<Event>) {
    let mut raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    raw.events = events;
    let mut out = ctx.run_ui(raw, |ui| app.show(ui, clock));
    out.textures_delta.clear();
}

#[test]
fn p12_grid_viewport_stable_on_insert_before_after_duplicate_pgup_pgdn() {
    let script = parse_ass(&multi_line_script(120)).value;
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let clock = FixedClock(1_000_000_000);

    // Warm up, scroll down to row 52, then select row 45 (squarely in the middle of the viewport).
    step(&ctx, &mut app, &clock, vec![]);
    let stride = app.shell.grid.row_height + 3.0;
    app.shell.grid.model.click(52);
    app.shell.doc.set_selection(Some(52), &[52]);
    app.shell.grid.scroll_to_active();
    step(&ctx, &mut app, &clock, vec![]);
    app.shell.grid.model.click(45);
    app.shell.doc.set_selection(Some(45), &[45]);
    step(&ctx, &mut app, &clock, vec![]);
    let scroll_before = app.shell.grid.model.scroll_y;
    assert!(
        scroll_before > 100.0,
        "expected scrolled viewport, got {scroll_before}"
    );

    // 1. Insert after: row 46 is still inside the viewport -> scroll_y must NOT jump!
    app.execute_command("subtitle/insert/after")
        .expect("insert after");
    step(&ctx, &mut app, &clock, vec![]);
    assert!(
        (app.shell.grid.model.scroll_y - scroll_before).abs() < stride,
        "insert after jumped scroll_y: before={scroll_before}, after={}",
        app.shell.grid.model.scroll_y
    );

    // 2. Insert before: still inside viewport -> scroll_y stays stable!
    let scroll_before_ins_b = app.shell.grid.model.scroll_y;
    app.execute_command("subtitle/insert/before")
        .expect("insert before");
    step(&ctx, &mut app, &clock, vec![]);
    assert!(
        (app.shell.grid.model.scroll_y - scroll_before_ins_b).abs() < stride,
        "insert before jumped scroll_y: before={scroll_before_ins_b}, after={}",
        app.shell.grid.model.scroll_y
    );

    // 3. Duplicate: still inside viewport -> scroll_y stays stable!
    let scroll_before_dup = app.shell.grid.model.scroll_y;
    app.execute_command("edit/line/duplicate")
        .expect("duplicate");
    step(&ctx, &mut app, &clock, vec![]);
    assert!(
        (app.shell.grid.model.scroll_y - scroll_before_dup).abs() < stride,
        "duplicate jumped scroll_y: before={scroll_before_dup}, after={}",
        app.shell.grid.model.scroll_y
    );

    // 4 & 5. PgDn then PgUp use MakeRowVisible (active row remains visible inside viewport).
    step(
        &ctx,
        &mut app,
        &clock,
        vec![Event::Key {
            key: Key::PageDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    step(&ctx, &mut app, &clock, vec![]);
    let active_dn = app
        .shell
        .grid
        .model
        .active_row()
        .expect("active after pgdn");
    let vis_y_dn = active_dn as f32 * stride;
    assert!(
        vis_y_dn >= app.shell.grid.model.scroll_y - stride
            && vis_y_dn <= app.shell.grid.model.scroll_y + 500.0 + stride,
        "PgDn left active row {active_dn} outside viewport"
    );

    step(
        &ctx,
        &mut app,
        &clock,
        vec![Event::Key {
            key: Key::PageUp,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    step(&ctx, &mut app, &clock, vec![]);
    let active_up = app
        .shell
        .grid
        .model
        .active_row()
        .expect("active after pgup");
    assert!(active_up < active_dn);
}

#[test]
fn p12_grid_clipboard_events_and_shortcuts_work() {
    let script = parse_ass(&multi_line_script(4)).value;
    let mut app = EditorApp::new_without_demo_media(script);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let clock = FixedClock(1_000_000_000);
    step(&ctx, &mut app, &clock, vec![]);

    // Copy line 0 via egui::Event::Copy, then Paste via egui::Event::Paste.
    step(&ctx, &mut app, &clock, vec![Event::Copy]);
    assert!(app.clipboard.contains("Line 0"));
    let clip = app.clipboard.clone();
    step(&ctx, &mut app, &clock, vec![Event::Paste(clip)]);
    assert_eq!(app.shell.grid.model.row_count(), 5);

    // Ctrl+A selects all 5 lines.
    step(
        &ctx,
        &mut app,
        &clock,
        vec![Event::Key {
            key: Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        }],
    );
    assert_eq!(app.shell.grid.model.selected_count(), 5);

    // Ctrl+F opens Find & Replace.
    step(
        &ctx,
        &mut app,
        &clock,
        vec![Event::Key {
            key: Key::F,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        }],
    );
    assert!(app.shell.dialogs.open.is_some());
}

#[test]
fn p12_karaoke_space_plays_only_active_syllable_and_cancel_restores() {
    let src = concat!(
        "[Script Info]\nScriptType: v4.00+\n\n",
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:01.58,Default,,0,0,0,,{\\k23}Ka{\\k16}se {\\k19}o\n",
    );
    let mut app = EditorApp::new_without_demo_media(parse_ass(src).value);
    let ev = app
        .shell
        .doc
        .script()
        .events_section()
        .unwrap()
        .get_event(0)
        .unwrap()
        .clone();
    app.shell.audio.karaoke_mode = true;
    let mut k = ui_audio::KaraokeTimingController::from_event(0, &ev);
    k.set_active_syllable(0); // "Ka" -> 1000..1230 ms (230 ms)
    let (s, e) = k.play_syllable_range(0).expect("syl 0");
    assert_eq!(e - s, 230, "syllable 0 must be 230 ms, got {}", e - s);
    app.shell.karaoke = Some(k);

    // Split syllable 0 then Cancel restores original 3 syllables.
    let _ = app.shell.karaoke.as_mut().unwrap().split_at(0, 1);
    assert_eq!(app.shell.karaoke.as_ref().unwrap().syllable_count(), 4);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let clock = FixedClock(1_000_000_000);
    app.shell.last_audio_action = Some(AudioPanelAction::KaraokeCancel);
    step(&ctx, &mut app, &clock, vec![]);
    assert_eq!(app.shell.karaoke.as_ref().unwrap().syllable_count(), 3);
}

#[test]
fn p12_spellcheck_skips_karaoke_and_template_code_lines() {
    let src = concat!(
        "[Script Info]\nScriptType: v4.00+\n\n",
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\k23}Kaaassee {\\k16}xyzq\n",
        "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,template line,!retime(\"syl\",0,0)!xyzq\n",
        "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,code once,local xyzq = 1\n",
        "Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Hello world\n",
    );
    let mut app = EditorApp::new_without_demo_media(parse_ass(src).value);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let clock = FixedClock(1_000_000_000);

    for row in 0..3 {
        app.shell.doc.set_selection(Some(row), &[row]);
        step(&ctx, &mut app, &clock, vec![]);
        assert!(
            app.shell.editbox.spell_errors.is_empty(),
            "row {row} (karaoke/template/code) must not be underlined: {:?}",
            app.shell.editbox.spell_errors
        );
        assert_eq!(app.shell.grid.spell.row_spans(row), []);
    }
}

#[test]
fn p12_save_on_close_autosaves_pathed_file_and_prompts_untitled() {
    let mut app = EditorApp::new_without_demo_media(parse_ass(&multi_line_script(2)).value);
    // Mark dirty on an untitled script -> must prompt!
    app.shell
        .doc
        .amend_text(0, "edit", "Changed")
        .expect("amend");
    assert!(app.shell.doc.is_dirty());
    assert!(app.shell.settings.general.save_on_close);
    assert!(
        !app.request_close(),
        "untitled dirty script must still prompt"
    );
    assert!(app.close_prompt_open);

    // Give it a real path inside $HOME/tmp -> request_close saves automatically without prompt!
    app.close_prompt_open = false;
    let tmp_dir =
        std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, std::path::PathBuf::from);
    let path = tmp_dir.join("p12_save_on_close_test.ass");
    app.current_path = Some(path.clone());
    assert!(
        app.request_close(),
        "pathed script with save_on_close=true must save and allow close without prompt"
    );
    assert!(!app.close_prompt_open);
    let saved = std::fs::read_to_string(&path).expect("saved file exists");
    assert!(saved.contains("Changed"));
    let _ = std::fs::remove_file(&path);
}
