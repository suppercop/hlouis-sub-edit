use criterion::{Criterion, criterion_group, criterion_main};
use frame_cache::{FrameCache, SharedFrameCache, StepDirection};
use std::hint::black_box;
use std::sync::Arc;

fn bench_frame_cache_lookups(c: &mut Criterion) {
    let frame_bytes = 4096;

    c.bench_function("frame_cache_get_hit", |b| {
        let mut cache = FrameCache::new(64 * frame_bytes, frame_bytes);
        for f in 0..64u32 {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            cache.insert(buf);
        }
        let mut f = 0u32;
        b.iter(|| {
            f = (f + 1) & 63;
            let got = cache.get(black_box(f));
            black_box(got);
        });
    });

    c.bench_function("frame_cache_get_miss", |b| {
        let mut cache = FrameCache::new(64 * frame_bytes, frame_bytes);
        for f in 0..64u32 {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            cache.insert(buf);
        }
        let mut f = 1000u32;
        b.iter(|| {
            f = f.wrapping_add(1);
            let got = cache.get(black_box(f));
            black_box(got);
        });
    });

    c.bench_function("frame_cache_steady_insert_with_pool", |b| {
        let mut cache = FrameCache::new(32 * frame_bytes, frame_bytes);
        for f in 0..34u32 {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            cache.insert(buf);
        }
        let mut f = 34u32;
        b.iter(|| {
            f = f.wrapping_add(1);
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            let ok = cache.insert(black_box(buf));
            black_box(ok);
        });
    });

    c.bench_function("frame_cache_insert_with_keyframe_eviction", |b| {
        let mut cache = FrameCache::new(64 * frame_bytes, frame_bytes);
        for f in 0..64u32 {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
                inner.is_keyframe = f.is_multiple_of(8);
            }
            cache.insert(buf);
        }
        let mut f = 64u32;
        b.iter(|| {
            f = f.wrapping_add(1);
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
                inner.is_keyframe = f.is_multiple_of(8);
            }
            let ok = cache.insert(black_box(buf));
            black_box(ok);
        });
    });
}

fn bench_frame_cache_prefetch_and_shared(c: &mut Criterion) {
    let frame_bytes = 4096;

    c.bench_function("frame_cache_insert_replace_existing", |b| {
        let mut cache = FrameCache::new(32 * frame_bytes, frame_bytes);
        for f in 0..32u32 {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            cache.insert(buf);
        }
        let mut f = 0u32;
        b.iter(|| {
            f = (f + 1) & 31;
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            let ok = cache.insert(black_box(buf));
            black_box(ok);
        });
    });

    c.bench_function("frame_cache_plan_prefetch_forward", |b| {
        let mut cache = FrameCache::new(64 * frame_bytes, frame_bytes);
        for f in (0..64u32).step_by(2) {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            cache.insert(buf);
        }
        let kfs = [0u32, 24, 48, 72];
        let mut out = [0u32; 16];
        b.iter(|| {
            let n =
                cache.plan_prefetch(black_box(12), 1000, StepDirection::Forward, &kfs, &mut out);
            black_box(n);
        });
    });

    c.bench_function("frame_cache_plan_prefetch_backward", |b| {
        let mut cache = FrameCache::new(64 * frame_bytes, frame_bytes);
        for f in (0..64u32).step_by(2) {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            cache.insert(buf);
        }
        let kfs = [0u32, 24, 48, 72];
        let mut out = [0u32; 16];
        b.iter(|| {
            let n =
                cache.plan_prefetch(black_box(48), 1000, StepDirection::Backward, &kfs, &mut out);
            black_box(n);
        });
    });

    c.bench_function("shared_frame_cache_get_insert", |b| {
        let cache = SharedFrameCache::new(32 * frame_bytes, frame_bytes);
        for f in 0..34u32 {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            let _ = cache.insert(buf);
        }
        let mut f = 34u32;
        b.iter(|| {
            f = f.wrapping_add(1);
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
            }
            let ok = cache.insert(black_box(buf));
            let got = cache.get(black_box(f));
            black_box((ok, got));
        });
    });
}

criterion_group!(
    benches,
    bench_frame_cache_lookups,
    bench_frame_cache_prefetch_and_shared
);
criterion_main!(benches);
