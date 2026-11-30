use audio_cache::{
    AudioCache, AudioCacheConfig, DEFAULT_BLOCK_FRAMES, PriorityCoalescer, PriorityRequest,
};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

fn bench_audio_cache(c: &mut Criterion) {
    // 60 seconds of 48 kHz stereo i16 (~11.5 MB) hot in RAM for random 100 ms read bench.
    let total_frames = 60 * 48_000u64;
    let cfg = AudioCacheConfig::new(48_000, 2, total_frames, 64 * 1024 * 1024);
    let cache = AudioCache::<i16>::new(cfg).expect("cache");
    let num_blocks =
        usize::try_from(total_frames.div_ceil(DEFAULT_BLOCK_FRAMES as u64)).expect("nb");
    for b in 0..num_blocks {
        cache
            .put_block(b, vec![42i16; DEFAULT_BLOCK_FRAMES * 2].into_boxed_slice())
            .expect("put");
    }

    // 100 ms at 48 kHz stereo = 4,800 frames = 9,600 i16 samples
    let mut read_buf = vec![0i16; 4_800 * 2];
    let mut pos = 10_000u64;
    c.bench_function("audio_cache_random_100ms_hot_read", |b| {
        b.iter(|| {
            pos = (pos + 97_331) % (total_frames - 4_800);
            let n = cache
                .read_frames(black_box(pos), black_box(&mut read_buf))
                .expect("read");
            black_box(n);
        });
    });

    // Memory fill throughput: 64 blocks = 16 MiB
    let fill_blocks = 64usize;
    let fill_bytes = (fill_blocks * DEFAULT_BLOCK_FRAMES * 2 * 2) as u64;
    let src_block = vec![123i16; DEFAULT_BLOCK_FRAMES * 2];
    let mut group = c.benchmark_group("audio_cache_fill");
    group.throughput(Throughput::Bytes(fill_bytes));
    group.bench_function("fill_16mb_from_memory", |b| {
        let fill_cfg = AudioCacheConfig::new(
            48_000,
            2,
            (fill_blocks * DEFAULT_BLOCK_FRAMES) as u64,
            64 * 1024 * 1024,
        );
        let fill_cache = AudioCache::<i16>::new(fill_cfg).expect("fc");
        b.iter(|| {
            for idx in 0..fill_blocks {
                fill_cache
                    .put_block(idx, src_block.clone().into_boxed_slice())
                    .expect("put");
            }
            black_box(fill_cache.filled_frames());
        });
    });
    // Long-file eviction stress: 4,096 blocks under a 64-block RAM cap (~4,032 evictions per iter).
    let evict_blocks = 4_096usize;
    let small_block_frames = 256usize;
    let small_block_bytes = small_block_frames * 2 * 2;
    let small_src = vec![7i16; small_block_frames * 2];
    group.throughput(Throughput::Bytes((evict_blocks * small_block_bytes) as u64));
    group.bench_function("fill_long_file_evicting", |b| {
        let mut evict_cfg = AudioCacheConfig::new(
            48_000,
            2,
            (evict_blocks * small_block_frames) as u64,
            64 * small_block_bytes,
        );
        evict_cfg.block_frames = small_block_frames;
        let evict_cache = AudioCache::<i16>::new(evict_cfg).expect("ec");
        b.iter(|| {
            for idx in 0..evict_blocks {
                evict_cache
                    .put_block(idx, small_src.clone().into_boxed_slice())
                    .expect("put");
            }
            black_box(evict_cache.ram_bytes().expect("ram"));
        });
    });
    group.finish();

    let mut hr_pos = 10_000u64;
    c.bench_function("audio_cache_has_range_100ms", |b| {
        b.iter(|| {
            hr_pos = (hr_pos + 97_331) % (total_frames - 4_800);
            let present = cache
                .has_range(black_box(hr_pos), black_box(4_800))
                .expect("has_range");
            black_box(present);
        });
    });

    c.bench_function("audio_cache_priority_coalescer_burst", |b| {
        let mut coalescer = PriorityCoalescer::new();
        let mut center = 0usize;
        b.iter(|| {
            for _ in 0..8 {
                center = (center + 7) % 1_024;
                coalescer.submit(PriorityRequest::new(black_box(center), 1, 3));
            }
            let win = coalescer.take_window(1_024, |idx| idx % 5 == 0);
            black_box(win);
        });
    });
}

fn bench_audio_cache_extra(c: &mut Criterion) {
    // Fresh 60s stereo cache for cross-block boundary read and range_revision benchmarks.
    let total_frames = 60 * 48_000u64;
    let cfg = AudioCacheConfig::new(48_000, 2, total_frames, 64 * 1024 * 1024);
    let cache = AudioCache::<i16>::new(cfg).expect("cache");
    let num_blocks =
        usize::try_from(total_frames.div_ceil(DEFAULT_BLOCK_FRAMES as u64)).expect("nb");
    for b in 0..num_blocks {
        cache
            .put_block(b, vec![42i16; DEFAULT_BLOCK_FRAMES * 2].into_boxed_slice())
            .expect("put");
    }

    // 100 ms read guaranteed to span a block boundary.
    let mut span_buf = vec![0i16; 4_800 * 2];
    let boundary_start = (DEFAULT_BLOCK_FRAMES - 2_400) as u64;
    c.bench_function("audio_cache_cross_block_100ms_read", |b| {
        b.iter(|| {
            let n = cache
                .read_frames(black_box(boundary_start), black_box(&mut span_buf))
                .expect("read");
            black_box(n);
        });
    });

    // range_revision over 100 ms windows (used by spectrum tile cache invalidation).
    let mut rev_pos = 10_000u64;
    c.bench_function("audio_cache_range_revision_100ms", |b| {
        b.iter(|| {
            rev_pos = (rev_pos + 97_331) % (total_frames - 4_800);
            let rev = cache
                .range_revision(black_box(rev_pos), black_box(rev_pos + 4_800))
                .expect("rev");
            black_box(rev);
        });
    });

    // Disk-spill eviction + reload roundtrip (1-block RAM budget, 4,096-frame stereo blocks = 16 KiB).
    let spill_dir = tempfile::tempdir().expect("spill tempdir");
    let spill_block_frames = 4_096usize;
    let spill_block_bytes = spill_block_frames * 2 * 2;
    let mut spill_cfg = AudioCacheConfig::new(
        48_000,
        2,
        (spill_block_frames * 2) as u64,
        spill_block_bytes,
    );
    spill_cfg.block_frames = spill_block_frames;
    spill_cfg.spill_dir = Some(spill_dir.path().to_path_buf());
    let spill_cache = AudioCache::<i16>::new(spill_cfg).expect("spill cache");
    spill_cache
        .put_block(0, vec![11i16; spill_block_frames * 2].into_boxed_slice())
        .expect("b0");
    spill_cache
        .put_block(1, vec![22i16; spill_block_frames * 2].into_boxed_slice())
        .expect("b1");
    let mut spill_out = vec![0i16; 64 * 2];
    let mut toggle = 0u64;
    c.bench_function("audio_cache_disk_spill_reload_16kb", |b| {
        b.iter(|| {
            let start = toggle * spill_block_frames as u64;
            toggle ^= 1;
            let n = spill_cache
                .read_frames(black_box(start), black_box(&mut spill_out))
                .expect("spill reload");
            black_box(n);
        });
    });
}

criterion_group!(benches, bench_audio_cache, bench_audio_cache_extra);
criterion_main!(benches);
