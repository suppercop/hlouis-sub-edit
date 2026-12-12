use ass_core::AssStyle;
use styles_catalog::{StyleCatalog, load_catalog, save_catalog};

#[test]
fn h23_save_catalog_supports_250_byte_name_and_overwrite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let long_name = "a".repeat(250);
    assert_eq!(long_name.len(), 250);

    let mut cat = StyleCatalog {
        name: long_name.clone(),
        styles: vec![AssStyle::default()],
    };

    // Saving a 250-byte catalog name (<name>.sty = 254 bytes <= 255-byte FS limit) must succeed.
    save_catalog(dir.path(), &cat).expect("save 250-byte catalog name");
    let loaded = load_catalog(dir.path(), &long_name).expect("reload 250-byte catalog");
    assert_eq!(loaded.name, long_name);
    assert_eq!(loaded.styles.len(), 1);

    // Overwriting an existing 250-byte catalog must also succeed atomically.
    let mut second = AssStyle::default();
    second.set_name("AltStyle".to_owned());
    cat.styles.push(second);
    save_catalog(dir.path(), &cat).expect("overwrite 250-byte catalog");
    let reloaded = load_catalog(dir.path(), &long_name).expect("reload overwritten catalog");
    assert_eq!(reloaded.styles.len(), 2);

    // Also verify a 249-byte multi-byte UTF-8 name doesn't panic on char-boundary truncation.
    let utf8_name = "é".repeat(124); // 248 bytes
    let utf8_cat = StyleCatalog {
        name: utf8_name.clone(),
        styles: vec![AssStyle::default()],
    };
    save_catalog(dir.path(), &utf8_cat).expect("save 248-byte utf8 catalog");
    let loaded_utf8 = load_catalog(dir.path(), &utf8_name).expect("reload utf8 catalog");
    assert_eq!(loaded_utf8.styles.len(), 1);
}
