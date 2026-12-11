use autosave::{AutosaveConfig, AutosaveError, AutosaveWorker};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "hlouis_autosave_h1_{tag}_{}_{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn h1_tracked_jobs_report_superseded_ids_and_stem_cancel_isolates_second_sub() {
    let dir = make_temp_dir("tracked");
    let cfg = AutosaveConfig::from_base_dir(&dir);
    let mut worker = AutosaveWorker::spawn(cfg).expect("spawn");

    let started = Arc::new(AtomicBool::new(false));
    let started_c = Arc::clone(&started);
    let gate = Arc::new(AtomicBool::new(false));
    let gate_c = Arc::clone(&gate);

    let mut pending_ids: HashSet<u64> = HashSet::new();

    // 1. Block worker on a dummy stem so subsequent enqueues queue up deterministically.
    let j_block = worker
        .enqueue_snapshot_tracked("blocker", move || {
            started_c.store(true, Ordering::Release);
            while !gate_c.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            b"blocker".to_vec()
        })
        .expect("enqueue blocker");
    assert_eq!(j_block.superseded_job_id, None);
    pending_ids.insert(j_block.job_id);
    while !started.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }

    // 2. Enqueue main v1, then cancel all, then enqueue main v2 (which supersedes v1).
    let j_main_v1 = worker
        .enqueue_bytes_tracked("main_doc", b"v1".to_vec())
        .expect("main v1");
    assert_eq!(j_main_v1.superseded_job_id, None);
    pending_ids.insert(j_main_v1.job_id);

    worker.cancel();

    let j_main_v2 = worker
        .enqueue_bytes_tracked("main_doc", b"v2".to_vec())
        .expect("main v2");
    assert_eq!(j_main_v2.superseded_job_id, Some(j_main_v1.job_id));
    assert!(pending_ids.remove(&j_main_v1.job_id));
    pending_ids.insert(j_main_v2.job_id);

    // 3. Enqueue second_doc, then cancel ONLY main_doc via cancel_stem.
    let j_sec = worker
        .enqueue_bytes_tracked("second_doc", b"sec".to_vec())
        .expect("sec");
    pending_ids.insert(j_sec.job_id);

    worker.cancel_stem("main_doc");
    let j_main_v3 = worker
        .enqueue_bytes_tracked("main_doc", b"v3".to_vec())
        .expect("main v3");
    assert_eq!(j_main_v3.superseded_job_id, Some(j_main_v2.job_id));
    assert!(pending_ids.remove(&j_main_v2.job_id));
    pending_ids.insert(j_main_v3.job_id);

    // 4. Unblock and flush deterministically.
    gate.store(true, Ordering::Release);
    let results = worker.shutdown_and_flush_tracked();
    assert_eq!(results.len(), pending_ids.len());

    let mut sec_ok = false;
    let mut main_v3_ok = false;
    let mut blocker_cancelled = false;
    for r in results {
        assert!(
            pending_ids.remove(&r.job_id),
            "every result job_id must be accounted for exactly once"
        );
        if r.job_id == j_block.job_id {
            assert!(matches!(r.result, Err(AutosaveError::Cancelled)));
            blocker_cancelled = true;
        } else if r.job_id == j_sec.job_id {
            let p = r
                .result
                .expect("second_doc must not be cancelled by main cancel_stem");
            assert_eq!(std::fs::read(&p).expect("read sec"), b"sec");
            sec_ok = true;
        } else if r.job_id == j_main_v3.job_id {
            let p = r.result.expect("main v3 must succeed");
            assert_eq!(std::fs::read(&p).expect("read main v3"), b"v3");
            main_v3_ok = true;
        }
    }
    assert!(pending_ids.is_empty());
    assert!(blocker_cancelled && sec_ok && main_v3_ok);

    let _ = std::fs::remove_dir_all(&dir);
}
