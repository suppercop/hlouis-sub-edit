use ass_core::{Section, parse_ass, serialize_ass, serialize_ass_with_sections};
use project::{
    GarbageSectionPatch, ProjectLinks, make_relative_to_script,
    patch_rebased_project_links_for_save, read_project_links, rebase_project_links_for_save,
    rebase_project_links_with_origin, rebase_script_project_links_for_save, resolve_project_path,
    write_project_links,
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

#[test]
fn w23_core04_patch_and_origin_rebase_preserve_ui_state_and_cover_recovered_and_second_sub() {
    // 1. `!save_ui_state_in_script`: rebase only sidecar keys while preserving UI state and custom keys.
    let raw = "[Script Info]\r\nTitle: Ep01\r\n\r\n[Aegisub Project Garbage]\r\nVideo File: video.mkv\r\nAudio URI: track.mka\r\nTimecodes File: tc/vfr.txt\r\nKeyframes File: ?video\r\nActive Line: 42\r\nScroll Position: 12\r\nCustom-Unknown-Key: keep-me\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\r\n";
    let script = parse_ass(raw).value;

    // Equivalent same directory -> Unchanged.
    assert_eq!(
        patch_rebased_project_links_for_save(&script, Some(r"D:\Ep01"), r"d:/ep01/"),
        GarbageSectionPatch::Unchanged
    );

    // Different directory -> Replaced with invalidate_line_endings = false, preserving UI/custom keys.
    let patch = patch_rebased_project_links_for_save(&script, Some(r"D:\Ep01"), r"D:\Ep01\Nested");
    let GarbageSectionPatch::Replaced {
        index,
        section,
        invalidate_line_endings,
    } = patch
    else {
        panic!("expected Replaced patch");
    };
    assert!(!invalidate_line_endings);
    let wrapped = Section::AegisubGarbage(section);
    let secs: Vec<&Section> = script
        .sections
        .iter()
        .enumerate()
        .map(|(i, s)| if i == index { &wrapped } else { s })
        .collect();
    let patched_out = serialize_ass_with_sections(&script, &secs, true);
    assert!(patched_out.contains("Video File: ../video.mkv"));
    assert!(patched_out.contains("Audio URI: ../track.mka"));
    assert!(patched_out.contains("Timecodes File: ../tc/vfr.txt"));
    assert!(patched_out.contains("Keyframes File: ?video"));
    assert!(patched_out.contains("Active Line: 42"));
    assert!(patched_out.contains("Scroll Position: 12"));
    assert!(patched_out.contains("Custom-Unknown-Key: keep-me"));

    // Script without [Aegisub Project Garbage] stays Unchanged (never creates section when !save_ui_state_in_script).
    let bare_ass = "[Script Info]\nTitle: Bare\n\n[Events]\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n";
    let no_garbage = parse_ass(bare_ass).value;
    assert_eq!(
        patch_rebased_project_links_for_save(&no_garbage, Some(r"D:\Ep01"), r"D:\Ep01\Nested"),
        GarbageSectionPatch::Unchanged
    );

    // 2. Second subtitle ASS Save As in-place sidecar rebasing.
    let mut second = script.clone();
    let same_changed =
        rebase_script_project_links_for_save(&mut second, Some(r"D:\Ep01"), r"d:/ep01");
    assert!(!same_changed);
    let nested_changed =
        rebase_script_project_links_for_save(&mut second, Some(r"D:\Ep01"), r"D:\Ep01\Nested");
    assert!(nested_changed);
    let rebased_second = serialize_ass(&second);
    assert!(rebased_second.contains("Video File: ../video.mkv"));
    assert!(rebased_second.contains("Custom-Unknown-Key: keep-me"));

    // 3. `Recovered.ass` origin fallback: current_script_dir is None, origin_script_dir is known.
    let mut rec_links = ProjectLinks {
        video_file: Some("ep01.mkv".to_owned()),
        keyframes_file: Some("kf.txt".to_owned()),
        audio_file: Some("?video".to_owned()),
        ..ProjectLinks::default()
    };
    rebase_project_links_with_origin(
        &mut rec_links,
        None,
        Some(r"D:\Fansub\Ep01"),
        r"D:\Fansub\Ep01\RecoveredOut",
    );
    assert_eq!(rec_links.video_file.as_deref(), Some("../ep01.mkv"));
    assert_eq!(rec_links.keyframes_file.as_deref(), Some("../kf.txt"));
    assert_eq!(rec_links.audio_file.as_deref(), Some("?video"));
}
