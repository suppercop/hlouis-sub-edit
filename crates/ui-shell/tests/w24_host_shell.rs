//! W24-HOST RED->GREEN regression tests for `ui-shell`:
//! `#1`, `[C1]`/`#L3`, `[C2]`/`#6`/`#L4`/`#S4`, `[C3]`/`#E1`, `[C4]`/`[H2]`/`#7`,
//! `[H3]`/`[M1]`, `#11`, `#15`, `#16`, `#L1`, `#L2`/`[L2]`/`#S6`.

use ass_core::{AssEvent, AssTime, EditCommand, EventKind, ScriptFile};
use document::CommitType;
use egui::{Event, Key, Modifiers, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use i18n_catalog::Locale;
use playback::Clock;
use second_sub::{EditTarget, SecondSubController, SecondSubFormat, SecondSubMode};
use settings::AppSettings;
use std::cell::RefCell;
use std::rc::Rc;
use ui_dialogs::ActiveDialog;
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn make_script(rows: &[(u32, u32, &str)]) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for (i, &(s, e, text)) in rows.iter().enumerate() {
        sec.insert_event(
            i,
            AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(e), text),
        );
    }
    script
}

type ShellWithSecond = Rc<RefCell<(AppShell, Option<SecondSubController>)>>;

fn build_shell_harness(
    shell: AppShell,
    sec: Option<SecondSubController>,
    size: Vec2,
) -> (ShellWithSecond, Harness<'static>) {
    let state = Rc::new(RefCell::new((shell, sec)));
    let st_ui = Rc::clone(&state);
    let mut inited = false;
    let h = Harness::builder()
        .with_size(size)
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = st_ui.borrow_mut();
            let (ref mut s, ref mut second) = *g;
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            s.show_with_providers_and_second_sub(
                ui,
                None,
                None,
                None,
                None,
                second.as_mut(),
                &ZeroClock,
            );
        });
    (state, h)
}

#[test]
fn w24_1_zero_visible_quick_filter_blocks_row_commands_with_status() {
    let mut shell = AppShell::new(make_script(&[(0, 200, "Alpha"), (200, 400, "Beta")]));
    shell.grid.filter.text = "ZZZ_NO_MATCH".to_owned();
    shell.grid.apply_quick_filter(shell.doc.script());
    assert_eq!(shell.grid.model.visible_row_count(), 0);
    assert!(shell.grid.model.has_filter_mask());

    for cmd in [
        "subtitle/insert/after/smart",
        "edit/line/paste/over",
        "time/shift",
        "hlouis/select_by_style",
        "tool/styling_assistant",
    ] {
        shell.status_message.clear();
        shell.dialogs.open = None;
        shell.execute_command(cmd);
        assert_eq!(
            shell.doc.script().events().count(),
            2,
            "command `{cmd}` mutated hidden rows when 0 filtered rows were visible"
        );
        assert_eq!(
            shell.dialogs.open, None,
            "command `{cmd}` opened a dialog when 0 filtered rows were visible"
        );
        assert!(
            shell.status_message.contains("Quick Filter")
                || shell.status_message.contains("No visible"),
            "command `{cmd}` must set localized 0-visible-rows status, got: {:?}",
            shell.status_message
        );
    }
}

#[test]
fn w24_c1_l3_compact_viewports_keep_subtitle_text_and_second_toggle_visible() {
    for (size, locale, sec_btn_lbl) in [
        (Vec2::new(1200.0, 760.0), Locale::En, "Second"),
        (Vec2::new(1280.0, 820.0), Locale::En, "Second"),
        (Vec2::new(1200.0, 760.0), Locale::Vi, "Phụ"),
        (Vec2::new(1280.0, 820.0), Locale::Vi, "Phụ"),
        // 1200x760 physical at 200% Windows HiDPI scaling = 600x380 logical px!
        (Vec2::new(600.0, 380.0), Locale::En, "Second"),
        (Vec2::new(600.0, 380.0), Locale::Vi, "Phụ"),
    ] {
        let mut shell = AppShell::new(make_script(&[(100, 300, "Main dialogue line")]));
        shell.set_locale(locale);
        let mut sec = SecondSubController::from_script(
            make_script(&[
                (100, 300, "Second row one abcde"),
                (200, 500, "Second row two overlap"),
            ]),
            None,
            SecondSubFormat::Ass,
        );
        sec.mode = SecondSubMode::Editable;
        sec.edit_target = EditTarget::Main;

        let (state, mut h) = build_shell_harness(shell, Some(sec), size);
        h.run_steps(4);

        let (eb_rect, text_rect) = {
            let s = &state.borrow().0;
            (
                s.last_pane_rects.edit_box.expect("edit_box rect"),
                s.editbox
                    .last_text_edit_rect
                    .expect("Subtitle Text edit rect"),
            )
        };
        let visible_top = text_rect.top().max(eb_rect.top());
        let visible_bot = text_rect.bottom().min(eb_rect.bottom() + 2.0);
        assert!(
            (visible_bot - visible_top) >= 30.0 && text_rect.bottom() <= eb_rect.bottom() + 2.0,
            "Subtitle Text clipped at {size:?} {locale:?}: text={text_rect:?}, eb={eb_rect:?}"
        );

        // Verify frame-to-frame stability (zero oscillation across 2 extra frames).
        h.run_steps(2);
        let text_rect_after = state
            .borrow()
            .0
            .editbox
            .last_text_edit_rect
            .expect("Subtitle Text edit rect after 2 frames");
        assert!(
            (text_rect_after.top() - text_rect.top()).abs() <= 1.5
                && (text_rect_after.bottom() - text_rect.bottom()).abs() <= 1.5,
            "Subtitle Text oscillated at {size:?} {locale:?}: before={text_rect:?}, after={text_rect_after:?}"
        );

        let sec_btn = h
            .query_by_label(sec_btn_lbl)
            .unwrap_or_else(|| panic!("missing `{sec_btn_lbl}` button at {size:?} {locale:?}"));
        let btn_rect = sec_btn.rect();
        assert!(
            btn_rect.right() <= eb_rect.right() + 2.0
                && btn_rect.bottom() <= eb_rect.bottom() + 2.0,
            "`{sec_btn_lbl}` clipped at {size:?} {locale:?}: btn={btn_rect:?}, eb={eb_rect:?}"
        );
    }
}

#[test]
fn w24_c2_6_l4_s4_editbox_field_and_quick_filter_hotkeys_and_alt_shift_1() {
    // 1. Focus EditBox Actor field -> Ctrl+Z/Y undo/redo, Ctrl+Shift+V PasteOver, Ctrl+H FindReplace.
    {
        let mut shell = AppShell::new(make_script(&[(0, 200, "Original")]));
        let cmd = EditCommand::ModifyEventText {
            index: 0,
            before: "Original".to_owned(),
            after: "Modified".to_owned(),
        };
        shell
            .doc
            .commit("typing", cmd, CommitType::TEXT)
            .expect("commit");
        shell.grid.sync_from_script(shell.doc.script());

        let (state, mut h) = build_shell_harness(shell, None, Vec2::new(1280.0, 800.0));
        h.run_steps(2);

        let actor_field = h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Actor");
        actor_field.click();
        h.run();

        // Ctrl+Z while Actor field is focused must run document Undo!
        h.key_press_modifiers(Modifiers::CTRL, Key::Z);
        h.run();
        assert_eq!(
            state
                .borrow()
                .0
                .doc
                .script()
                .events()
                .next()
                .unwrap()
                .text(),
            "Original",
            "Ctrl+Z in EditBox Actor field must undo document edit"
        );

        // Ctrl+Y while Actor field is focused must run document Redo!
        h.key_press_modifiers(Modifiers::CTRL, Key::Y);
        h.run();
        assert_eq!(
            state
                .borrow()
                .0
                .doc
                .script()
                .events()
                .next()
                .unwrap()
                .text(),
            "Modified",
            "Ctrl+Y in EditBox Actor field must redo document edit"
        );

        // Ctrl+Shift+V while Actor field is focused must open PasteOver!
        h.key_press_modifiers(Modifiers::CTRL | Modifiers::SHIFT, Key::V);
        h.run();
        assert_eq!(
            state.borrow().0.dialogs.open,
            Some(ActiveDialog::PasteOver),
            "Ctrl+Shift+V in EditBox Actor field must open PasteOver"
        );
        state.borrow_mut().0.dialogs.open = None;
        h.run();
    }

    // 2. Quick Filter focused -> Ctrl+H opens Find & Replace.
    {
        let mut shell = AppShell::new(make_script(&[(0, 200, "Hello")]));
        shell.grid.filter.open = true;
        let (state, mut h) = build_shell_harness(shell, None, Vec2::new(1280.0, 800.0));
        h.run_steps(2);

        // Click the Quick Filter Text input (last TextInput inside the grid pane).
        let grid_rect = state.borrow().0.last_pane_rects.grid.expect("grid rect");
        let qf_input = h
            .query_all_by_role(egui::accesskit::Role::TextInput)
            .find(|n| grid_rect.contains(n.rect().center()))
            .expect("Quick Filter TextInput inside grid pane");
        qf_input.click();
        h.run();

        h.key_press_modifiers(Modifiers::CTRL, Key::H);
        h.run();
        assert_eq!(
            state.borrow().0.dialogs.open,
            Some(ActiveDialog::FindReplace),
            "Ctrl+H while Quick Filter has focus must open Find & Replace"
        );
    }

    // 3. #S4: Alt+Shift+1 arrives on Windows as Key::Exclamationmark + physical_key Some(Key::Num1) + Text("!").
    {
        let mut shell = AppShell::new(make_script(&[(0, 200, "Main")]));
        shell.hosted_by_app_core = true;
        let (state, mut h) = build_shell_harness(shell, None, Vec2::new(1280.0, 800.0));
        h.run_steps(2);

        {
            let input = h.input_mut();
            input.events.push(Event::Key {
                key: Key::Exclamationmark,
                physical_key: Some(Key::Num1),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::ALT | Modifiers::SHIFT,
            });
            input.events.push(Event::Text("!".to_owned()));
        }
        h.run();
        let pending = state.borrow().0.pending_commands.clone();
        assert!(
            pending.iter().any(|c| c == "subtitle/second/copy_text"),
            "Alt+Shift+1 (Exclamationmark/Num1) must dispatch subtitle/second/copy_text, got: {pending:?}"
        );
    }
}

#[test]
fn w24_c3_e1_mode_b_unmapped_row_disables_editbox_and_ctrl_enter_creates_second_line() {
    let main_script = make_script(&[(100, 300, "Row 1"), (4100, 4300, "Row 2 unmapped")]);
    let sec_script = make_script(&[(100, 300, "Second Row 1")]);
    let shell = AppShell::new(main_script);
    let mut sec = SecondSubController::from_script(sec_script, None, SecondSubFormat::Ass);
    sec.mode = SecondSubMode::Editable;
    sec.edit_target = EditTarget::Second;

    let (state, mut h) = build_shell_harness(shell, Some(sec), Vec2::new(1280.0, 800.0));
    h.run_steps(2);
    assert!(!state.borrow().0.editbox.target_row_unmapped);

    // Click unmapped Row 2 in Main Grid -> target_row_unmapped must become true (disabling EditBox).
    let (grid_rect, row_h) = {
        let s = &state.borrow().0;
        (
            s.last_pane_rects.grid.expect("grid rect"),
            s.grid.row_height,
        )
    };
    let header_h = (row_h + 4.0).max(24.0);
    h.input_mut().events.push(Event::PointerMoved(egui::pos2(
        grid_rect.left() + 80.0,
        grid_rect.top() + header_h + row_h * 1.5,
    )));
    h.input_mut().events.push(Event::PointerButton {
        pos: egui::pos2(
            grid_rect.left() + 80.0,
            grid_rect.top() + header_h + row_h * 1.5,
        ),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.input_mut().events.push(Event::PointerButton {
        pos: egui::pos2(
            grid_rect.left() + 80.0,
            grid_rect.top() + header_h + row_h * 1.5,
        ),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    assert_eq!(state.borrow().0.doc.active_line(), Some(1));
    assert!(
        state.borrow().0.editbox.target_row_unmapped,
        "clicking an unmapped Main Grid row in Mode B must set editbox.target_row_unmapped = true"
    );

    // Click mapped Row 1 again -> target_row_unmapped clears, then Ctrl+Enter (commit_create_next_requested) creates a 2nd line on sec.doc.
    h.input_mut().events.push(Event::PointerMoved(egui::pos2(
        grid_rect.left() + 80.0,
        grid_rect.top() + header_h + row_h * 0.5,
    )));
    h.input_mut().events.push(Event::PointerButton {
        pos: egui::pos2(
            grid_rect.left() + 80.0,
            grid_rect.top() + header_h + row_h * 0.5,
        ),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.input_mut().events.push(Event::PointerButton {
        pos: egui::pos2(
            grid_rect.left() + 80.0,
            grid_rect.top() + header_h + row_h * 0.5,
        ),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    assert_eq!(state.borrow().0.doc.active_line(), Some(0));
    assert!(!state.borrow().0.editbox.target_row_unmapped);

    state.borrow_mut().0.editbox.commit_create_next_requested = true;
    h.run_steps(2);
    let sec_count = state
        .borrow()
        .1
        .as_ref()
        .unwrap()
        .doc
        .script()
        .events()
        .count();
    assert_eq!(
        sec_count, 2,
        "commit_create_next_requested in Mode B must insert a new line in sec.doc"
    );
}

#[test]
fn w24_h3_m1_filtered_clean_preview_and_direct_translation_assistant_guard() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let mut cmt = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "a  b");
    cmt.set_kind(EventKind::Comment);
    sec.insert_event(0, cmt);
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "keep  spaces"),
    );
    sec.insert_event(
        2,
        AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(300),
            "hidden  spaces",
        ),
    );

    let mut shell = AppShell::new(script);

    // [M1]: Direct tool/translation_assistant on Comment row 0 must be rejected!
    shell.doc.set_selection(Some(0), &[0]);
    shell.execute_command("tool/translation_assistant");
    assert_eq!(
        shell.dialogs.open, None,
        "direct tool/translation_assistant on a Comment row must not open dialog"
    );

    // [H3]: Clean Text preview must count ONLY visible rows when Quick Filter is active!
    shell.dialogs.hlouis_clean_opts.selected_only = false;
    shell.grid.filter.text = "keep".to_owned();
    shell.grid.apply_quick_filter(shell.doc.script());
    assert_eq!(shell.grid.model.visible_row_count(), 1);
    shell.execute_command("hlouis/clean_whitespace");
    assert_eq!(
        shell
            .dialogs
            .hlouis_clean_preview
            .as_ref()
            .map(|p| p.changed_count),
        Some(1),
        "Clean Text preview must be scoped to visible Quick Filter rows (1, not 3)"
    );
}

#[test]
fn w24_11_15_16_margins_persist_grid_shortcuts_palette_keyboard_and_find_next() {
    // #15: Individual Margin L / R / V persistence
    let mut settings = AppSettings::default();
    settings.interface.show_col_margins = false;
    settings.set_unknown_bool("grid_show_col_margin_l", true);
    settings.set_unknown_bool("grid_show_col_margin_r", false);
    settings.set_unknown_bool("grid_show_col_margin_v", true);
    let mut shell_m = AppShell::new(make_script(&[(0, 100, "Row")]));
    shell_m.settings = settings;
    shell_m.sync_runtime_from_prefs();
    assert!(shell_m.grid.model.columns.margin_l);
    assert!(!shell_m.grid.model.columns.margin_r);
    assert!(shell_m.grid.model.columns.margin_v);

    // #11: Grid context shortcuts match CommandRegistry (no fake Ctrl+D on Duplicate)
    let shell = AppShell::new(make_script(&[(0, 100, "foo one"), (100, 200, "foo two")]));
    let (state, mut h) = build_shell_harness(shell, None, Vec2::new(1280.0, 800.0));
    h.run_steps(2);
    {
        let s = &state.borrow().0;
        assert_eq!(s.grid.ctx_shortcuts.duplicate, "");
        assert_eq!(s.grid.ctx_shortcuts.split_before, "Ctrl+D");
        assert_eq!(s.grid.ctx_shortcuts.split_after, "Ctrl+Shift+D");
    }

    // #16: Standalone edit/find_next advances when query is non-empty!
    {
        let mut g = state.borrow_mut();
        g.0.doc.set_selection(Some(0), &[0]);
        g.0.dialogs.models.find_replace.query = "foo".to_owned();
        g.0.execute_command("edit/find_next");
        assert_eq!(
            g.0.doc.active_line(),
            Some(1),
            "standalone edit/find_next must advance to matching row 1"
        );
        assert_eq!(g.0.dialogs.open, None);
    }

    // #16: Command Palette clears stale query on re-open and supports Down + Enter!
    {
        let mut g = state.borrow_mut();
        g.0.command_palette_query = "stale query".to_owned();
        g.0.execute_command("app/command_palette");
        assert!(
            g.0.command_palette_query.is_empty(),
            "reopening Command Palette must clear stale query"
        );
        g.0.command_palette_query = "app/about".to_owned();
    }
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(2);
    assert_eq!(
        state.borrow().0.dialogs.open,
        Some(ActiveDialog::About),
        "pressing Enter in Command Palette search must execute selected command"
    );
}

#[test]
fn w24_l1_l2_s6_vi_tone_mode_undo_localization_and_dynamic_menu_widths() {
    let mut shell = AppShell::new(make_script(&[(0, 200, "hoà bình")]));
    shell.set_locale(Locale::Vi);

    // #L1: Tone normalization mode localized in VI ("truyền thống", not "traditional")
    let changed = shell.normalize_tone_marks_command(false);
    assert_eq!(changed, 1);
    assert!(
        !shell.status_message.contains("traditional") && !shell.status_message.contains("modern"),
        "VI tone normalization status leaked English mode: {:?}",
        shell.status_message
    );
    assert!(
        shell.status_message.contains("truyền thống") || shell.status_message.contains("hiện đại"),
        "VI tone normalization status must use localized tone style: {:?}",
        shell.status_message
    );

    // #L1 + #L2: VI Edit menu Undo label is localized AND not truncated with ellipsis
    let (state, mut h) = build_shell_harness(shell, None, Vec2::new(1280.0, 800.0));
    h.run_steps(2);

    h.query_all_by_label("Chỉnh sửa")
        .next()
        .expect("Chỉnh sửa")
        .click();
    h.run();
    assert!(
        h.query_by_label("Hoàn tác chuẩn hóa dấu thanh").is_some(),
        "VI Edit menu Undo label must localize history description"
    );
    assert!(
        h.query_by_label("Hoàn tác chuẩn hóa dấu thanh (Ctrl+Z)")
            .is_some(),
        "VI Toolbar Undo tooltip must localize history description"
    );
    h.key_press(Key::Escape);
    h.run();

    // [L2] / #S6: VI Second Subtitles Tools submenu must be wide enough for all 5 items (no clip)
    h.get_by_label("Phụ đề").click();
    h.run();
    h.get_by_label("Tác vụ phụ đề phụ").hover();
    h.run();
    let item_rect = h.get_by_label("Áp dụng giờ phụ đề phụ cho chính").rect();
    assert!(
        item_rect.width() >= 325.0,
        "VI Tác vụ phụ đề phụ submenu too narrow ({}px), will truncate items",
        item_rect.width()
    );

    // Fix 1 (#S6/#N8): All 11 ui-editbox commit descriptions must localize cleanly in VI.
    let vi_cat = i18n_catalog::Catalog::for_locale(Locale::Vi);
    for (raw, expected) in [
        ("bold", "in đậm"),
        ("italic", "in nghiêng"),
        ("underline", "gạch chân"),
        ("strikeout", "gạch ngang"),
        ("colour", "chọn màu"),
        ("spell replace", "sửa chính tả"),
        ("cut", "cắt văn bản"),
        ("paste", "dán văn bản"),
        ("commit editbox", "chỉnh sửa"),
        ("hard space", "chèn khoảng trắng cứng"),
        ("shift enter", "xuống dòng"),
    ] {
        let got = ui_shell::localize_undo_description(raw, &vi_cat);
        assert_eq!(
            got.as_ref(),
            expected,
            "VI localize_undo_description({raw:?}) mismatch"
        );
    }
    let _ = state;
}

#[test]
fn w24_closeout_auto01_karaoke_draft_blocks_all_automation_commands() {
    let mut shell = AppShell::new(make_script(&[(100, 400, r"{\b1}Xin chao the gioi")]));
    shell.audio.karaoke_mode = true;
    shell.audio.auto_commit = false;
    let ev = shell.doc.script().events().next().expect("ev").clone();
    let mut kara = ui_audio::KaraokeTimingController::from_event_with_text(0, &ev, ev.text());
    kara.split_at(0, 3).expect("split_at");
    assert!(kara.is_dirty());
    assert_eq!(kara.syllable_count(), 2);
    shell.karaoke = Some(kara);

    // Standalone AppShell execution of `automation/strip_tags`, `automation/clean_tags`,
    // `automation/auto_leadin`, and `automation/template_doctor` Fix All Safe must refuse
    // and keep the dirty 2-syllable karaoke draft intact!
    for cmd in [
        "automation/strip_tags",
        "automation/clean_tags",
        "automation/auto_leadin",
        "automation/select_overlaps",
    ] {
        shell.pending_error = None;
        shell.execute_command(cmd);
        assert!(
            shell.pending_error.is_some(),
            "BUG 2: `{cmd}` must reject when karaoke draft is uncommitted"
        );
        assert_eq!(
            shell.doc.script().events().next().unwrap().text(),
            r"{\b1}Xin chao the gioi",
            "BUG 2: `{cmd}` mutated script while karaoke draft was dirty"
        );
    }

    let (state, mut h) = build_shell_harness(shell, None, Vec2::new(1280.0, 800.0));
    h.run_steps(2);
    let g = state.borrow();
    let k = g.0.karaoke.as_ref().expect("karaoke controller");
    assert!(
        k.is_dirty() && k.syllable_count() == 2,
        "BUG 2: dirty 2-syllable karaoke draft must survive across UI frames"
    );
}

#[test]
fn w24_closeout_editbox_field_focus_blocks_biu_and_karaoke_split() {
    let shell = AppShell::new(make_script(&[(0, 200, r"{\k80}Mot{\k120}Hai")]));
    let (state, mut h) = build_shell_harness(shell, None, Vec2::new(1280.0, 800.0));
    h.run_steps(2);

    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Actor")
        .click();
    h.run();
    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Actor")
        .type_text("Alice");
    h.run();

    // Pressing Ctrl+B, Ctrl+U, and Ctrl+Shift+K while focused in Actor must NOT inject
    // `\b1`/`\u1` into dialogue text or split the dialogue line into 2 rows!
    h.key_press_modifiers(Modifiers::CTRL, Key::B);
    h.run();
    h.key_press_modifiers(Modifiers::CTRL, Key::U);
    h.run();
    h.key_press_modifiers(Modifiers::CTRL | Modifiers::SHIFT, Key::K);
    h.run();

    let g = state.borrow();
    let evs: Vec<_> = g.0.doc.script().events().collect();
    assert_eq!(
        evs.len(),
        1,
        "BUG 3: Ctrl+Shift+K while focused in Actor field must NOT split dialogue line by karaoke"
    );
    assert_eq!(
        evs[0].text(),
        r"{\k80}Mot{\k120}Hai",
        "BUG 3: Ctrl+B / Ctrl+U while focused in Actor field must NOT inject override tags into dialogue text"
    );
}

#[test]
fn w24_closeout_zero_filter_blocks_normalize_tone_marks() {
    let mut shell = AppShell::new(make_script(&[(100, 250, "hoà bình thuỷ sản")]));
    shell.grid.filter.open = true;
    shell.grid.filter.text = "ZZZ_NO_MATCH".to_owned();
    shell.grid.apply_quick_filter(shell.doc.script());
    shell.prune_and_sync_selection_to_visible();
    assert!(shell.is_filtered_empty());

    shell.status_message.clear();
    shell.execute_command("edit/normalize_tone_marks");
    assert_eq!(
        shell.doc.script().events().next().unwrap().text(),
        "hoà bình thuỷ sản",
        "BUG 4A: edit/normalize_tone_marks must not mutate hidden rows when Quick Filter shows 0 rows"
    );
    assert!(
        shell.status_message.contains("Quick Filter")
            || shell.status_message.contains("No visible"),
        "BUG 4A: edit/normalize_tone_marks on 0-row filter must report filter-empty status, got: {:?}",
        shell.status_message
    );
}

#[test]
fn w24_closeout_mode_b_commit_advance_at_last_line_never_orphans_and_undo_i18n_complete() {
    // BUG 5A: When main.doc and sec.doc both have 2 mapped lines and the user is on the LAST
    // Main Grid row (Row 2, index 1), clicking `[✓]` / pressing Enter in Mode B must NOT append
    // an unmapped orphan 3rd line to `sec.doc`.
    let main_script = make_script(&[(100, 300, "Main 1"), (300, 500, "Main 2")]);
    let sec_script = make_script(&[(100, 300, "Sec 1"), (300, 500, "Sec 2")]);
    let mut shell = AppShell::new(main_script);
    shell.doc.set_selection(Some(1), &[1]);
    shell.grid.model.set_selection(Some(1), &[1]);
    let mut sec = SecondSubController::from_script(sec_script, None, SecondSubFormat::Ass);
    sec.mode = SecondSubMode::Editable;
    sec.edit_target = EditTarget::Second;
    sec.doc.set_selection(Some(1), &[1]);

    let (state, mut h) = build_shell_harness(shell, Some(sec), Vec2::new(1280.0, 800.0));
    h.run_steps(2);

    // Simulate `[✓]` / Enter on the last row (`commit_create_next_requested = true` at last line).
    state.borrow_mut().0.editbox.commit_create_next_requested = true;
    h.run_steps(2);

    {
        let g = state.borrow();
        let sec_ref = g.1.as_ref().expect("sec");
        assert_eq!(
            sec_ref.doc.script().events().count(),
            2,
            "BUG 5A: Mode B commit-advance on the last Main Grid row must not append an orphan 3rd line to sec.doc"
        );
        assert_eq!(sec_ref.doc.active_line(), Some(1));
    }

    // BUG 5B: All 20+ previously missing Undo descriptions must localize to Vietnamese without raw English leaks.
    let vi_cat = i18n_catalog::Catalog::for_locale(Locale::Vi);
    let en_cat = i18n_catalog::Catalog::for_locale(Locale::En);
    for raw in [
        "visual position",
        "visual move mode",
        "visual drag",
        "visual origin",
        "visual rotate Z",
        "visual rotate X/Y",
        "visual scale",
        "visual rect clip",
        "visual inverse rect clip",
        "visual vector clip",
        "visual inverse vector clip",
        "visual multi-line edit",
        "visual move times",
        "visual perspective",
        "shift times (frames)",
        "Adjust second subtitle timing",
        "apply style editor",
        "mark template",
        "split line (estimate times)",
        "split line (preserve times)",
        "Automation: Clean Tags",
    ] {
        let vi = ui_shell::localize_undo_description(raw, &vi_cat);
        let en = ui_shell::localize_undo_description(raw, &en_cat);
        assert_ne!(
            vi.as_ref(),
            raw,
            "BUG 5B: `{raw}` leaked raw English into Vietnamese Undo label"
        );
        assert!(
            !en.is_empty(),
            "EN Undo label for `{raw}` must not be empty"
        );
    }
}
