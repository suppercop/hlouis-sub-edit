use recovery::{FaultMode, atomic_save_with_fsync, list_recoverable_scripts};
use tempfile::tempdir;

#[test]
fn list_recoverable_skips_dirs_empty_and_corrupt_and_accepts_uppercase_ass() {
    let dir = tempdir().expect("tmp");
    std::fs::create_dir(dir.path().join("subdir.ass")).expect("subdir");
    std::fs::write(dir.path().join("empty.ass"), b"").expect("empty");
    std::fs::write(
        dir.path().join("corrupt.ass"),
        [0xEF, 0xBB, 0xBF, 0xFF, 0xFE],
    )
    .expect("corrupt");
    std::fs::write(
        dir.path().join("UPPER.ASS"),
        b"[Script Info]\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n",
    )
    .expect("upper");

    let list = list_recoverable_scripts(dir.path()).expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].display_name, "UPPER.ASS");
    assert_eq!(list[0].event_line_count, 1);

    // atomic_save_with_fsync uses unique temp files and cleans up on real errors.
    let target = dir.path().join("out.ass");
    atomic_save_with_fsync(&target, b"hello", FaultMode::None).expect("save");
    assert_eq!(std::fs::read(&target).expect("read"), b"hello");
}
