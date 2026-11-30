use ass_core::{parse_ass, serialize_ass};
use project::{
    make_relative_to_script, read_project_links, resolve_project_path, write_project_links,
};

#[test]
fn project_links_preserve_unparseable_values_sanitize_newlines_and_reject_nan() {
    let raw = "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\nVideo File: old1.mkv\nVideo File: old2.mkv\nVideo Zoom Percent: 1,5\nVideo Position: -1\n";
    let mut script = parse_ass(raw).value;
    let mut links = read_project_links(&script);
    links.video_file = Some("new.mkv\n[Events]\nInjected".to_owned());
    links.video_zoom_percent = Some(f64::NAN);
    write_project_links(&mut script, &links);
    let out = serialize_ass(&script);
    assert!(
        !out.contains("old2.mkv"),
        "stale duplicate Video File must be removed"
    );
    assert!(!out.contains("Injected") || !out.contains("\n[Events]"));
    assert!(
        out.contains("Video Zoom Percent: 1,5"),
        "unparseable raw value must not be deleted"
    );
    assert!(
        out.contains("Video Position: -1"),
        "unparseable negative value must not be deleted"
    );
    assert!(!out.contains("NaN"));
}

#[test]
fn project_paths_handle_posix_case_extended_windows_colon_and_empty() {
    assert_eq!(
        make_relative_to_script("/work/Anime/Subs", "/work/anime/ep01.mkv"),
        "../../anime/ep01.mkv"
    );
    assert_eq!(
        make_relative_to_script(r"C:\Dir\Subs", r"\\?\C:\Dir\ep01.mkv"),
        "../ep01.mkv"
    );
    assert_eq!(
        resolve_project_path("/home/u/subs", "a:b/ep01.mkv"),
        "/home/u/subs/a:b/ep01.mkv"
    );
    assert_eq!(resolve_project_path("/home/u/subs", ""), "");
    assert_eq!(
        resolve_project_path("/d", &make_relative_to_script("/d", "/d/a\\b.mkv")),
        "/d/a\\b.mkv"
    );
}
