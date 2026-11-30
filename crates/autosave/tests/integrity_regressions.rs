use autosave::{
    AutosaveConfig, AutosaveWorker, discover_recoveries, write_atomic, write_autosave_now,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "hlouis_autosave_reg_{tag}_{}_{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn dot_stem_and_clock_step_backward_and_long_filename_and_drop_flush() {
    let dir = make_temp_dir("main");

    // 1. Leading-dot stem must remain discoverable and prunable.
    for i in 0..3 {
        let p = write_autosave_now(&dir, ".ep01", format!("v{i}").as_bytes(), 2, None)
            .expect("autosave");
        assert!(p.exists());
    }
    let report = discover_recoveries(&dir, ".ep01", None).expect("discover");
    assert_eq!(report.candidates.len(), 2);

    // 2. Clock step backward: pre-existing future-dated autosave must not delete the newly written one.
    let future = dir.join("ep02.AUTOSAVE.9999999999999-0000.ass");
    std::fs::write(&future, b"future").expect("future");
    let newest = write_autosave_now(&dir, "ep02", b"newest", 1, None).expect("newest");
    assert!(newest.exists(), "newly written autosave must not be pruned");

    // 3. Long UTF-8 filename near 255 bytes must save atomically without ENAMETOOLONG.
    let long_name = format!("{}.ass", "あ".repeat(75));
    let long_path = dir.join(&long_name);
    write_atomic(&long_path, b"ok").expect("long atomic write");
    assert_eq!(std::fs::read(&long_path).expect("read"), b"ok");

    // 4. Empty (0-byte) autosaves must not be offered as recovery candidates.
    let empty = dir.join("ep03.AUTOSAVE.9999999999999-0000.ass");
    std::fs::write(&empty, b"").expect("empty");
    let rep_empty = discover_recoveries(&dir, "ep03", None).expect("discover empty");
    assert_eq!(rep_empty.candidates.len(), 0);

    // 5. Dropping AutosaveWorker must flush already-queued writes.
    let worker_dir = make_temp_dir("worker");
    {
        let cfg = AutosaveConfig {
            autosave_dir: worker_dir.clone(),
            max_keep: 5,
            ..AutosaveConfig::from_base_dir(&worker_dir)
        };
        let worker = AutosaveWorker::spawn(cfg).expect("spawn");
        worker
            .enqueue_bytes("flush_me", b"final_data".to_vec())
            .expect("enqueue");
    }
    let flushed = discover_recoveries(&worker_dir, "flush_me", None).expect("discover");
    assert_eq!(flushed.candidates.len(), 1);
    assert_eq!(
        std::fs::read(&flushed.candidates[0].path).expect("read"),
        b"final_data"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&worker_dir);
}
