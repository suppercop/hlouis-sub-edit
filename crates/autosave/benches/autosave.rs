//! Criterion benchmark: 20,000-line (~2 MB) autosave end-to-end incl. fsync (< 30 ms)
//! and caller-thread snapshot hand-off (< 1 ms).

use ass_core::{AssEvent, AssTime, EventEntry, ScriptFile, serialize_ass_bytes};
use autosave::{
    AutosaveConfig, AutosaveWorker, create_autobackup, discover_recoveries, write_atomic,
    write_autosave_now,
};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use std::sync::Arc;

fn generate_20k_bytes() -> Vec<u8> {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().set_entries(
        (0..20_000u32)
            .map(|i| {
                let s = AssTime::from_cs(i * 150);
                let e = s.saturating_add_cs(140);
                EventEntry::Event(AssEvent::dialogue(
                    s,
                    e,
                    format!(r"{{\an8\k30}}Dialogue line #{i} — Tiếng Việt & 日本語"),
                ))
            })
            .collect(),
    );
    serialize_ass_bytes(&script)
}

fn bench_autosave(c: &mut Criterion) {
    let bytes = generate_20k_bytes();
    let base = std::env::temp_dir().join(format!("hlouis_autosave_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let cfg = AutosaveConfig {
        max_keep: 3,
        ..AutosaveConfig::from_base_dir(&base)
    };

    c.bench_function("autosave_20k_end_to_end_with_fsync", |b| {
        b.iter(|| {
            let p = write_autosave_now(
                &cfg.autosave_dir,
                "bench20k",
                black_box(&bytes),
                cfg.max_keep,
                None,
            )
            .expect("autosave");
            black_box(p)
        });
    });

    let worker = AutosaveWorker::spawn(cfg).expect("spawn");
    let shared_bytes = Arc::new(bytes);
    c.bench_function("autosave_20k_snapshot_handoff", |b| {
        b.iter(|| {
            // Measure caller-thread hand-off of the full 20k-line (~2 MB) snapshot without
            // blocking on disk I/O (the worker materializes the full payload off-thread).
            let snap = Arc::clone(&shared_bytes);
            worker
                .enqueue_snapshot("handoff", move || snap.as_ref().clone())
                .expect("enqueue");
            let _ = worker.drain_results();
        });
    });
    drop(worker);
    let _ = std::fs::remove_dir_all(&base);

    // Additional benchmarks for unbenched hot paths (with fresh isolated state).
    let extra_base = std::env::temp_dir().join(format!(
        "hlouis_autosave_bench_extra_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&extra_base);
    std::fs::create_dir_all(&extra_base).expect("mkdir extra");

    let atomic_target = extra_base.join("atomic_20k.ass");
    c.bench_function("write_atomic_20k_with_fsync", |b| {
        b.iter(|| {
            write_atomic(&atomic_target, black_box(shared_bytes.as_slice())).expect("write_atomic");
        });
    });

    let small_dir = extra_base.join("small_prune");
    let small_payload = b"[Script Info]\nTitle: Small\n";
    c.bench_function("write_autosave_small_with_prune", |b| {
        b.iter(|| {
            let p = write_autosave_now(&small_dir, "small", black_box(small_payload), 10, None)
                .expect("small autosave");
            black_box(p)
        });
    });

    let rec_dir = extra_base.join("discover_20");
    for i in 0..20 {
        let p = write_autosave_now(&rec_dir, "ep01", format!("v{i}").as_bytes(), 25, None)
            .expect("seed");
        black_box(p);
    }
    c.bench_function("discover_recoveries_20_files", |b| {
        b.iter(|| {
            let rep = discover_recoveries(&rec_dir, "ep01", None).expect("discover");
            black_box(rep)
        });
    });

    let backup_src = extra_base.join("ep_bak.ass");
    let backup_dir = extra_base.join("autoback");
    write_atomic(&backup_src, shared_bytes.as_slice()).expect("seed backup src");
    c.bench_function("create_autobackup_20k", |b| {
        b.iter(|| {
            let p = create_autobackup(&backup_src, &backup_dir).expect("autobackup");
            black_box(p)
        });
    });

    let _ = std::fs::remove_dir_all(&extra_base);
}

fn bench_autosave_write_20k_document(c: &mut Criterion) {
    let bytes = generate_20k_bytes();
    let doc_base = std::env::temp_dir().join(format!(
        "hlouis_autosave_bench_20k_doc_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&doc_base);
    let cfg = AutosaveConfig::from_base_dir(&doc_base);

    c.bench_function("autosave_write_20k_document", |b| {
        b.iter(|| {
            let p = write_autosave_now(
                &cfg.autosave_dir,
                "doc20k",
                black_box(&bytes),
                cfg.max_keep,
                None,
            )
            .expect("autosave 20k document");
            black_box(p)
        });
    });

    let _ = std::fs::remove_dir_all(&doc_base);
}

criterion_group!(benches, bench_autosave, bench_autosave_write_20k_document);
criterion_main!(benches);
