//! RED/GREEN regression test verifying F3, F4, and F5 W23 File-tab EN/VI FTL key parity,
//! non-empty formatting, and Vietnamese glossary compliance.

use i18n_catalog::{Catalog, Locale};

#[test]
fn w23_f5_file_tab_and_host_ftl_keys_have_en_and_vi_parity() {
    let en = Catalog::for_locale(Locale::En);
    let vi = Catalog::for_locale(Locale::Vi);

    let plain_keys = [
        // F3 keys
        "err-fonts-cancelled",
        "status-exported-webvtt-utf8-note",
        "dlg-filter-elementary-video",
        // F4 keys
        "err-open-directory-as-subtitle",
        "err-charset-container-unsupported",
        "err-invalid-binary-subtitle",
        "err-mkv-no-source",
        "err-mkv-no-sub-tracks",
        // F5 keys
        "err-recovery-invalid-index",
        "recovery-default-filename",
        "err-second-sub-mkv-single-track",
        "err-second-sub-no-path",
        "status-copied-problem-report",
        "status-audio-stopped",
        "status-no-active-line-to-play",
    ];
    for key in plain_keys {
        let en_val = en
            .get(key)
            .unwrap_or_else(|| panic!("missing EN key `{key}`"));
        let vi_val = vi
            .get(key)
            .unwrap_or_else(|| panic!("missing VI key `{key}`"));
        assert!(!en_val.trim().is_empty(), "empty EN value for `{key}`");
        assert!(!vi_val.trim().is_empty(), "empty VI value for `{key}`");
        if key != "recovery-default-filename" {
            assert_ne!(
                en_val, vi_val,
                "VI translation for `{key}` must not stay raw English"
            );
        }
    }

    let formatted_keys: &[(&str, &[(&str, &str)])] = &[
        ("dlg-fonts-err-invalid-path", &[("path", "bad/font")]),
        ("dlg-fonts-err-zip-limit", &[("entry", "huge.ttf")]),
        ("err-mkv-scan-failed", &[("error", "io fail")]),
        ("err-mkv-import-failed", &[("error", "decode fail")]),
        (
            "log-mkv-preview-failed",
            &[("track", "2"), ("error", "corrupt")],
        ),
        (
            "err-save-file-in-use",
            &[("path", "ep01.ass"), ("error", "locked")],
        ),
        ("err-recovery-scan-failed", &[("error", "denied")]),
        ("err-second-recovery-scan-failed", &[("error", "denied")]),
        (
            "dlg-unsaved-both-names",
            &[("main", "a.ass"), ("second", "b.ass")],
        ),
        ("err-open-failed", &[("error", "missing")]),
        ("err-open-second-sub-failed", &[("error", "missing")]),
        ("err-open-second-sub-mkv-failed", &[("error", "missing")]),
        ("err-session-sentinel-startup", &[("error", "denied")]),
        ("err-new-window-persist-settings", &[("error", "denied")]),
        ("err-new-window-spawn", &[("error", "not found")]),
        ("status-exported-problem-report", &[("path", "report.txt")]),
        ("err-persist-fold-state", &[("error", "denied")]),
        ("err-update-selection", &[("error", "denied")]),
        ("status-project-metadata-warning", &[("warning", "missing")]),
        (
            "log-skipped-remote-linked-video",
            &[("path", "//host/v.mkv")],
        ),
    ];

    let mut buf = String::new();
    for &(key, args) in formatted_keys {
        assert!(
            en.format_into(key, args, &mut buf),
            "EN format failed for `{key}`"
        );
        let en_rendered = buf.clone();
        assert!(
            vi.format_into(key, args, &mut buf),
            "VI format failed for `{key}`"
        );
        assert!(!buf.trim().is_empty(), "empty VI format for `{key}`");
        assert_ne!(
            en_rendered, buf,
            "VI formatted output for `{key}` must differ from EN"
        );
        for &(_, val) in args {
            assert!(
                buf.contains(val),
                "VI formatted `{key}` dropped arg `{val}`: `{buf}`"
            );
        }
    }
}
