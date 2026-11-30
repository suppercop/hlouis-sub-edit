use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile};
use styles_catalog::{
    StyleCatalog, find_missing_style_events, find_unused_styles, load_catalog, rename_style,
    save_catalog,
};
use tempfile::tempdir;

#[test]
fn sty_roundtrip_handles_bom_events_substring_and_rejects_traversal() {
    let mut cat = StyleCatalog::new("safe_cat");
    let mut s1 = AssStyle::default();
    s1.set_name("Note [Events] Sign");
    let mut s2 = AssStyle::default();
    s2.set_name("Followup");
    cat.styles.push(s1);
    cat.styles.push(s2);
    let serialized = cat.serialize_sty();
    let parsed = StyleCatalog::parse_sty("safe_cat", &serialized);
    assert_eq!(parsed.styles.len(), 2);

    let bom_bare = "\u{FEFF}Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";
    assert_eq!(StyleCatalog::parse_sty("bom", bom_bare).styles.len(), 1);

    let dir = tempdir().expect("tmp");
    save_catalog(dir.path(), &cat).expect("atomic save");
    let reloaded = load_catalog(dir.path(), "safe_cat").expect("reload");
    assert_eq!(reloaded.styles.len(), 2);
    assert!(load_catalog(dir.path(), "../evil").is_err());
}

#[test]
fn rename_unused_and_missing_handle_case_star_prefix_and_transform_r_tag() {
    let mut script = ScriptFile::new_default();
    let mut sign = AssStyle::default();
    sign.set_name("Sign");
    script.ensure_styles_section_mut().insert_style(1, sign);

    let mut ev1 = AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        r"{\t(0,500,\rSign)}Hi",
    );
    ev1.set_style("*default");
    script.ensure_events_section_mut().push_event(ev1);

    assert_eq!(find_unused_styles(&script).len(), 0);
    assert_eq!(find_missing_style_events(&script).len(), 0);

    // Invalid target names with comma/newline/backslash/brace must be rejected.
    assert!(rename_style(&script, "Sign", "Bad,Name", true).is_err());
    assert!(rename_style(&script, "Sign", "Bad\nName", true).is_err());
    assert!(rename_style(&script, "Sign", "default", true).is_err());

    let cmd = rename_style(&script, "Sign", "SignTop", true).expect("rename");
    cmd.apply(&mut script).expect("apply");
    assert_eq!(
        script.events().next().expect("ev").text(),
        r"{\t(0,500,\rSignTop)}Hi"
    );

    // Ensure bare `[V4+ Styles]` inside a style name doesn't skip header injection.
    let tricky = "Style: [V4+ Styles] Note,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";
    let parsed_tricky = StyleCatalog::parse_sty("tricky", tricky);
    assert_eq!(parsed_tricky.styles.len(), 1);
}
