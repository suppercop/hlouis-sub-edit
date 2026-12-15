#[test]
fn editor_version_flags_use_the_display_label() {
    for flag in ["--version", "-V"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_hlouis-sub-edit"))
            .arg(flag)
            .output()
            .expect("run editor version command");
        assert!(output.status.success(), "{flag}: {}", output.status);
        let stdout = String::from_utf8(output.stdout).expect("version text");
        assert_eq!(stdout.trim(), "hlouis-sub-edit Beta 18", "{flag}");
    }
}
