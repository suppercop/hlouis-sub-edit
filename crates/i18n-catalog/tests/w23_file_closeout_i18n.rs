use i18n_catalog::{Catalog, Locale};

#[test]
fn w23_file_closeout_en_vi_parity_and_vi_polish() {
    let en = Catalog::for_locale(Locale::En);
    let vi = Catalog::for_locale(Locale::Vi);

    let required_plain = [
        "dlg-fonts-err-invalid-path",
        "dlg-fonts-err-zip-limit",
        "status-exported-webvtt-utf8-note",
        "link-label-video",
        "link-label-audio",
        "link-label-timecodes",
        "link-label-keyframes",
        "warn-sub-open-heading",
        "err-sub-empty-input",
        "err-sub-microdvd-fps-required",
        "err-sub-binary-data",
    ];
    for key in required_plain {
        let en_val = en
            .get(key)
            .unwrap_or_else(|| panic!("missing EN key `{key}`"));
        let vi_val = vi
            .get(key)
            .unwrap_or_else(|| panic!("missing VI key `{key}`"));
        assert!(!en_val.trim().is_empty(), "empty EN `{key}`");
        assert!(!vi_val.trim().is_empty(), "empty VI `{key}`");
        assert_ne!(en_val, vi_val, "VI `{key}` must differ from EN");
    }

    let required_formatted: &[(&str, &[(&str, &str)])] = &[
        ("status-saved-file", &[("name", "ep01.ass")]),
        ("err-sub-unsupported-format", &[("format", "xyz")]),
        ("err-sub-invalid-encoding", &[("encoding", "IBM999")]),
        ("err-sub-unmappable-chars", &[("encoding", "Windows-1252")]),
        ("err-sub-parse", &[("detail", "bad line")]),
        ("err-sub-limit-exceeded", &[("detail", "65535")]),
        (
            "err-sub-limit-stl-events",
            &[("max", "65535"), ("count", "65536")],
        ),
        ("err-sub-limit-stl-tti", &[("max", "99999")]),
        ("err-autosave-target-readonly", &[("path", "demo.ass")]),
        (
            "err-autosave-target-in-use",
            &[("path", "demo.ass"), ("error", "os error 32")],
        ),
        ("err-autosave-disk-full", &[("path", "demo.ass")]),
        (
            "err-autosave-io",
            &[("path", "demo.ass"), ("error", "denied")],
        ),
        (
            "warn-sub-open-warnings",
            &[("path", "a.vtt"), ("warnings", "0 cues")],
        ),
        ("warn-sub-zero-cues", &[("format", "WebVTT")]),
        ("warn-sub-zero-events", &[("format", "SSA")]),
    ];
    let mut buf = String::new();
    for &(key, args) in required_formatted {
        assert!(
            en.format_into(key, args, &mut buf),
            "EN format failed `{key}`"
        );
        let en_out = buf.clone();
        assert!(
            vi.format_into(key, args, &mut buf),
            "VI format failed `{key}`"
        );
        assert!(!buf.trim().is_empty(), "empty VI format `{key}`");
        assert_ne!(en_out, buf, "VI `{key}` must differ from EN");
    }

    // Defect #7: no raw "Save As" in VI recovered-autosave status message.
    let autosave_vi = vi
        .get("status-opened-autosave")
        .expect("status-opened-autosave");
    assert!(
        !autosave_vi.contains("Save As"),
        "VI status-opened-autosave leaked English 'Save As': {autosave_vi}"
    );
    assert!(
        autosave_vi.contains("Lưu phụ đề thành...") || autosave_vi.contains("Lưu thành"),
        "VI status-opened-autosave must use Vietnamese Save As label: {autosave_vi}"
    );

    // Defect #7 / #29: JumpTo unified to "Nhảy tới", MKV unified to "rãnh", keyframes unified to "khung hình khóa".
    for jump_key in ["menu-vid-jump", "tb-main-jump-to", "status-jumped-no-video"] {
        let val = vi
            .get(jump_key)
            .unwrap_or_else(|| panic!("missing {jump_key}"));
        assert!(
            !val.contains("Đi tới"),
            "VI `{jump_key}` should use `Nhảy tới`, got `{val}`"
        );
    }
    for mkv_key in [
        "dlg-mkv-col-track",
        "dlg-mkv-separate-files",
        "err-mkv-no-tracks",
        "err-mkv-image-sub",
        "err-mkv-zero-events",
        "mkv-import-merge",
        "mkv-import-zero-events",
        "mkv-import-grid-conflict",
        "mkv-import-preview-select",
    ] {
        let val = vi
            .get(mkv_key)
            .unwrap_or_else(|| panic!("missing {mkv_key}"));
        assert!(
            !val.to_ascii_lowercase().contains("track"),
            "VI `{mkv_key}` still mixes English `track`: `{val}`"
        );
    }
    for kf_key in [
        "dlg-tpp-kf-snapping",
        "menu-vid-kf-open",
        "menu-vid-kf-save",
        "menu-vid-kf-close",
        "prefs-audio-snap-keyframes",
        "prefs-timing-enable-keyframe",
        "status-keyframes-loaded",
        "status-keyframes-saved",
        "status-keyframes-closed",
        "err-no-keyframes-loaded",
        "err-read-keyframes-failed",
        "err-parse-keyframes-failed",
        "err-save-keyframes-failed",
    ] {
        let val = vi.get(kf_key).unwrap_or_else(|| panic!("missing {kf_key}"));
        assert!(
            !val.contains("khung hình chính"),
            "VI `{kf_key}` should unify to `khung hình khóa`, got `{val}`"
        );
    }
    for sec_key in [
        "dlg-second-vtt-title",
        "dlg-sort-title",
        "err-no-second-subtitle",
        "err-second-sub-not-editable",
        "err-second-reference-save-format",
        "status-sorted-second-lines",
        "second-sub-untitled",
    ] {
        let val = vi
            .get(sec_key)
            .unwrap_or_else(|| panic!("missing {sec_key}"));
        assert!(
            !val.contains("phụ đề thứ hai"),
            "VI `{sec_key}` should unify to `phụ đề phụ`, got `{val}`"
        );
    }

    // Defect #20 / #26: dlg-second-vtt-loss must reflect CORE-16 WebVTT preservation in BOTH EN and VI.
    let vtt_en = en
        .get("dlg-second-vtt-loss")
        .expect("dlg-second-vtt-loss EN");
    assert!(
        vtt_en.to_ascii_lowercase().contains("preserv")
            && vtt_en.to_ascii_lowercase().contains("region"),
        "EN dlg-second-vtt-loss must document WebVTT metadata preservation: {vtt_en}"
    );
    assert!(
        !vtt_en.contains("Saving WebVTT omits cue IDs"),
        "stale EN dlg-second-vtt-loss text: {vtt_en}"
    );
    let vtt_vi = vi
        .get("dlg-second-vtt-loss")
        .expect("dlg-second-vtt-loss VI");
    assert!(
        vtt_vi.contains("giữ lại") && vtt_vi.to_ascii_lowercase().contains("region"),
        "VI dlg-second-vtt-loss must document WebVTT metadata preservation: {vtt_vi}"
    );
    assert!(
        !vtt_vi.contains("sẽ bị bỏ qua"),
        "stale VI dlg-second-vtt-loss text: {vtt_vi}"
    );
}
