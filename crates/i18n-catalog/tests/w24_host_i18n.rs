//! W24-HOST regression tests for EN/VI catalog parity, missing keys (`#17`),
//! EN polish (`#L7`), VI glossary unification (`#L8`), and undo/dialog/status keys (`#L1`, `#N6`, `#N8`).

use i18n_catalog::{Catalog, Locale};

#[test]
fn w24_required_keys_present_in_en_and_vi_with_correct_wording() {
    let en = Catalog::for_locale(Locale::En);
    let vi = Catalog::for_locale(Locale::Vi);

    // #17: missing key referenced by video frame accuracy check
    assert!(en.get("err-frame-check-failed").is_some());
    assert!(vi.get("err-frame-check-failed").is_some());

    // #L7: EN capitalization & singular/plural replacement notice
    assert_eq!(en.get("dlg-find-replace-next"), Some("Replace Next"));
    assert_eq!(
        en.get("dlg-find-replaced-one"),
        Some("Replaced 1 occurrence.")
    );
    assert_eq!(
        vi.get("dlg-find-replaced-one"),
        Some("Đã thay thế 1 vị trí.")
    );

    // All new W24 keys must exist in both EN and VI
    for key in [
        "err-frame-check-failed",
        "status-filter-no-visible-rows",
        "err-styling-unknown-style",
        "dlg-props-collisions",
        "dlg-props-collisions-normal",
        "dlg-props-collisions-reverse",
        "dlg-find-replaced-one",
        "dlg-kara-ready",
        "dlg-dummy-color-a11y",
        "status-dummy-video-loaded",
        "dummy-pattern-checkerboard",
        "dummy-pattern-solid",
        "tone-style-traditional",
        "tone-style-modern",
        "status-split-karaoke-done",
        "status-split-karaoke-none",
        "status-doctor-fixed-all",
        "status-doctor-fixed-none",
        "status-video-opened",
        "status-video-closed",
        "status-translation-no-dialogue",
        "err-auto-reload-failed",
        "undo-desc-typing",
        "undo-desc-clean-text",
        "undo-desc-edit-style",
        "undo-desc-use-main-timing",
    ] {
        assert!(en.get(key).is_some(), "missing EN key `{key}`");
        assert!(vi.get(key).is_some(), "missing VI key `{key}`");
    }

    assert_eq!(vi.get("tone-style-traditional"), Some("truyền thống"));
    assert_eq!(vi.get("tone-style-modern"), Some("hiện đại"));
}

#[test]
fn w24_vi_glossary_unification_in_catalog() {
    let vi_raw = include_str!("../locales/vi.ftl");

    for forbidden in [
        "phụ đề thứ hai",
        "Phụ đề thứ hai",
        "nhóm gập",
        "Trợ lý kiểu dáng",
        "(Smart timing)",
        "Dán đè trường...",
        "Gộp dòng",
        "Nhân bản",
    ] {
        assert!(
            !vi_raw.contains(forbidden),
            "vi.ftl still contains deprecated term `{forbidden}`"
        );
    }

    // Timecode / timecodes terminology unified to `mã thời gian` in UI labels/messages.
    for line in vi_raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((_, val)) = trimmed.split_once('=') {
            assert!(
                !val.to_ascii_lowercase().contains("timecode"),
                "vi.ftl value still contains untranslated `timecode`: {trimmed}"
            );
        }
    }

    let vi = Catalog::for_locale(Locale::Vi);
    assert_eq!(vi.get("menu-sub-second-tools"), Some("Tác vụ phụ đề phụ"));
    assert_eq!(vi.get("menu-edit-join-lines"), Some("Ghép dòng"));
    assert_eq!(vi.get("menu-edit-paste-over"), Some("Dán đè..."));
    assert_eq!(vi.get("btn-duplicate"), Some("Nhân đôi"));
    assert_eq!(
        vi.get("grid-ctx-insert-smart"),
        Some("Chèn dòng (canh giờ thông minh)")
    );
    assert_eq!(
        vi.get("cmd-sub-insert-after-smart"),
        Some("Chèn dòng (canh giờ thông minh)")
    );
    assert_eq!(
        vi.get("menu-sub-styling-assistant"),
        Some("Trợ lý Style...")
    );
    assert_eq!(vi.get("dlg-styling-assistant-title"), Some("Trợ lý Style"));

    // Sort All Lines & Arrange Lines criterion labels must match 1:1 in VI
    for (menu_k, dlg_k) in [
        ("menu-sort-start", "dlg-sort-key-start"),
        ("menu-sort-end", "dlg-sort-key-end"),
        ("menu-sort-style", "dlg-sort-key-style"),
        ("menu-sort-actor", "dlg-sort-key-actor"),
        ("menu-sort-effect", "dlg-sort-key-effect"),
        ("menu-sort-layer", "dlg-sort-key-layer"),
    ] {
        assert_eq!(
            vi.get(menu_k),
            vi.get(dlg_k),
            "sort criterion mismatch between `{menu_k}` and `{dlg_k}`"
        );
    }
}
