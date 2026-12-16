//! W22 D17: Vietnamese UI terms the owner approved (docs/ui-glossary.md). One word per concept:
//! Theme = "Chủ đề", Interface = "Giao diện" (never "Bố cục"), "Style" stays the ASS term,
//! "Cho phép kiểm tra cập nhật", "Mặc định hệ thống". Help texts name the real menu labels.

use i18n_catalog::{Catalog, Locale};

fn vi(cat: &Catalog, key: &str) -> String {
    cat.get(key)
        .unwrap_or_else(|| panic!("missing vi key {key}"))
        .to_owned()
}

#[test]
fn w22_d17_vi_terms_follow_the_glossary() {
    let cat = Catalog::for_locale(Locale::Vi);
    let fixed = [
        ("menu-view-theme", "Chủ đề"),
        ("prefs-page-interface", "Giao diện"),
        ("prefs-cat-interface", "Giao diện"),
        ("prefs-iface-section-theme", "Chủ đề & Bảo vệ mắt"),
        ("prefs-update-check", "Cho phép kiểm tra cập nhật"),
        ("dlg-encoding-local", "Mặc định hệ thống"),
        ("grid-col-style", "Style"),
        ("dlg-styles-title", "Quản lý Style"),
        ("tb-main-styles", "Quản lý Style"),
        ("dlg-style-editor-title", "Chỉnh sửa Style"),
        ("prefs-undo-levels", "Số bước Undo tối thiểu:"),
    ];
    let mut bad = Vec::new();
    for (key, want) in fixed {
        let got = vi(&cat, key);
        if got != want {
            bad.push(format!("{key} = {got:?}, glossary says {want:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// "Giao diện" names only the Interface page / category: Theme must not reuse it, and no
/// Interface label may say "Bố cục" (that word is for window layout only).
#[test]
fn w22_d17_giao_dien_and_bo_cuc_are_not_shared_between_concepts() {
    let en = Catalog::for_locale(Locale::En);
    let raw = include_str!("../locales/vi.ftl");
    let mut bad = Vec::new();
    for line in raw.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k.starts_with('#') || k.is_empty() {
            continue;
        }
        let en_v = en.get(k).unwrap_or_default();
        if v == "Giao diện" && !en_v.contains("Interface") {
            bad.push(format!("{k} = \"Giao diện\" but English is {en_v:?}"));
        }
        if en_v.contains("Interface") && v.contains("Bố cục") {
            bad.push(format!("{k}: Interface translated as \"Bố cục\": {v:?}"));
        }
        let en_l = en_v.to_lowercase();
        if en_l.contains("theme")
            && !en_l.contains("interface")
            && v.to_lowercase().contains("giao diện")
        {
            bad.push(format!("{k}: Theme translated as \"Giao diện\": {v:?}"));
        }
        if v.to_lowercase().contains("tự nguyện") {
            bad.push(format!("{k}: \"Tự nguyện\" is not a glossary term: {v:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn g7_vi_recovery_labels_distinguish_bulk_delete_from_selected_delete() {
    let cat = Catalog::for_locale(Locale::Vi);
    assert_eq!(
        cat.get("prompt-recovery-discard"),
        Some("Xóa các bản khôi phục")
    );
    assert_eq!(cat.get("recovery-discard"), Some("Xóa bản đã chọn"));
    assert_eq!(
        cat.get("status-recovery-discarded"),
        Some("Đã xóa các bản khôi phục sau sự cố.")
    );
}

/// Help texts that tell the user where to change the theme name the real View menu labels.
#[test]
fn w22_d17_help_menu_path_to_theme_matches_the_menu() {
    let cat = Catalog::for_locale(Locale::Vi);
    let path = format!(
        "{} -> {}",
        vi(&cat, "menu-view"),
        vi(&cat, "menu-view-theme")
    );
    let help = vi(&cat, "dlg-help-prefs-interface-theme");
    assert!(
        help.contains(&path),
        "help text must name the menu path {path:?}: {help:?}"
    );
}

/// The undo setting is a minimum (more steps are kept while within the memory budget): the
/// label says so and the hover hint shows the value in both languages.
#[test]
fn w22_d17_undo_steps_label_and_hint_say_minimum() {
    let en = Catalog::for_locale(Locale::En);
    let vi_cat = Catalog::for_locale(Locale::Vi);
    assert_eq!(en.get("prefs-undo-levels"), Some("Minimum undo steps:"));
    let mut out = String::new();
    assert!(en.format_into("prefs-undo-levels-hint", &[("count", "50")], &mut out));
    assert_eq!(
        out,
        "Always keeps at least 50 steps; keeps more while within the memory limit."
    );
    assert!(vi_cat.format_into("prefs-undo-levels-hint", &[("count", "50")], &mut out));
    assert_eq!(
        out,
        "Luôn giữ ít nhất 50 bước; nếu còn trong giới hạn bộ nhớ thì giữ thêm."
    );
}
