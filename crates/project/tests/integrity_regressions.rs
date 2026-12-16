use ass_core::{parse_ass, serialize_ass};
use project::{
    ProjectLinks, make_relative_to_script, read_project_links, rebase_project_links_for_save,
    resolve_project_path, write_project_links,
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

#[test]
fn w23_core04_forward_unc_and_unicode_drive_case_rebase_cleanly() {
    // 1. Forward-slash UNC (`//server/share/...`) must preserve UNC root and compare case-insensitively.
    assert_eq!(
        resolve_project_path("//NAS/Anime/Ep01/Subs", "../raw.mkv"),
        r"\\NAS\Anime\Ep01\raw.mkv"
    );
    assert_eq!(
        make_relative_to_script("//NAS/Anime/Ep01/Subs", "//nas/anime/Ep01/raw.mkv"),
        "../raw.mkv"
    );
    let mut unc_links = ProjectLinks {
        video_file: Some("../raw.mkv".to_owned()),
        timecodes_file: Some("tc/vfr.txt".to_owned()),
        keyframes_file: Some("//NAS/Anime/Ep01/Subs/kf.txt".to_owned()),
        ..ProjectLinks::default()
    };
    rebase_project_links_for_save(
        &mut unc_links,
        Some("//NAS/Anime/Ep01/Subs"),
        r"\\nas\anime\Ep01\Out",
    );
    assert_eq!(unc_links.video_file.as_deref(), Some("../raw.mkv"));
    assert_eq!(
        unc_links.timecodes_file.as_deref(),
        Some("../Subs/tc/vfr.txt")
    );
    assert_eq!(unc_links.keyframes_file.as_deref(), Some("../Subs/kf.txt"));

    // 2. Non-ASCII Windows directory segments must fold case on Windows drives.
    assert_eq!(
        make_relative_to_script(r"D:\ĐỀ\Ep01\Subs", r"d:\đề\Ep01\raw.mkv"),
        "../raw.mkv"
    );
    let mut win_links = ProjectLinks {
        video_file: Some("ep01.mkv".to_owned()),
        ..ProjectLinks::default()
    };
    rebase_project_links_for_save(
        &mut win_links,
        Some(r"D:\ĐỀ\Ep01\Subs"),
        r"d:\đề\Ep01\Subs\Nested",
    );
    assert_eq!(win_links.video_file.as_deref(), Some("../ep01.mkv"));

    // 3. Same-directory Save As differing only by Windows case/slashes preserves `?script/...`.
    let mut same_dir_links = ProjectLinks {
        video_file: Some("?script/ep01.mkv".to_owned()),
        ..ProjectLinks::default()
    };
    rebase_project_links_for_save(&mut same_dir_links, Some(r"D:\Subs\"), r"d:/subs");
    assert_eq!(
        same_dir_links.video_file.as_deref(),
        Some("?script/ep01.mkv")
    );
}
