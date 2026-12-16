//! Deterministic Windows same-directory publication races using only synthetic fixtures.
use super::*;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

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

fn child_publish(root: &Path, dest: &Path, kind: &str) -> Vec<u8> {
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
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child {kind} did not publish:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(dest).expect("child published winner")
}

#[derive(Clone, Copy, Debug)]
enum ManualRoute {
    MainAss,
    MainGeneric,
    SecondAss,
    SecondEncodedAss,
    SecondGeneric,
}

impl ManualRoute {
    const ALL: [Self; 5] = [
        Self::MainAss,
        Self::MainGeneric,
        Self::SecondAss,
        Self::SecondEncodedAss,
        Self::SecondGeneric,
    ];

    fn tag(self) -> &'static str {
        match self {
            Self::MainAss => "save-main-ass",
            Self::MainGeneric => "save-main-generic",
            Self::SecondAss => "save-second-ass",
            Self::SecondEncodedAss => "save-second-encoded-ass",
            Self::SecondGeneric => "save-second-generic",
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::MainGeneric | Self::SecondGeneric => "destination.srt",
            _ => "destination.ass",
        }
    }

    fn prepare(self, root: &Path, text: &str) -> (EditorApp, Option<PathBuf>) {
        let mut app = test_editor(root, "Original main");
        let second = match self {
            Self::SecondAss | Self::SecondEncodedAss | Self::SecondGeneric => {
                let second_src = root.join("original-second.ass");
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
                    .amend_text(0, "edit fixture", text)
                    .expect("edit Second");
                Some(second_src)
            }
            Self::MainAss | Self::MainGeneric => {
                app.shell
                    .doc
                    .amend_text(0, "edit fixture", text)
                    .expect("edit Main");
                None
            }
        };
        (app, second)
    }

    fn run(self, app: &mut EditorApp, dest: &Path) -> Result<(), AppError> {
        match self {
            Self::MainAss => app.save_as(dest),
            Self::MainGeneric => {
                file_menu::save_subtitle_any_format_for(app, dest, "UTF-8", false, None)
            }
            Self::SecondAss => app.save_second_subtitle_as(dest),
            Self::SecondEncodedAss | Self::SecondGeneric => {
                file_menu::save_subtitle_any_format_for(app, dest, "UTF-8", true, None)
            }
        }
    }
}

#[test]
fn w23_core01_causal_winner_child() {
    let Some(path) = std::env::var_os("HLOUIS_CORE01_CAUSAL_DEST") else {
        return;
    };
    let dest = PathBuf::from(path);
    let profile = PathBuf::from(std::env::var_os("APPDATA").expect("fake profile"));
    let kind = std::env::var("HLOUIS_CORE01_CAUSAL_KIND").expect("fixture writer kind");
    if kind == "export" {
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
    } else {
        let route = ManualRoute::ALL
            .into_iter()
            .find(|route| route.tag() == kind)
            .expect("recognized synthetic route");
        let (mut app, _) = route.prepare(&profile, "Child Save winner");
        route
            .run(&mut app, &dest)
            .expect("publish proven-absent Save");
    }
}

fn assert_winner(dest: &Path, expected: &[u8], label: &str) {
    let content = std::fs::read(dest).expect("winner exists");
    assert_eq!(content, expected, "losing writer touched winner bytes");
    let text = String::from_utf8(content).expect("synthetic UTF-8");
    assert!(text.contains(label) && !text.contains("Unpublished"));
    let parent = dest.parent().expect("fixture directory");
    assert!(
        parent
            .read_dir()
            .expect("check staging cleanup")
            .all(|entry| {
                !entry
                    .expect("read fixture entry")
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            }),
        "staging file leaked after loser returned"
    );
}

fn assert_export_wins(route: ManualRoute) {
    let fixture = tempfile::tempdir().expect("mixed Export-first fixture");
    let root = fixture.path().to_path_buf();
    let dest = root.join(route.filename());
    let (mut app, second_src) = route.prepare(&root, "Unpublished Save");
    let winner = Rc::new(RefCell::new(None));
    AFTER_SAVE_RESERVATION.with_borrow_mut(|hook| {
        let path = dest.clone();
        let expected_bytes = Rc::clone(&winner);
        *hook = Some(Box::new(move |observed| {
            assert_eq!(observed, path);
            assert!(
                !observed.exists(),
                "Save confirmed absence under its reservation"
            );
            *expected_bytes.borrow_mut() = Some(child_publish(&root, observed, "export"));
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
    assert!(err.to_string().contains(expected), "{route:?}: {err}");
    let published = winner
        .take()
        .expect("Export ran between reservation and rename");
    assert_winner(&dest, &published, "Child Export winner");
    if let Some(second_src) = second_src {
        let second = app.second_sub.as_ref().expect("Second stays open");
        assert!(second.doc.is_dirty());
        assert_eq!(second.path.as_deref(), Some(second_src.as_path()));
    } else {
        assert!(app.shell.doc.is_dirty() && app.current_path.is_none());
    }
}

fn assert_save_wins(route: ManualRoute) {
    use ui_dialogs_extra::{ExportAutomationFilterEntry, ExportDialogState, ExportFilterRunners};

    let fixture = tempfile::tempdir().expect("mixed Save-first fixture");
    let dest = fixture.path().join(route.filename());
    let mut export = ExportDialogState::default();
    if dest.extension().is_some_and(|ext| ext == "srt") {
        export.options.format = ui_dialogs_extra::ExportFormat::Srt;
    }
    export.automation_filters.push(ExportAutomationFilterEntry {
        id: "causal-save".into(),
        name: "Synthetic causal barrier".into(),
        description: String::new(),
        priority: 1,
        enabled: true,
    });
    let cat = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
    let mut winner = None;
    let mut run = |_: &str, _: &mut ScriptFile| {
        assert!(!dest.exists(), "Export just observed absence");
        winner = Some(child_publish(fixture.path(), &dest, route.tag()));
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
    let published = winner.expect("Save ran after Export observed absence");
    assert_winner(&dest, &published, "Child Save winner");
}

macro_rules! test_causal_pair {
    ($export_first:ident, $save_first:ident, $route:ident) => {
        #[test]
        fn $export_first() {
            assert_export_wins(ManualRoute::$route);
        }

        #[test]
        fn $save_first() {
            assert_save_wins(ManualRoute::$route);
        }
    };
}

test_causal_pair!(
    w23_core01_export_wins_before_main_ass,
    w23_core01_main_ass_wins_before_export,
    MainAss
);
test_causal_pair!(
    w23_core01_export_wins_before_main_generic,
    w23_core01_main_generic_wins_before_export,
    MainGeneric
);
test_causal_pair!(
    w23_core01_export_wins_before_second_ass,
    w23_core01_second_ass_wins_before_export,
    SecondAss
);
test_causal_pair!(
    w23_core01_export_wins_before_second_encoded_ass,
    w23_core01_second_encoded_ass_wins_before_export,
    SecondEncodedAss
);
test_causal_pair!(
    w23_core01_export_wins_before_second_generic,
    w23_core01_second_generic_wins_before_export,
    SecondGeneric
);
