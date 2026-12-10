//! Complete Aegisub 3.5.1 Styles Manager, `.sty` Style Storage, Import-from-Script, and
//! Full Style Editor UI (`egui 0.37`) with live RGBA preview through [`StylePreviewTarget`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod editor;
pub(crate) mod hud;
pub mod manager;
pub mod preview;

pub use editor::{
    ENCODING_PRESETS, StyleEditTarget, StyleEditorAction, StyleEditorState, show_style_editor,
};
pub use manager::{
    PendingDeleteConfirm, ScriptImportPanel, StyleManagerState, StyleManagerUiAction,
    move_script_style, show_styles_manager,
};
pub use preview::{
    PreviewBackdrop, StylePreviewCache, StylePreviewTarget, build_preview_script,
    build_preview_script_for_res, build_preview_script_with_fonts,
};

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssStyle, ScriptFile};
    use egui::Vec2;
    use egui_kittest::Harness;
    use i18n_catalog::{Catalog, Locale};
    use std::cell::Cell;
    use std::rc::Rc;
    use style_editor::BorderStyle;
    use styles_catalog::{ConflictPolicy, list_catalogs, load_catalog};
    use tempfile::tempdir;
    use theme::{BaseTheme, ThemeSpec};
    use ui_theme::{FontConfig, ThemeController};

    struct MockPreviewRenderer {
        calls: Rc<Cell<u32>>,
    }

    impl StylePreviewTarget for MockPreviewRenderer {
        fn render_preview(
            &self,
            script: &ScriptFile,
            _time_ms: i64,
            width: u32,
            height: u32,
            frame_rgba: &mut [u8],
        ) {
            self.calls.set(self.calls.get() + 1);
            let has_event = script.events().next().is_some();
            if has_event && width >= 10 && height >= 10 {
                for y in 2..8usize {
                    for x in 2..12usize {
                        let off = (y * width as usize + x) * 4;
                        if off + 3 < frame_rgba.len() {
                            frame_rgba[off] = 240;
                            frame_rgba[off + 1] = 180;
                            frame_rgba[off + 2] = 60;
                            frame_rgba[off + 3] = 255;
                        }
                    }
                }
            }
        }
    }

    fn sample_script() -> ScriptFile {
        ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Sign,Noto Sans,42,&H00FFE080,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,4,2,1,8,10,10,10,-1\n\
             Style: Romaji,Arial,40,&H00FFFFFF,&H0000FFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello {\\rSign}Tiếng Việt\n\
             Dialogue: 0,0:00:04.00,0:00:06.00,Sign,,0,0,0,,Top sign\n",
        )
        .value
    }

    #[test]
    fn style_storage_disk_persistence_reorder_top_bottom_and_import() {
        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().join("catalog");
        let mut mgr = StyleManagerState::with_storage_dir(storage_dir.clone());
        // Regression: unsafe catalog names with path separators / traversal must be rejected.
        assert!(!mgr.create_catalog("../escape"));
        assert!(!mgr.create_catalog("sub/dir"));
        assert!(mgr.create_catalog("AnimeOP"));
        assert_eq!(
            list_catalogs(&storage_dir).expect("list"),
            vec!["AnimeOP".to_owned()]
        );

        let mut script = sample_script();
        if let Some(cat) = mgr.active_catalog_mut() {
            let copied = cat.copy_from_script(&script, None, ConflictPolicy::Overwrite);
            assert_eq!(copied, 3);
        }
        mgr.persist_active_catalog();

        // Test Move to Top & Move to Bottom on Storage
        assert!(mgr.move_storage_style(2, 0));
        assert_eq!(
            mgr.active_catalog_ref().expect("cat").styles[0].name(),
            "Romaji"
        );
        assert!(mgr.move_storage_style(0, 2));
        assert_eq!(
            mgr.active_catalog_ref().expect("cat").styles[2].name(),
            "Romaji"
        );

        let reloaded = load_catalog(&storage_dir, "AnimeOP").expect("reload");
        assert_eq!(reloaded.styles.len(), 3);

        // Test Move to Top & Move to Bottom on Current Script
        let to_top = move_script_style(&script, 2, 0).expect("move to top");
        to_top.apply(&mut script).expect("apply move to top");
        let names_top: Vec<&str> = script.styles().map(AssStyle::name).collect();
        assert_eq!(names_top, vec!["Romaji", "Default", "Sign"]);

        let to_bottom = move_script_style(&script, 0, 2).expect("move to bottom");
        to_bottom.apply(&mut script).expect("apply move to bottom");
        let names_bot: Vec<&str> = script.styles().map(AssStyle::name).collect();
        assert_eq!(names_bot, vec!["Default", "Sign", "Romaji"]);

        // Regression: moving duplicate-named styles with different fonts must still emit edits.
        let mut dup_script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Dup,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Dup,Tahoma,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let swap_dup = move_script_style(&dup_script, 1, 0).expect("swap duplicate-named styles");
        swap_dup.apply(&mut dup_script).expect("apply swap");
        assert_eq!(
            dup_script.styles().next().expect("st0").fontname(),
            "Tahoma"
        );

        // Write an external .ass script and import its styles into `script`.
        let ext_path = dir.path().join("other.ass");
        std::fs::write(
            &ext_path,
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: KaraokeRomaji,Arial,44,&H00FFFFFF,&H0000FFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\nStyle: Default,Tahoma,50,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .expect("write other.ass");

        let count = mgr.load_import_script_file(&ext_path).expect("load import");
        assert_eq!(count, 2);
        mgr.conflict_policy = ConflictPolicy::RenameWithSuffix;
        let act = mgr.build_import_command(&script).expect("import command");
        if let StyleManagerUiAction::CommitScriptEdit { command, .. } = act {
            command.apply(&mut script).expect("apply import");
        } else {
            panic!("expected CommitScriptEdit");
        }
        let names: Vec<&str> = script.styles().map(AssStyle::name).collect();
        assert!(names.contains(&"KaraokeRomaji"));
        assert!(names.contains(&"Default (1)"));

        // Regression: importing styles from a non-UTF-8 (Shift-JIS) .ass file succeeds.
        let sjis_path = dir.path().join("sjis.ass");
        let mut sjis_bytes = b"[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: ".to_vec();
        sjis_bytes.extend_from_slice(&[0x82, 0xB1, 0x82, 0xF1, 0x82, 0xC9, 0x82, 0xBF, 0x82, 0xCD]);
        sjis_bytes.extend_from_slice(
            b",Arial,44,&H00FFFFFF,&H0000FFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n",
        );
        std::fs::write(&sjis_path, sjis_bytes).expect("write sjis.ass");
        let sjis_count = mgr
            .load_import_script_file(&sjis_path)
            .expect("load sjis import");
        assert_eq!(sjis_count, 1);
        assert_eq!(mgr.import_panel.loaded_styles[0].name(), "こんにちは");
    }

    #[test]
    fn style_editor_border_style_4_encoding_minus_1_and_rename_propagation() {
        let mut script = sample_script();
        let mut editor = StyleEditorState::default();
        editor.load_from_script(&script, Some("Sign"), true);
        assert_eq!(editor.draft.border_style, BorderStyle::ShadowBox);
        assert_eq!(editor.draft.encoding, -1);

        editor.draft.name = "MainSign".to_owned();
        editor.draft.fontsize = 52.0;
        editor.propagate_rename = true;

        let act = editor.build_commit_action(&script, true);
        if let StyleEditorAction::CommitScriptEdit { command, .. } = act {
            command.apply(&mut script).expect("apply edit");
        } else {
            panic!("expected CommitScriptEdit");
        }

        assert!(script.styles().any(|s| s.name() == "MainSign"));
        let ev0 = script.events().next().expect("ev0");
        assert_eq!(ev0.text(), r"Hello {\rMainSign}Tiếng Việt");
        let ev1 = script.events().nth(1).expect("ev1");
        assert_eq!(ev1.style(), "MainSign");
    }

    #[test]
    fn kittest_styles_manager_and_editor_render_100_and_200_dpi_all_themes_with_live_preview() {
        let script = sample_script();
        let catalog = Catalog::for_locale(Locale::En);
        let fonts = vec!["Arial".to_owned(), "Noto Sans".to_owned()];
        let configs: &[(&str, Vec2, f32)] = &[
            ("100dpi", Vec2::new(720.0, 560.0), 1.0),
            ("200dpi", Vec2::new(720.0, 560.0), 2.0),
        ];
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 65,
            },
        ];

        for &(_dpi_label, size, ppp) in configs {
            for spec in themes {
                // 1. Render Styles Manager (including headless import fallback & Top/Up/Down/Bottom icons)
                let mut mgr_state = StyleManagerState::new_in_memory();
                mgr_state.headless_import_fallback = true;
                mgr_state.import_panel.open = true;
                let script_c = script.clone();
                let catalog_c = catalog.clone();
                let theme_ctrl = ThemeController::new(spec, FontConfig::default());
                let mut installed = false;
                let mut harness = Harness::builder()
                    .with_size(size)
                    .with_pixels_per_point(ppp)
                    .with_accessibility_check(false)
                    .build_ui(move |ui| {
                        if !installed {
                            theme_ctrl.install_fonts(ui.ctx());
                            theme_ctrl.apply_style(ui.ctx());
                            installed = true;
                        }
                        let _ = show_styles_manager(ui, &mut mgr_state, &script_c, &catalog_c);
                    });
                harness.run();

                // 2. Render Style Editor with live preview through StylePreviewTarget
                let mut ed_state = StyleEditorState::default();
                ed_state.load_from_script(&script, Some("Sign"), true);
                let calls = Rc::new(Cell::new(0u32));
                let calls_check = calls.clone();
                let mock_renderer = MockPreviewRenderer { calls };
                let script_c2 = script.clone();
                let catalog_c2 = catalog.clone();
                let fonts_c = fonts.clone();
                let theme_ctrl2 = ThemeController::new(spec, FontConfig::default());
                let mut installed2 = false;
                let mut harness2 = Harness::builder()
                    .with_size(size)
                    .with_pixels_per_point(ppp)
                    .with_accessibility_check(false)
                    .build_ui(move |ui| {
                        if !installed2 {
                            theme_ctrl2.install_fonts(ui.ctx());
                            theme_ctrl2.apply_style(ui.ctx());
                            installed2 = true;
                        }
                        let pal = theme_ctrl2.palette().clone();
                        let _ = show_style_editor(
                            ui,
                            &mut ed_state,
                            &script_c2,
                            &fonts_c,
                            Some(&mock_renderer),
                            &pal,
                            &catalog_c2,
                        );
                    });
                harness2.run();
                assert_eq!(calls_check.get(), 1);
                harness2.step();
                assert_eq!(calls_check.get(), 1);
            }
        }
    }

    #[test]
    fn second_sub_target_selector_and_copy_style_to_other() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;

        let script = sample_script();
        let catalog = Catalog::for_locale(Locale::En);

        // 1. When second_sub_available == false, target_second_sub is forced false and controls are hidden.
        let target_after = Rc::new(Cell::new(true));
        let target_after_c = target_after.clone();
        let mut hidden_state = StyleManagerState::new_in_memory();
        hidden_state.second_sub_available = false;
        hidden_state.target_second_sub = true;
        let script_c = script.clone();
        let catalog_c = catalog.clone();
        let mut hidden_harness = Harness::builder()
            .with_size(Vec2::new(720.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_styles_manager(ui, &mut hidden_state, &script_c, &catalog_c);
                target_after_c.set(hidden_state.target_second_sub);
            });
        hidden_harness.run();
        assert!(!target_after.get());
        assert!(hidden_harness.query_by_label("Second").is_none());
        assert!(
            hidden_harness
                .query_by_label("Copy style to the other subtitle")
                .is_none()
        );

        // 2. When second_sub_available == true, selector toggles target & resets selection,
        //    and CopyStyleToOther emits with the opposite target.
        let shared_state = Rc::new(RefCell::new({
            let mut st = StyleManagerState::new_in_memory();
            st.second_sub_available = true;
            st.target_second_sub = false;
            st.selected_script = Some(0);
            st
        }));
        let actions: Rc<RefCell<Vec<StyleManagerUiAction>>> = Rc::new(RefCell::new(Vec::new()));
        let state_ui = shared_state.clone();
        let actions_ui = actions.clone();
        let script_c2 = script.clone();
        let catalog_c2 = catalog.clone();
        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut st = state_ui.borrow_mut();
                let act = show_styles_manager(ui, &mut st, &script_c2, &catalog_c2);
                if !matches!(act, StyleManagerUiAction::None) {
                    actions_ui.borrow_mut().push(act);
                }
            });
        harness.run();

        // Copy from Main -> Second (to_second = true).
        harness
            .get_by_label("Copy style to the other subtitle")
            .click();
        harness.run();
        {
            let acts = actions.borrow();
            assert_eq!(acts.len(), 1);
            match &acts[0] {
                StyleManagerUiAction::CopyStyleToOther { style, to_second } => {
                    assert_eq!(style.name(), "Default");
                    assert!(*to_second);
                }
                other => panic!("expected CopyStyleToOther, got {other:?}"),
            }
        }

        // Switch target to Second -> target_second_sub becomes true and selected_script resets to None.
        harness.get_by_label("Second").click();
        harness.run();
        assert!(shared_state.borrow().target_second_sub);
        assert_eq!(shared_state.borrow().selected_script, None);

        // Select style index 1 ("Sign") and copy from Second -> Main (to_second = false).
        shared_state.borrow_mut().selected_script = Some(1);
        harness.run();
        harness
            .get_by_label("Copy style to the other subtitle")
            .click();
        harness.run();
        {
            let acts = actions.borrow();
            assert_eq!(acts.len(), 2);
            match &acts[1] {
                StyleManagerUiAction::CopyStyleToOther { style, to_second } => {
                    assert_eq!(style.name(), "Sign");
                    assert!(!*to_second);
                }
                other => panic!("expected CopyStyleToOther, got {other:?}"),
            }
        }

        // Switch back to Main -> target_second_sub becomes false and selected_script resets to None.
        harness.get_by_label("Main").click();
        harness.run();
        assert!(!shared_state.borrow().target_second_sub);
        assert_eq!(shared_state.borrow().selected_script, None);
    }
}
