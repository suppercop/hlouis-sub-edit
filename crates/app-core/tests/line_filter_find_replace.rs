//! Integration test verifying filtered Find/Replace and Select All in `EditorApp` touch ONLY
//! visible rows when `LineFilter::Dialogue` or `LineFilter::Karaoke` is active.

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use ass_tools::{FindReplaceOptions, SearchField, SearchScope};
use ui_grid::LineFilter;

fn make_ev(style: &str, text: &str) -> AssEvent {
    let mut e = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        text.to_owned(),
    );
    e.set_kind(EventKind::Dialogue);
    e.set_style(style.to_owned());
    e
}

#[test]
fn filtered_find_replace_and_select_all_touch_only_visible_rows() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        sec.push_event(make_ev("OP-Romaji", r"{\k30}foo bar"));
        sec.push_event(make_ev("Default", r"{\fad(0,500)\an8}foo bar"));
        sec.push_event(make_ev("OP-TL", "foo bar"));
        sec.push_event(make_ev("Signs", "foo bar"));
    }

    let mut app = EditorApp::new_without_demo_media(script);

    // Filter to Dialogue only -> rows 1 (Default) and 3 (Signs) are visible.
    app.execute_command("view/filter/dialogue")
        .expect("set dialogue filter");
    assert_eq!(app.shell.grid.model.line_filter(), LineFilter::Dialogue);
    assert_eq!(app.shell.grid.model.visible_row_count(), 2);

    // Select All touches only visible Dialogue rows.
    app.execute_command("subtitle/select/all")
        .expect("select all");
    assert_eq!(app.shell.grid.model.selected_indices(), vec![1, 3]);

    // Find & Replace "foo" -> "BAZ" with SearchScope::All must touch ONLY visible rows (1 and 3).
    let replaced = app
        .apply_find_replace(FindReplaceOptions {
            query: "foo",
            replacement: "BAZ",
            field: SearchField::Text,
            case_sensitive: false,
            use_regex: false,
            skip_tags: false,
            scope: SearchScope::All,
        })
        .expect("find replace");
    assert_eq!(replaced, 2);

    let sec = app
        .shell
        .doc
        .script()
        .events_section()
        .expect("events section");
    // Hidden Karaoke rows (0, 2) must be UNTOUCHED.
    assert_eq!(sec.get_event(0).expect("row 0").text(), r"{\k30}foo bar");
    assert_eq!(sec.get_event(2).expect("row 2").text(), "foo bar");
    // Visible Dialogue rows (1, 3) were updated (and raw tags preserved).
    assert_eq!(
        sec.get_event(1).expect("row 1").text(),
        r"{\fad(0,500)\an8}BAZ bar"
    );
    assert_eq!(sec.get_event(3).expect("row 3").text(), "BAZ bar");
}
