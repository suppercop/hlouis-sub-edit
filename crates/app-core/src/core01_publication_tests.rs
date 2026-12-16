//! Deterministic Windows same-directory publication races using only synthetic fixtures.
use super::*;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;

type Callback = Box<dyn FnOnce(&Path)>;

thread_local! {
    static AFTER_SAVE_RESERVATION: RefCell<Option<Callback>> = RefCell::new(None);
}

pub(super) fn after_save_reservation(dest: &Path) {
    // Drop the borrow before invoking the probe; this is compiled only for this test target.
    let action = AFTER_SAVE_RESERVATION.with_borrow_mut(Option::take);
    if let Some(action) = action {
        action(dest);
    }
}

fn script_with_text(text: &str) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::ZERO,
            ass_core::AssTime::from_cs(200),
            text,
        ));
    script
}

fn test_editor(root: &Path, text: &str) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(script_with_text(text));
    app.shell.set_locale(i18n_catalog::Locale::En);
    app.shell.settings.paths.autosave_dir = root.join("fake-autosave").display().to_string();
    app.apply_settings_to_shell();
    app
}

fn child_publish(root: &Path, dest: &Path, kind: &str) {
    let profile = root.join("separate-child-profile");
    std::fs::create_dir(&profile).expect("isolated profile");
    let output = Command::new(std::env::current_exe().expect("this exact test binary"))
        .args([
            "--exact",
            "core01_publication_tests::w23_core01_causal_winner_child",
            "--nocapture",
        ])
        .env("HLOUIS_CORE01_CAUSAL_DEST", dest)
        .env("HLOUIS_CORE01_CAUSAL_KIND", kind)
        .env("APPDATA", &profile)
        .env("LOCALAPPDATA", &profile)
        .env("TEMP", &profile)
        .env("TMP", &profile)
        .output()
        .expect("launch real writer process");
    assert!(
        output.status.success(),
        "child {kind} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn w23_core01_causal_winner_child() {
    let Some(path) = std::env::var_os("HLOUIS_CORE01_CAUSAL_DEST") else {
        return;
    };
    let dest = PathBuf::from(path);
    let profile = PathBuf::from(std::env::var_os("APPDATA").expect("fake profile"));
    let kind = std::env::var("HLOUIS_CORE01_CAUSAL_KIND").expect("fixture writer kind");
    match kind.as_str() {
        "save" => {
            let mut app = test_editor(&profile, "Child Save winner");
            app.save_as(&dest).expect("publish proven-absent Save As");
        }
        "export" => {
            let format = match dest.extension().and_then(std::ffi::OsStr::to_str) {
                Some("srt") => ui_dialogs_extra::ExportFormat::Srt,
                _ => ui_dialogs_extra::ExportFormat::Ass,
            };
            let opts = ui_dialogs_extra::ExportOptions {
                format,
                ..Default::default()
            };
            ui_dialogs_extra::export_script_to_path(
                &script_with_text("Child Export winner"),
                &opts,
                &dest,
            )
            .expect("publish new Export even with the parent holding its Save lock");
        }
        _ => panic!("unexpected synthetic child route"),
    }
}

#[derive(Clone, Copy)]
enum ManualRoute {
    Main,
    Generic,
    Second,
}

impl ManualRoute {
    fn run(self, app: &mut EditorApp, dest: &Path) -> Result<(), AppError> {
        match self {
            Self::Main => app.save_as(dest),
            Self::Generic => {
                file_menu::save_subtitle_any_format_for(app, dest, "UTF-8", false, None)
            }
            Self::Second => app.save_second_subtitle_as(dest),
        }
    }
}

#[test]
fn w23_core01_real_export_after_save_absence_check_cannot_be_clobbered_by_any_save_route() {
    for route in [ManualRoute::Main, ManualRoute::Generic, ManualRoute::Second] {
        let fixture = tempfile::tempdir().expect("mixed save/Export fixture");
        let root = fixture.path().to_path_buf();
        let dest = root.join(match route {
            ManualRoute::Main => "destination-main.ass",
            ManualRoute::Generic => "destination-generic.srt",
            ManualRoute::Second => "destination-second.ass",
        });
        let mut app = test_editor(&root, "Unpublished Main");
        let second_src = root.join("original-second.ass");
        if matches!(route, ManualRoute::Second) {
            std::fs::write(
                &second_src,
                ass_core::serialize_ass_bytes(&script_with_text("Original second")),
            )
            .expect("Second seed");
            app.open_second_subtitle(&second_src).expect("open Second");
            app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
            app.second_sub
                .as_mut()
                .expect("Second state")
                .doc
                .amend_text(0, "edit fixture", "Unpublished Second")
                .expect("edit Second");
        } else {
            app.shell
                .doc
                .amend_text(0, "edit fixture", "Unpublished Main")
                .expect("edit Main");
        }
        AFTER_SAVE_RESERVATION.with_borrow_mut(|hook| {
            let path = dest.clone();
            let base = root.clone();
            *hook = Some(Box::new(move |observed| {
                assert_eq!(observed, path);
                assert!(
                    !observed.exists(),
                    "Save confirmed absence under its reservation"
                );
                child_publish(&base, observed, "export");
            }));
        });
        let err = route
            .run(&mut app, &dest)
            .expect_err("Save must not replace new Export");
        let expected = app
            .shell
            .catalog
            .get("save-document-changed")
            .expect("unchanged Save message");
        assert!(err.to_string().contains(expected), "{err}");
        let content = std::fs::read_to_string(&dest).expect("winner exists");
        assert!(content.contains("Child Export winner") && !content.contains("Unpublished"));
        if matches!(route, ManualRoute::Second) {
            let second = app.second_sub.as_ref().expect("Second stays open");
            assert!(second.doc.is_dirty());
            assert_eq!(second.path.as_deref(), Some(second_src.as_path()));
        } else {
            assert!(app.shell.doc.is_dirty() && app.current_path.is_none());
        }
    }
}

#[test]
fn w23_core01_new_export_after_observed_absence_cannot_clobber_real_save_first() {
    use ui_dialogs_extra::{ExportAutomationFilterEntry, ExportDialogState, ExportFilterRunners};

    let fixture = tempfile::tempdir().expect("mixed Save-first fixture");
    let dest = fixture.path().join("destination.ass");
    let mut export = ExportDialogState::default();
    export.automation_filters.push(ExportAutomationFilterEntry {
        id: "causal-save".into(),
        name: "Synthetic causal barrier".into(),
        description: String::new(),
        priority: 1,
        enabled: true,
    });
    let cat = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
    let mut run = |_: &str, _: &mut ScriptFile| {
        assert!(!dest.exists(), "Export just observed absence");
        child_publish(fixture.path(), &dest, "save");
        Ok(())
    };
    let err = export
        .execute_export_with_runners(
            &script_with_text("Unpublished Export"),
            &dest,
            None,
            &cat,
            ExportFilterRunners {
                run_automation_filter: Some(&mut run),
                ..Default::default()
            },
        )
        .expect_err("Export must not replace Save As winner");
    assert_eq!(Some(err.as_str()), cat.get("export-destination-changed"));
    let content = std::fs::read_to_string(&dest).expect("Save winner exists");
    assert!(content.contains("Child Save winner") && !content.contains("Unpublished Export"));
}
