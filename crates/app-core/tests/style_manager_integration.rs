//! Integration tests for Patch 68a: Styles Manager, Style Storage, Import from Script, and
//! Full Style Editor with live preview through [`app_core::media::SubtitleRenderer`].

use app_core::media::{SubtitleBBox, SubtitleRenderer};
use app_core::{EditorApp, build_demo_script};
use ass_core::ScriptFile;
use egui::Vec2;
use egui_kittest::Harness;
use playback::Clock;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use style_editor::BorderStyle;
use styles_catalog::ConflictPolicy;
use tempfile::tempdir;
use theme::{BaseTheme, ThemeSpec};
use ui_dialogs::ActiveDialog;
use ui_style_manager::{StyleEditorAction, StyleManagerUiAction};

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct CountingRenderer {
    calls: Arc<AtomicUsize>,
}

impl SubtitleRenderer for CountingRenderer {
    fn render_over_frame(
        &self,
        script: &ScriptFile,
        _time_ms: i64,
        width: u32,
        height: u32,
        frame_rgba: &mut [u8],
    ) -> Vec<SubtitleBBox> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if script.events().next().is_some() && width >= 16 && height >= 16 {
            for y in 0..8usize {
                for x in 0..16usize {
                    let off = (y * width as usize + x) * 4;
                    if off + 3 < frame_rgba.len() {
                        frame_rgba[off] = 250;
                        frame_rgba[off + 1] = 200;
                        frame_rgba[off + 2] = 40;
                        frame_rgba[off + 3] = 255;
                    }
                }
            }
        }
        Vec::new()
    }
}

#[test]
fn style_editor_live_preview_uses_subtitle_renderer_trait_in_editor_app() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut app = EditorApp::new(build_demo_script(12));
    app.renderer = Box::new(CountingRenderer {
        calls: calls.clone(),
    });
    app.execute_command("tool/style_editor")
        .expect("open style editor");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::StyleEditor));
    assert_ne!(app.shell.available_fonts.len(), 0);

    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            app.show(ui, &ZeroClock);
        });
    harness.run();
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "Style Editor preview must invoke EditorApp::renderer (SubtitleRenderer)"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn style_manager_storage_import_edit_rename_and_undo_end_to_end() {
    let dir = tempdir().expect("tempdir");
    let mut app = EditorApp::new(build_demo_script(10));
    app.shell.style_manager =
        ui_style_manager::StyleManagerState::with_storage_dir(dir.path().join("styles"));

    // 1. Open Styles Manager via command
    app.execute_command("tool/styles_manager")
        .expect("open styles manager");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::StyleManager));

    // 2. Import from another .ass script
    let other_ass = dir.path().join("external.ass");
    std::fs::write(
        &other_ass,
        "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: ImportedED,Noto Sans,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,4,2,1,2,10,10,10,-1\n",
    )
    .expect("write external.ass");

    let count = app
        .shell
        .style_manager
        .load_import_script_file(&other_ass)
        .expect("load import");
    assert_eq!(count, 1);
    app.shell.style_manager.conflict_policy = ConflictPolicy::RenameWithSuffix;
    if let Some(StyleManagerUiAction::CommitScriptEdit {
        description,
        command,
    }) = app
        .shell
        .style_manager
        .build_import_command(app.shell.doc.script())
    {
        app.shell
            .doc
            .commit(description, command, document::CommitType::STYLES)
            .expect("commit import");
        app.sync_ui_from_doc();
    } else {
        panic!("expected CommitScriptEdit");
    }
    assert!(
        app.shell
            .doc
            .script()
            .styles()
            .any(|s| s.name() == "ImportedED")
    );

    // 3. Edit ImportedED (BorderStyle 4 + encoding -1 + rename) and undo/redo
    app.shell
        .style_editor
        .load_from_script(app.shell.doc.script(), Some("ImportedED"), true);
    assert_eq!(
        app.shell.style_editor.draft.border_style,
        BorderStyle::ShadowBox
    );
    assert_eq!(app.shell.style_editor.draft.encoding, -1);
    app.shell.style_editor.draft.name = "EndingMain".to_owned();
    if let StyleEditorAction::CommitScriptEdit {
        description,
        command,
        ..
    } = app
        .shell
        .style_editor
        .build_commit_action(app.shell.doc.script(), true)
    {
        app.shell
            .doc
            .commit(description, command, document::CommitType::STYLES)
            .expect("commit edit");
        app.sync_ui_from_doc();
    } else {
        panic!("expected CommitScriptEdit");
    }
    assert!(
        app.shell
            .doc
            .script()
            .styles()
            .any(|s| s.name() == "EndingMain")
    );

    // Undo restores ImportedED
    app.execute_command("edit/undo").expect("undo");
    assert!(
        app.shell
            .doc
            .script()
            .styles()
            .any(|s| s.name() == "ImportedED")
    );
    assert!(
        !app.shell
            .doc
            .script()
            .styles()
            .any(|s| s.name() == "EndingMain")
    );

    // 4. Verify rendering at 100% and 200% DPI in all 3 themes
    for (size, ppp) in [
        (Vec2::new(1280.0, 800.0), 1.0f32),
        (Vec2::new(1440.0, 900.0), 2.0f32),
    ] {
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 65,
            },
        ] {
            let mut app_ui = EditorApp::new(build_demo_script(8));
            app_ui.shell.set_theme(spec);
            app_ui
                .execute_command("tool/styles_manager")
                .expect("open mgr");
            let mut h = Harness::builder()
                .with_size(size)
                .with_pixels_per_point(ppp)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    app_ui.show(ui, &ZeroClock);
                });
            h.run();
        }
    }
}
