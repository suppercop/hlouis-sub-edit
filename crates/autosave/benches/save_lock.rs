//! Criterion benchmark: per-destination save lock (`SaveLockGuard`) acquire + release, alone and
//! wrapped around a 20,000-line atomic fast write (as in the manual Save path, excluding encoding).

use autosave::{SaveLockGuard, write_atomic_fast};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;

fn bench_save_lock(c: &mut Criterion) {
    let base = std::env::temp_dir().join(format!("hlouis_save_lock_bench_{}", std::process::id()));
    std::fs::create_dir(&base).expect("fresh bench dir");
    let lock_dir = base.join("autosave");
    let dest = base.join("doc.ass");

    c.bench_function("save_lock_acquire_release_uncontended", |b| {
        b.iter(|| {
            let guard = SaveLockGuard::try_acquire(black_box(&lock_dir), black_box(&dest))
                .expect("try_acquire")
                .expect("uncontended");
            drop(guard);
        });
    });

    c.bench_function("save_lock_contended_probe", |b| {
        let held = SaveLockGuard::try_acquire(&lock_dir, &dest)
            .expect("try_acquire")
            .expect("held");
        b.iter(|| {
            let probe = SaveLockGuard::try_acquire(black_box(&lock_dir), black_box(&dest))
                .expect("try_acquire");
            assert!(probe.is_none());
        });
        drop(held);
    });

    let bytes =
        b"Dialogue: 0,0:00:00.00,0:00:01.50,Default,,0,0,0,,Sample subtitle line\n".repeat(20_000);
    c.bench_function("save_20k_under_save_lock_fast", |b| {
        b.iter(|| {
            let guard = SaveLockGuard::try_acquire(&lock_dir, &dest)
                .expect("try_acquire")
                .expect("uncontended");
            write_atomic_fast(&dest, black_box(bytes.as_slice())).expect("write_atomic_fast");
            drop(guard);
        });
    });

    if dest.exists() {
        std::fs::remove_file(dest).expect("remove benchmark document");
    }
    if lock_dir.exists() {
        std::fs::remove_dir(lock_dir).expect("no lock files left");
    }
    std::fs::remove_dir(base).expect("no temporary files left");
}

criterion_group!(benches, bench_save_lock);
criterion_main!(benches);
